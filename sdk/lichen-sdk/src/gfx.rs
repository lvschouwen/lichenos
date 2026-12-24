//! The graphics service (gfx, service 4, protocol v2). An app draws into a surface's shared memory and tells the service what
//! changed (`damage`), then shows it (`present`). The pixels never travel in a message: SURFACE_CREATE's reply carries
//! the shared-memory handle.
use crate::abi::calls::prot;
use crate::abi::msg::MSG_MAX;
use crate::abi::rights::{self, Kind};
use crate::abi::svc::gfx::{Reply, Request};
use crate::abi::svc::id;
use crate::abi::version::feat;
use crate::client::Client;
use crate::events::{fired, Hub};
use crate::handle::{Handle, Mapping, Shm};
use crate::input::DRAIN_MAX;
use crate::os::{Error, Os, Result, Sys};

use crate::abi::svc::gfx::surface_bytes;
pub use crate::abi::svc::gfx::{DisplayInfo, Event, PixelFormat, Rect, Rotation, SurfaceInfo, DIM_MAX};

/// What a surface's memory must grant: map it, read it and write it.
const SURFACE_RIGHTS: u32 = rights::MAP | rights::READ | rights::WRITE;

/// A surface: the service's id for it and its pixels.
#[derive(Debug)]
pub struct Surface<O: Os = Sys> {
    info: SurfaceInfo,
    width: u16,
    height: u16,
    format: PixelFormat,
    pixels: Shm<O>,
}

impl<O: Os> Surface<O> {
    pub fn id(&self) -> u32 {
        self.info.surface
    }
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    pub fn format(&self) -> PixelFormat {
        self.format
    }
    /// Bytes per row.
    pub fn stride(&self) -> usize {
        self.info.stride as usize
    }
    /// Maps the pixels for drawing (read and write); the map ends when the view is dropped.
    pub fn map(&mut self) -> Result<Mapping<'_, O>> {
        self.pixels.map(prot::ALL)
    }
    /// The whole surface as a rectangle.
    pub fn rect(&self) -> Rect {
        Rect { x: 0, y: 0, w: self.width, h: self.height }
    }
}

#[derive(Debug)]
pub struct Gfx<O: Os = Sys> {
    os: O,
    /// Also for the notices' one call on this connection (`crate::notices`).
    pub(crate) c: Client<O>,
    /// The hub bit bound to the connection (`connect_with`).
    bit: Option<u32>,
}

impl<O: Os> Gfx<O> {
    /// Without events: the app asks with `poll_event`, on a timer.
    pub fn connect(os: O) -> Result<Self> {
        Ok(Gfx { os, c: Client::connect(os, id::GFX, None)?, bit: None })
    }
    /// Connects and binds a fresh bit of the hub's notification to the connection (#876): the service raises it when it
    /// queues an event, so one `Hub::wait` serves graphics, input and timers. Then `ready`, and `drain`.
    ///
    /// When a call answers EPIPE or ETIMEDOUT the connection is gone, and with it every surface and its subscription
    /// (`is_connected`). The next call connects again on the same bit; the app creates its surface and subscribes again
    /// before it waits for a frame. While the service restarts that call is refused (ENOENT, or ENOSPC when there are too
    /// many connections), and a new service signals nobody it does not know. So the connection has a timer that raises
    /// the bit a second after each refusal (`RETRY_US`): the app tries again whenever the wait ends, until it has a
    /// surface. An app that makes its own `Client` sets such a timer itself and never waits on the bit alone.
    pub fn connect_with(os: O, hub: &mut Hub<O>) -> Result<Self> {
        let (c, bit) = Client::connect_with(os, id::GFX, hub)?;
        Ok(Gfx { os, c, bit: Some(bit) })
    }
    /// False after a call that lost the connection or could not make it again. The surfaces are gone then; what the app
    /// waits on ends by itself (`connect_with`), and it creates them again.
    pub fn is_connected(&self) -> bool {
        self.c.is_connected()
    }
    /// The hub bit that means "graphics has events"; None after a plain `connect`.
    pub fn bit(&self) -> Option<u32> {
        self.bit
    }
    /// Whether `bits` from `Hub::wait` say there are events to pull. It is also raised when the service ended, when a call
    /// did not get through and a second after a refused connect: `drain` then tells.
    pub fn ready(&self, bits: u32) -> bool {
        self.bit.is_some_and(|b| fired(bits, b))
    }
    /// Whether the service raises the bit for its events. False after a plain `connect`, and on a kernel without
    /// EP_SIGNAL, where the bit only tells that the service ended: such an app looks with `drain` on a timer.
    pub fn signals(&self) -> bool {
        self.bit.is_some() && self.os.features() & feat::EP_SIGNAL != 0
    }
    pub fn display_info(&mut self) -> Result<DisplayInfo> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::DisplayInfo, &mut b)? {
            Reply::Display(d) => Ok(d),
            _ => Err(Error::PROTO),
        }
    }
    /// A surface of `width` x `height` (each 1..=`DIM_MAX`) in `format`, with its pixels mapped on `Surface::map`.
    /// An installed app has one at a time (ENOSPC for a second): for another size, `release` the old one first (#968).
    ///
    /// The service is not trusted with sizes: the stride and byte count are computed here from the request, the reply
    /// must say exactly that, and the handle must be shared memory that can be mapped, read and written. Anything else
    /// is EPROTO and the handle is closed.
    pub fn create_surface(&mut self, width: u16, height: u16, format: PixelFormat) -> Result<Surface<O>> {
        let (stride, bytes) = surface_bytes(width, height, format).ok_or(Error::INVAL)?;
        let mut b = [0; MSG_MAX];
        let (rep, rx) = self.c.call::<_, Reply>(&Request::SurfaceCreate { width, height, format }, &mut b)?;
        // take the handle first: whatever else is wrong with the reply, it must not leak
        let handle = Handle::from_received(self.os, &rx)?;
        let Reply::Surface(info) = rep else { return Err(Error::PROTO) };
        let handle = handle.ok_or(Error::PROTO)?;
        let (kind, held) = handle.info()?;
        if info.stride != stride || info.bytes != bytes || kind != Kind::Shm || !rights::allows(held, SURFACE_RIGHTS) {
            return Err(Error::PROTO);
        }
        // SAFETY: `bytes` is computed here, not taken from the peer, and the service's reply agreed with it. The ABI
        // cannot confirm the object is that large here, but `Shm::map` compares it with the length the kernel mapped
        // (SHM_MAP's a1) and refuses a larger one.
        let pixels = unsafe { Shm::from_handle(handle, bytes as usize) };
        Ok(Surface { info, width, height, format, pixels })
    }
    /// Tells the service which part of `s` changed.
    pub fn damage(&mut self, s: &Surface<O>, rect: Rect) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Damage { surface: s.id(), rect }, &mut b)? {
            Reply::Damaged => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// Shows `s`; returns the frame counter.
    pub fn present(&mut self, s: &Surface<O>) -> Result<u32> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Present { surface: s.id() }, &mut b)? {
            Reply::Presented { frame } => Ok(frame),
            _ => Err(Error::PROTO),
        }
    }
    /// Asks for (or stops) `Event::PresentDone` for each present of `s` (#876): the frame is composed and queued to the
    /// panel, so the app may draw its next one. Off by default. After `connect_with` it ends the hub's wait; a late
    /// `drain` sees the newest frame only. While another surface covers all of this one it comes once a second. A service
    /// older than this op answers an error and the app keeps pacing on a timer.
    pub fn subscribe_present_done(&mut self, s: &Surface<O>, on: bool) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Subscribe { surface: s.id(), done: on }, &mut b)? {
            Reply::Subscribed => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// The next event the service queued for this client (a surface to resize or close, a frame that is done), None when
    /// there is none. One signal stands for any number of events: pull until None (`drain`).
    pub fn poll_event(&mut self) -> Result<Option<Event>> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::EventPoll, &mut b)? {
            Reply::Event(e) => Ok(e),
            _ => Err(Error::PROTO),
        }
    }
    /// Pulls until none is left (at most `DRAIN_MAX`), calling `f` on each; returns how many.
    pub fn drain(&mut self, mut f: impl FnMut(Event)) -> Result<usize> {
        let mut n = 0;
        while n < DRAIN_MAX {
            match self.poll_event()? {
                Some(e) => f(e),
                None => break,
            }
            n += 1;
        }
        Ok(n)
    }
    /// The shell's call (the app must hold `cap::SHELL`; anyone else gets EPERM): raise the topmost surface of process
    /// `pid` and give it input focus, as soon as it has a shown one. 0 cancels a waiting request.
    pub fn focus(&mut self, pid: u32) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Focus { pid }, &mut b)? {
            Reply::Focused => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// Gives the surface back; its memory is unmapped and its handle closed.
    pub fn release(&mut self, s: Surface<O>) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::SurfaceRelease { surface: s.id() }, &mut b)? {
            Reply::Released => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

/// RGB565 of an 8-bit-per-channel colour.
pub const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | (b as u16 >> 3)
}

/// Fills `rect` (clipped to the surface) of an RGB565 surface with `colour`.
pub fn fill_rgb565(pixels: &mut [u8], stride: usize, size: (u16, u16), rect: Rect, colour: u16) {
    let x1 = (rect.x as usize + rect.w as usize).min(size.0 as usize);
    let y1 = (rect.y as usize + rect.h as usize).min(size.1 as usize);
    for y in rect.y as usize..y1 {
        let row = &mut pixels[y * stride..];
        for x in rect.x as usize..x1 {
            row[x * 2..x * 2 + 2].copy_from_slice(&colour.to_le_bytes());
        }
    }
}

/// The index of upright pixel `(x, y)` in a `w x h` surface stored in panel order (abi.md, gfx: "Surface pixel order =
/// panel order"): logical column `x` is the run of `h` pixels at `(w - 1 - x) * h`, top to bottom. The same arithmetic
/// as lichen-gfx `Layout::Panel`, which a test pins by reading its source.
pub const fn panel_index(w: usize, h: usize, x: usize, y: usize) -> usize {
    (w - 1 - x) * h + y
}

/// A safe, upright-coordinate drawing view of a surface stored in panel order: apps keep drawing top-left origin, the
/// view writes each pixel where the panel wants it. Fills are one slice fill per column; `blit_upright` rotates a
/// rectangle of an upright picture (a lichen-ui `Surface`'s pixels) into the surface, so damage costs what it covers.
pub struct PanelPixels<'a> {
    px: &'a mut [u16],
    w: usize,
    h: usize,
}

impl<'a> PanelPixels<'a> {
    /// A `w x h` view over `px` (at least `w * h` words); None for a size of 0 or a short buffer.
    pub fn new(px: &'a mut [u16], w: u16, h: u16) -> Option<Self> {
        let (w, h) = (w as usize, h as usize);
        (w != 0 && h != 0 && px.len() >= w * h).then_some(PanelPixels { px, w, h })
    }
    pub fn size(&self) -> (u16, u16) {
        (self.w as u16, self.h as u16)
    }
    pub fn get(&self, x: u16, y: u16) -> Option<u16> {
        let (x, y) = (x as usize, y as usize);
        (x < self.w && y < self.h).then(|| self.px[panel_index(self.w, self.h, x, y)])
    }
    /// A pixel outside the surface is dropped.
    pub fn set(&mut self, x: u16, y: u16, colour: u16) {
        let (x, y) = (x as usize, y as usize);
        if x < self.w && y < self.h {
            self.px[panel_index(self.w, self.h, x, y)] = colour;
        }
    }
    /// `rect` clipped to the surface as `(x0, x1, y0, y1)`, None when nothing is left.
    fn clip(&self, rect: Rect) -> Option<(usize, usize, usize, usize)> {
        let x1 = (rect.x as usize + rect.w as usize).min(self.w);
        let y1 = (rect.y as usize + rect.h as usize).min(self.h);
        let (x0, y0) = (rect.x as usize, rect.y as usize);
        (x0 < x1 && y0 < y1).then_some((x0, x1, y0, y1))
    }
    /// Fills `rect` (clipped to the surface) with `colour`: one slice fill per column.
    pub fn fill_rect(&mut self, rect: Rect, colour: u16) {
        let Some((x0, x1, y0, y1)) = self.clip(rect) else { return };
        for x in x0..x1 {
            let col = (self.w - 1 - x) * self.h;
            self.px[col + y0..col + y1].fill(colour);
        }
    }
    /// Copies `rect` (clipped) of an upright picture of rows of `src_stride` words into the same place of the surface
    /// (damage after drawing upright elsewhere). A picture too short for the rectangle copies nothing.
    pub fn blit_upright(&mut self, src: &[u16], src_stride: usize, rect: Rect) {
        let Some((x0, x1, y0, y1)) = self.clip(rect) else { return };
        // checked: a huge stride from a caller must refuse, never wrap or panic
        let need = (y1 - 1).checked_mul(src_stride).and_then(|n| n.checked_add(x1));
        if src_stride < x1 || need.is_none_or(|n| src.len() < n) {
            return;
        }
        for x in x0..x1 {
            let col = (self.w - 1 - x) * self.h;
            for y in y0..y1 {
                self.px[col + y] = src[y * src_stride + x];
            }
        }
    }
}

/// A 256-entry palette of RGB565 words for L8 pictures (a 320x200 game's 8-bit frame).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Palette(pub [u16; 256]);

impl Palette {
    /// Greys: index `i` is the grey of level `i`.
    pub fn grey() -> Palette {
        let mut p = [0u16; 256];
        for (i, e) in p.iter_mut().enumerate() {
            *e = rgb565(i as u8, i as u8, i as u8);
        }
        Palette(p)
    }
    /// From 256 RGB triples of 8 bits per channel, as a game's file holds them.
    pub fn from_rgb888(rgb: &[[u8; 3]; 256]) -> Palette {
        let mut p = [0u16; 256];
        for (e, c) in p.iter_mut().zip(rgb) {
            *e = rgb565(c[0], c[1], c[2]);
        }
        Palette(p)
    }
}

/// One axis of a scaled picture on a surface, clipped to it: the part of the surface it covers and what lies at its start.
struct Axis {
    from: usize,
    to: usize,
    /// The source pixel at `from`, and how much of its block is inside.
    src: usize,
    first: usize,
}

impl Axis {
    /// `n` source pixels as blocks of `scale`, the first at `at`, on `0..limit`; None when nothing of it is inside.
    fn new(at: i32, n: usize, scale: usize, limit: usize) -> Option<Axis> {
        let len = n.saturating_mul(scale).min(u32::MAX as usize) as i64;
        let at = i64::from(at);
        let (from, to) = (at.max(0), (at + len).min(limit as i64));
        if from >= to {
            return None;
        }
        let into = (from - at) as usize;
        let first = scale - into % scale;
        Some(Axis { from: from as usize, to: to as usize, src: into / scale, first })
    }
}

/// Every pixel of `column` as `N` words of `run`; the last block may be cut.
fn blocks<const N: usize>(run: &mut [u16], mut column: impl Iterator<Item = u16>) {
    let (whole, cut) = run.as_chunks_mut::<N>();
    for (block, c) in whole.iter_mut().zip(&mut column) {
        *block = [c; N];
    }
    if let (false, Some(c)) = (cut.is_empty(), column.next()) {
        cut.fill(c);
    }
}

impl PanelPixels<'_> {
    /// Draws an 8-bit indexed picture `src` (`sw` x `sh`, rows of `sw` bytes) through `palette`, each source pixel an
    /// integer `scale` x `scale` block, its top-left corner at `(x, y)` (may be negative or past the edge: clipped).
    /// `key` is a transparent index (a sprite: the surface keeps what it had). A short `src`, a zero size or scale draws
    /// nothing. This is the fast path of a 320x200 game on the 720x720 panel: scale 2 (640x400) or 3 (960x600, clipped).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_l8_scaled(
        &mut self,
        src: &[u8],
        sw: usize,
        sh: usize,
        palette: &Palette,
        x: i32,
        y: i32,
        scale: usize,
        key: Option<u8>,
    ) {
        self.blit_scaled(src, (sw, sh), (x, y), scale, key, |i| palette.0[usize::from(i)]);
    }

    /// The same for an RGB565 sprite: words equal to `key` are transparent (`None`: opaque), scaled by an integer `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_keyed_scaled(
        &mut self,
        src: &[u16],
        sw: usize,
        sh: usize,
        x: i32,
        y: i32,
        scale: usize,
        key: Option<u16>,
    ) {
        self.blit_scaled(src, (sw, sh), (x, y), scale, key, |c| c);
    }

    /// Both scaled blits. A column of the surface is one run of memory, so a source column is drawn once, as one run, and
    /// copied to the other columns of its blocks. With a key every column is drawn: each keeps its own background.
    fn blit_scaled<T: Copy + PartialEq>(
        &mut self,
        src: &[T],
        (sw, sh): (usize, usize),
        (x, y): (i32, i32),
        scale: usize,
        key: Option<T>,
        colour: impl Fn(T) -> u16,
    ) {
        if sw == 0 || sh == 0 || scale == 0 || sw.checked_mul(sh).is_none_or(|n| src.len() < n) {
            return;
        }
        let (Some(cols), Some(rows)) = (Axis::new(x, sw, scale, self.w), Axis::new(y, sh, scale, self.h)) else {
            return;
        };
        let height = rows.to - rows.from;
        let first = rows.first.min(height);
        let (mut dx, mut width) = (cols.from, cols.first);
        for sx in cols.src..sw {
            let end = dx.saturating_add(width).min(cols.to);
            let run = |dx: usize| (self.w - 1 - dx) * self.h + rows.from;
            let column = src[rows.src * sw + sx..].iter().step_by(sw).copied();
            if let Some(key) = key {
                for d in dx..end {
                    let (head, rest) = self.px[run(d)..][..height].split_at_mut(first);
                    let blocks = core::iter::once(head).chain(rest.chunks_mut(scale));
                    blocks.zip(column.clone()).filter(|(_, v)| *v != key).for_each(|(b, v)| b.fill(colour(v)));
                }
            } else {
                let made = run(dx);
                let mut column = column.map(&colour);
                let (head, rest) = self.px[made..][..height].split_at_mut(first);
                if let Some(c) = column.next() {
                    head.fill(c);
                }
                match scale {
                    1 => blocks::<1>(rest, column),
                    2 => blocks::<2>(rest, column),
                    3 => blocks::<3>(rest, column),
                    _ => rest.chunks_mut(scale).zip(column).for_each(|(b, c)| b.fill(c)),
                }
                for d in dx + 1..end {
                    self.px.copy_within(made..made + height, run(d));
                }
            }
            (dx, width) = (end, scale);
            if dx == cols.to {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::reply;
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::vec::Vec;

    fn server(os: &MockOs) {
        os.serve(id::GFX, |os, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::SurfaceCreate { width, height, format } => {
                    let (stride, bytes) = surface_bytes(width, height, format).unwrap();
                    let shm = os.new_shm(bytes as usize);
                    reply(&h, &Reply::Surface(SurfaceInfo { surface: 7, stride, bytes }), Some(shm))
                }
                Request::Damage { .. } => reply(&h, &Reply::Damaged, None),
                Request::Present { .. } => reply(&h, &Reply::Presented { frame: 41 }, None),
                Request::SurfaceRelease { .. } => reply(&h, &Reply::Released, None),
                Request::EventPoll => reply(&h, &Reply::Event(Some(Event::Close { surface: 7 })), None),
                Request::Focus { .. } => reply(&h, &Reply::Focused, None),
                Request::Subscribe { .. } => reply(&h, &Reply::Subscribed, None),
                Request::DisplayInfo => reply(
                    &h,
                    &Reply::Display(DisplayInfo {
                        width: 480,
                        height: 800,
                        format: PixelFormat::Rgb565,
                        rotation: Rotation::R0,
                        refresh_mhz: 60_000,
                    }),
                    None,
                ),
            }
        });
    }

    #[test]
    fn focus_is_one_call() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        gfx.focus(42).unwrap();
    }

    #[test]
    fn the_next_event_is_fetched_with_one_call() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        assert_eq!(gfx.poll_event().unwrap(), Some(Event::Close { surface: 7 }));
    }

    #[test]
    fn draw_damage_present_release() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        assert_eq!(gfx.display_info().unwrap().width, 480);
        let mut s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
        assert_eq!((s.id(), s.stride(), s.size()), (7, 16, (8, 4)));
        let shm_h = s.pixels.handle().raw();
        {
            let (stride, size) = (s.stride(), s.size());
            let mut m = s.map().unwrap();
            fill_rgb565(m.as_mut_slice(), stride, size, Rect { x: 2, y: 1, w: 100, h: 1 }, rgb565(255, 0, 0));
        }
        let px: Vec<u8> = os.shm_bytes(shm_h);
        assert_eq!(&px[16 + 4..16 + 6], &0xF800u16.to_le_bytes(), "row 1, pixel 2, clipped to the width");
        assert_eq!(&px[..16], &[0; 16], "row 0 untouched");
        gfx.damage(&s, s.rect()).unwrap();
        assert_eq!(gfx.present(&s), Ok(41));
        gfx.release(s).unwrap();
        assert!(!os.is_open(shm_h), "the pixels' handle is closed with the surface");
    }

    /// A server that answers SURFACE_CREATE with `info` and `handle` as it is given, whatever was asked.
    fn lying_server(os: &MockOs, info: SurfaceInfo, handle: impl Fn(&MockOs) -> u32 + 'static) {
        os.serve(id::GFX, move |os, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            reply(&h, &Reply::Surface(info), Some(handle(os)))
        });
    }

    #[test]
    fn a_hostile_surface_reply_is_refused_and_leaks_nothing() {
        // 8 x 4 RGB565 is stride 16, 64 bytes: the SDK knows that without asking the peer
        let honest = SurfaceInfo { surface: 1, stride: 16, bytes: 64 };
        type Case = (SurfaceInfo, fn(&MockOs) -> u32);
        let cases: [Case; 4] = [
            (SurfaceInfo { bytes: 1 << 20, ..honest }, |os| os.new_shm(64)), // a longer mapping than the object
            (SurfaceInfo { stride: 32, ..honest }, |os| os.new_shm(64)),
            (honest, |os| crate::handle::Notify::new(os).unwrap().0.into_raw()), // not shared memory
            (honest, |os| os.new_shm_with(64, rights::READ | rights::MAP)),      // not writable
        ];
        for (i, (info, handle)) in cases.into_iter().enumerate() {
            let os = MockOs::new();
            lying_server(&os, info, handle);
            let mut gfx = Gfx::connect(&os).unwrap();
            let before = os.open_count();
            let e = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap_err();
            assert_eq!(e, Error::PROTO, "case {i}");
            assert_eq!(os.open_count(), before, "case {i}: the handle was closed");
        }
    }

    #[test]
    fn surface_sizes_are_checked_before_the_peer_is_asked() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        let calls = os.syscalls().len();
        assert_eq!(gfx.create_surface(0, 4, PixelFormat::Rgb565).unwrap_err(), Error::INVAL);
        assert_eq!(gfx.create_surface(DIM_MAX + 1, 4, PixelFormat::Rgb565).unwrap_err(), Error::INVAL);
        assert_eq!(os.syscalls().len(), calls, "no call was made");
    }

    #[test]
    fn a_surface_reply_without_a_handle_is_a_protocol_error() {
        let os = MockOs::new();
        os.serve(id::GFX, |_, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            reply(&h, &Reply::Surface(SurfaceInfo { surface: 1, stride: 2, bytes: 2 }), None)
        });
        let mut gfx = Gfx::connect(&os).unwrap();
        assert_eq!(gfx.create_surface(1, 1, PixelFormat::Rgb565).unwrap_err(), Error::PROTO);
    }

    #[test]
    fn rgb565_packs_channels() {
        assert_eq!(rgb565(255, 255, 255), 0xFFFF);
        assert_eq!(rgb565(0, 255, 0), 0x07E0);
        assert_eq!(rgb565(0, 0, 255), 0x001F);
    }

    #[test]
    fn panel_order_is_the_compositors() {
        // the formula of lichen-gfx `Layout::Panel` (gfx/src/compose.rs): a rename or change there fails here
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../gfx/src/compose.rs")).unwrap();
        assert!(src.contains("Layout::Panel => (w - 1 - cx) * h + cy"));
        assert_eq!(panel_index(4, 3, 0, 0), 9);
        assert_eq!(panel_index(4, 3, 3, 2), 2, "the last column is the first run");
        assert_eq!(panel_index(4, 3, 1, 1), 7);
    }

    fn reference(w: usize, h: usize, ops: &[(Rect, u16)]) -> Vec<u16> {
        let mut px = std::vec![0u16; w * h];
        for &(r, c) in ops {
            for y in r.y as usize..(r.y as usize + r.h as usize).min(h) {
                for x in r.x as usize..(r.x as usize + r.w as usize).min(w) {
                    px[panel_index(w, h, x, y)] = c;
                }
            }
        }
        px
    }

    #[test]
    fn fills_match_a_pixel_by_pixel_reference_and_clip() {
        let (w, h) = (7usize, 5usize);
        let ops = [
            (Rect { x: 0, y: 0, w: 3, h: 2 }, 1),
            (Rect { x: 2, y: 1, w: 100, h: 100 }, 2), // clipped to the surface
            (Rect { x: 6, y: 4, w: 1, h: 1 }, 3),
            (Rect { x: 7, y: 0, w: 4, h: 4 }, 4), // wholly outside: nothing
            (Rect { x: 1, y: 3, w: 0, h: 2 }, 5), // empty: nothing
        ];
        let mut px = std::vec![0u16; w * h];
        let mut v = PanelPixels::new(&mut px, w as u16, h as u16).unwrap();
        for (r, c) in ops {
            v.fill_rect(r, c);
        }
        assert_eq!(v.get(6, 4), Some(3));
        assert_eq!(v.get(7, 0), None);
        v.set(9, 9, 6); // dropped
        assert_eq!(px, reference(w, h, &ops));
    }

    #[test]
    fn blit_upright_rotates_a_rectangle_and_refuses_a_short_picture() {
        let (w, h) = (6usize, 4usize);
        let upright: Vec<u16> = (0..(w * h) as u16).collect(); // pixel (x, y) = y * 6 + x
        let mut px = std::vec![0xFFFFu16; w * h];
        let mut v = PanelPixels::new(&mut px, w as u16, h as u16).unwrap();
        v.blit_upright(&upright, w, Rect { x: 1, y: 1, w: 3, h: 2 });
        for y in 0..h as u16 {
            for x in 0..w as u16 {
                let inside = (1..4).contains(&x) && (1..3).contains(&y);
                let want = if inside { y * w as u16 + x } else { 0xFFFF };
                assert_eq!(v.get(x, y), Some(want), "({x},{y})");
            }
        }
        v.blit_upright(&upright[..5], w, Rect { x: 0, y: 0, w: 6, h: 4 }); // too short: nothing
        v.blit_upright(&upright, 3, Rect { x: 0, y: 0, w: 6, h: 4 }); // a stride below the width: nothing
        v.blit_upright(&upright, usize::MAX, Rect { x: 0, y: 0, w: 6, h: 4 }); // a stride that overflows: nothing
        v.blit_upright(&upright, usize::MAX / 2 + 1, Rect { x: 0, y: 1, w: 6, h: 2 });
        assert_eq!(v.get(0, 0), Some(0xFFFF));
        assert!(PanelPixels::new(&mut [0u16; 5], 2, 3).is_none() && PanelPixels::new(&mut [0u16; 6], 0, 3).is_none());
    }

    #[test]
    fn a_mapped_surface_is_drawn_through_the_safe_view() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        let mut s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
        let shm_h = s.pixels.handle().raw();
        let (w, h) = s.size();
        {
            let mut m = s.map().unwrap();
            let mut v = PanelPixels::new(m.as_u16_mut().unwrap(), w, h).unwrap();
            v.fill_rect(Rect { x: 7, y: 0, w: 1, h: 4 }, 0xF800); // the last logical column
        }
        let px: Vec<u8> = os.shm_bytes(shm_h);
        assert_eq!(&px[..8], &[0x00, 0xF8, 0x00, 0xF8, 0x00, 0xF8, 0x00, 0xF8], "the first run of h pixels");
        assert_eq!(&px[8..16], &[0; 8], "the next column is untouched");
    }

    #[test]
    fn words_refuse_an_odd_address_or_length() {
        use crate::handle::{words, words_mut};
        let mut backing = [0u16; 5];
        // SAFETY: a u16 array viewed as its own bytes, ten of them, aligned for u16 at the start.
        let bytes: &mut [u8] = unsafe { backing.align_to_mut::<u8>().1 };
        assert_eq!(words(&bytes[..8]).map(|w| w.len()), Ok(4));
        assert_eq!(words(&bytes[..7]), Err(Error::INVAL), "an odd length");
        assert_eq!(words_mut(&mut bytes[1..9]), Err(Error::INVAL), "an odd address");
    }

    fn view(px: &mut [u16], w: u16, h: u16) -> PanelPixels<'_> {
        PanelPixels::new(px, w, h).unwrap()
    }

    #[test]
    fn an_indexed_picture_is_scaled_into_upright_coordinates_through_the_palette() {
        let mut pal = Palette([0; 256]);
        pal.0[1] = 0xF800;
        pal.0[2] = 0x07E0;
        let mut px = std::vec![0u16; 8 * 6];
        let mut v = view(&mut px, 8, 6);
        // 2x1 picture [1, 2] at scale 3, at (1, 2): a 6x3 block, left half red, right half green
        v.blit_l8_scaled(&[1, 2], 2, 1, &pal, 1, 2, 3, None);
        for (x, y, want) in
            [(1, 2, 0xF800), (3, 4, 0xF800), (4, 2, 0x07E0), (6, 4, 0x07E0), (0, 2, 0), (7, 2, 0), (1, 1, 0), (1, 5, 0)]
        {
            assert_eq!(v.get(x, y), Some(want), "({x},{y})");
        }
    }

    #[test]
    fn a_colour_key_leaves_the_background_and_clipping_never_panics() {
        let mut pal = Palette::grey();
        pal.0[9] = 0x1234;
        let mut px = std::vec![0xAAAAu16; 5 * 5];
        let mut v = view(&mut px, 5, 5);
        // index 0 is the key: a sprite whose corners are transparent
        v.blit_l8_scaled(&[0, 9, 9, 0], 2, 2, &pal, 1, 1, 1, Some(0));
        assert_eq!(
            (v.get(1, 1), v.get(2, 1), v.get(1, 2), v.get(2, 2)),
            (Some(0xAAAA), Some(0x1234), Some(0x1234), Some(0xAAAA))
        );
        // off every edge, a negative origin, a huge scale, a short picture: all clip or refuse, none panics
        for (x, y, scale) in [(-10, -10, 2), (4, 4, 3), (100, 0, 1), (0, 100, 1), (-1, -1, 1), (i32::MIN, i32::MAX, 5)]
        {
            v.blit_l8_scaled(&[9; 4], 2, 2, &pal, x, y, scale, None);
        }
        v.blit_l8_scaled(&[9; 3], 2, 2, &pal, 0, 0, 1, None);
        v.blit_l8_scaled(&[9; 4], 2, 2, &pal, 0, 0, 0, None);
        v.blit_l8_scaled(&[9; 4], 0, 2, &pal, 0, 0, 1, None);
        assert_eq!(v.get(0, 0), Some(0x1234), "a negative origin shows the picture's lower-right part");
        v.blit_l8_scaled(&[9; 4], usize::MAX, usize::MAX, &pal, 0, 0, 1, None);
        v.blit_l8_scaled(&[9; 4], 2, 2, &pal, 0, 0, usize::MAX, None);
    }

    #[test]
    fn an_rgb565_sprite_honours_its_key_and_scale() {
        let mut px = std::vec![0u16; 6 * 4];
        let mut v = view(&mut px, 6, 4);
        v.blit_keyed_scaled(&[0xF81F, 0x0001, 0x0002, 0xF81F], 2, 2, 0, 0, 2, Some(0xF81F));
        assert_eq!(
            (v.get(0, 0), v.get(2, 0), v.get(0, 2), v.get(2, 2), v.get(3, 3)),
            (Some(0), Some(1), Some(2), Some(0), Some(0))
        );
        v.blit_keyed_scaled(&[0xF81F], 1, 1, 5, 3, 1, None);
        assert_eq!(v.get(5, 3), Some(0xF81F), "no key: opaque");
    }

    /// The loop the scaled blits had before #876, two divisions a pixel: what they must still draw.
    fn plain_blit<T: Copy + PartialEq>(
        (px, w, h): (&mut [u16], usize, usize),
        (src, sw, sh): (&[T], usize, usize),
        (x, y): (i32, i32),
        scale: usize,
        key: Option<T>,
        colour: impl Fn(T) -> u16,
    ) {
        for dx in 0..w {
            for dy in 0..h {
                let (ox, oy) = (dx as i64 - i64::from(x), dy as i64 - i64::from(y));
                if ox < 0 || oy < 0 || ox >= (sw * scale) as i64 || oy >= (sh * scale) as i64 {
                    continue;
                }
                let v = src[oy as usize / scale * sw + ox as usize / scale];
                if key != Some(v) {
                    px[(w - 1 - dx) * h + dy] = colour(v);
                }
            }
        }
    }

    #[test]
    fn the_scaled_blits_draw_what_the_plain_loop_draws() {
        let (w, h) = (23usize, 17usize);
        let mut pal = Palette::grey();
        pal.0.iter_mut().enumerate().for_each(|(i, c)| *c = c.wrapping_mul(7) ^ i as u16);
        let before: Vec<u16> = (0..w * h).map(|i| 0x8000 | i as u16).collect();
        for (sw, sh) in [(7usize, 5usize), (1, 1), (1, 9), (12, 1), (30, 20)] {
            let l8: Vec<u8> = (0..sw * sh).map(|i| (i * 11 % 5) as u8).collect();
            let rgb: Vec<u16> = l8.iter().map(|&v| 0x100 + u16::from(v)).collect();
            for scale in 1..=5usize {
                let (pw, ph) = ((sw * scale) as i32, (sh * scale) as i32);
                for x in (-pw - 1..=w as i32 + 1).step_by(if pw > 40 { 7 } else { 1 }) {
                    for y in (-ph - 1..=h as i32 + 1).step_by(if ph > 40 { 7 } else { 1 }) {
                        for keyed in [false, true] {
                            let (mut got, mut want) = (before.clone(), before.clone());
                            let key = keyed.then_some(2u8);
                            view(&mut got, w as u16, h as u16).blit_l8_scaled(&l8, sw, sh, &pal, x, y, scale, key);
                            plain_blit((&mut want, w, h), (&l8, sw, sh), (x, y), scale, key, |i| pal.0[i as usize]);
                            assert_eq!(got, want, "l8 {sw}x{sh} at ({x},{y}) scale {scale} keyed {keyed}");
                            let (mut got, mut want) = (before.clone(), before.clone());
                            let key = keyed.then_some(0x102u16);
                            view(&mut got, w as u16, h as u16).blit_keyed_scaled(&rgb, sw, sh, x, y, scale, key);
                            plain_blit((&mut want, w, h), (&rgb, sw, sh), (x, y), scale, key, |c| c);
                            assert_eq!(got, want, "rgb {sw}x{sh} at ({x},{y}) scale {scale} keyed {keyed}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_client_can_subscribe_to_present_done_for_its_surface() {
        let os = MockOs::new();
        server(&os);
        let mut gfx = Gfx::connect(&os).unwrap();
        let s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
        assert_eq!(gfx.subscribe_present_done(&s, true), Ok(()));
        assert_eq!(gfx.subscribe_present_done(&s, false), Ok(()));
    }

    #[test]
    fn present_done_is_an_event_the_client_can_poll() {
        let os = MockOs::new();
        os.serve(id::GFX, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::EventPoll => {
                    reply(&h, &Reply::Event(Some(Event::PresentDone { surface: 7, frame: 42 })), None)
                }
                _ => crate::client::testutil::error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut gfx = Gfx::connect(&os).unwrap();
        assert_eq!(gfx.poll_event().unwrap(), Some(Event::PresentDone { surface: 7, frame: 42 }));
    }

    type Queue = Rc<RefCell<VecDeque<Event>>>;

    /// A graphics service that answers EVENT_POLL from the queue it returns, and the rest as `server` does.
    fn event_server(os: &MockOs) -> Queue {
        let q = Queue::default();
        let events = q.clone();
        os.serve(id::GFX, move |os, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::EventPoll => reply(&h, &Reply::Event(events.borrow_mut().pop_front()), None),
                Request::SurfaceCreate { width, height, format } => {
                    let (stride, bytes) = surface_bytes(width, height, format).unwrap();
                    let shm = os.new_shm(bytes as usize);
                    reply(&h, &Reply::Surface(SurfaceInfo { surface: 8, stride, bytes }), Some(shm))
                }
                Request::Subscribe { .. } => reply(&h, &Reply::Subscribed, None),
                _ => crate::client::testutil::error(&h, crate::abi::err::ENOSYS),
            }
        });
        q
    }
    fn queue(os: &MockOs, q: &Queue, e: Event) {
        q.borrow_mut().push_back(e);
        os.signal_service(id::GFX);
    }

    /// #876: graphics, keys and a timer end the same wait, each on its own bit, and an idle app is not woken.
    #[test]
    fn one_wait_serves_graphics_input_and_a_timer() {
        use crate::abi::svc::input;
        let os = MockOs::new();
        let q = event_server(&os);
        os.serve(id::INPUT, |_, bytes| {
            reply(&msg::decode::<input::Request>(bytes).unwrap().0, &input::Reply::Next(None), None)
        });
        let mut hub = Hub::new(&os).unwrap();
        let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        let mut keys = crate::input::Input::connect(&os, &mut hub).unwrap();
        let (timer, tick) = hub.timer().unwrap();
        assert!(gfx.signals());
        assert_eq!(hub.wait(0), Ok(0), "nothing yet");

        let done = |frame| Event::PresentDone { surface: 8, frame };
        queue(&os, &q, done(1));
        let bits = hub.wait_forever().unwrap();
        assert!(gfx.ready(bits) && !keys.ready(bits) && !fired(bits, tick), "graphics alone");
        let mut got = Vec::new();
        assert_eq!(gfx.drain(|e| got.push(e)), Ok(1));
        assert_eq!(got, [done(1)]);
        assert_eq!(hub.wait(0), Ok(0), "pulled, and quiet again");

        timer.set(100, 0).unwrap();
        os.advance(100);
        queue(&os, &q, done(2));
        os.signal_service(id::INPUT);
        let bits = hub.wait_forever().unwrap();
        assert!(gfx.ready(bits) && keys.ready(bits) && fired(bits, tick), "all three end one wait");
        assert_eq!((gfx.drain(|_| {}), keys.drain(|_| {})), (Ok(1), Ok(0)));
        assert_eq!(hub.wait(0), Ok(0));
    }

    /// One signal until the client's next call: the drain finds what came meanwhile, whose signal then costs one wake
    /// with nothing to pull.
    #[test]
    fn events_before_the_pull_are_one_signal_and_none_is_lost() {
        let os = MockOs::new();
        let q = event_server(&os);
        let mut hub = Hub::new(&os).unwrap();
        let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        // a second connection without a bit, as `Notices` makes one: its calls are not this one's pull
        let mut other = Gfx::connect(&os).unwrap();
        assert!(!other.signals() && !other.ready(!0) && other.bit().is_none());
        queue(&os, &q, Event::Close { surface: 1 });
        queue(&os, &q, Event::Close { surface: 2 });
        assert!(gfx.ready(hub.wait(0).unwrap()));
        let _ = other.focus(0);
        assert_eq!(hub.wait(0), Ok(0), "no second signal before this connection's call");
        assert_eq!(gfx.drain(|_| {}), Ok(2));
        assert!(gfx.ready(hub.wait(0).unwrap()), "the second went out with the call");
        assert_eq!(gfx.drain(|_| {}), Ok(0));
        assert_eq!(hub.wait(0), Ok(0));
        queue(&os, &q, Event::Close { surface: 3 });
        assert!(gfx.ready(hub.wait(0).unwrap()), "and the next event signals again");
    }

    /// A pull that never reached the service lets no further signal out, so the wait must not block on it.
    #[test]
    fn a_pull_that_did_not_get_through_ends_the_next_wait() {
        let os = MockOs::new();
        let q = event_server(&os);
        let mut hub = Hub::new(&os).unwrap();
        let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        queue(&os, &q, Event::Close { surface: 1 });
        assert!(gfx.ready(hub.wait_forever().unwrap()));
        os.fail_next_ipc(Error::AGAIN);
        assert_eq!(gfx.drain(|_| {}), Err(Error::AGAIN));
        queue(&os, &q, Event::Close { surface: 2 }); // not signalled: the last one was not acted on
        assert!(gfx.ready(hub.wait_forever().unwrap()));
        assert_eq!(gfx.drain(|_| {}), Ok(2));
    }

    /// A lost connection takes the surface and its subscription along. The wait ends, the app is told, and after it
    /// created and subscribed again the new connection signals on the same bit.
    #[test]
    fn after_a_lost_connection_the_app_subscribes_again_and_is_signalled() {
        for lost in [Error::TIMEDOUT, Error(crate::abi::err::EPIPE)] {
            let os = MockOs::new();
            let q = event_server(&os);
            let mut hub = Hub::new(&os).unwrap();
            let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
            let bit = gfx.bit();
            let s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
            gfx.subscribe_present_done(&s, true).unwrap();
            os.fail_next_ipc(lost);
            assert_eq!(gfx.drain(|_| {}), Err(lost));
            drop(s);
            os.signal_service(id::GFX); // no connection, so nobody
            assert!(gfx.ready(hub.wait_forever().unwrap()), "the app's own call failed: it does not wait on");
            assert_eq!(hub.wait(0), Ok(0));

            let s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
            gfx.subscribe_present_done(&s, true).unwrap();
            assert_eq!(gfx.bit(), bit);
            queue(&os, &q, Event::PresentDone { surface: s.id(), frame: 1 });
            assert!(gfx.ready(hub.wait_forever().unwrap()));
            assert_eq!(gfx.drain(|_| {}), Ok(1));
        }
    }

    #[test]
    fn a_kernel_without_ep_signal_leaves_the_app_to_its_timer() {
        let os = MockOs::base_only();
        event_server(&os);
        let mut hub = Hub::new(&os).unwrap();
        let gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        assert!(gfx.bit().is_some() && !gfx.signals());
    }

    #[test]
    fn a_refused_connection_gives_its_bit_back_and_an_ended_service_does_not_spin_the_app() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        assert!(Gfx::connect_with(&os, &mut hub).is_err(), "no graphics service");
        event_server(&os);
        let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        assert_eq!(gfx.bit(), Some(0), "the first bit was free again");
        os.unserve(id::GFX);
        assert!(gfx.ready(hub.wait_forever().unwrap()), "its end is told");
        assert!(gfx.drain(|_| {}).is_err());
        assert!(gfx.ready(hub.wait(0).unwrap()), "the lost connection: call again");
        assert_eq!(gfx.drain(|_| {}), Err(Error::NOENT), "and there is no service");
        assert_eq!(hub.wait(0), Ok(0), "then the app is left in peace");
    }

    /// The whole restart, for an app that waits on the graphics bit alone: the service ends, connecting is refused as
    /// long as it is away, and each refusal ends the wait a second later. Then the app has its surface and its
    /// subscription again, and the new service's first frame ends the wait.
    #[test]
    fn an_app_that_waits_on_graphics_alone_finds_a_restarted_service() {
        let os = MockOs::new();
        event_server(&os);
        let mut hub = Hub::new(&os).unwrap();
        let mut gfx = Gfx::connect_with(&os, &mut hub).unwrap();
        let s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
        gfx.subscribe_present_done(&s, true).unwrap();

        os.unserve(id::GFX);
        assert!(gfx.ready(hub.wait_forever().unwrap()), "its end is told");
        assert!(gfx.drain(|_| {}).is_err() && !gfx.is_connected());
        drop(s);
        assert!(gfx.ready(hub.wait_forever().unwrap()), "the lost connection: call again");
        for _ in 0..3 {
            let e = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap_err();
            assert_eq!((e, gfx.is_connected()), (Error::NOENT, false));
            os.advance(crate::client::RETRY_US - 1);
            assert_eq!(hub.wait(0), Ok(0), "no spinning");
            os.advance(1);
            assert!(gfx.ready(hub.wait_forever().unwrap()), "time to try again");
        }

        let q = event_server(&os);
        os.signal_service(id::GFX);
        assert_eq!(hub.wait(0), Ok(0), "the new service knows nobody yet");
        let s = gfx.create_surface(8, 4, PixelFormat::Rgb565).unwrap();
        gfx.subscribe_present_done(&s, true).unwrap();
        assert!(gfx.is_connected());
        queue(&os, &q, Event::PresentDone { surface: s.id(), frame: 1 });
        assert!(gfx.ready(hub.wait_forever().unwrap()));
        assert_eq!(gfx.drain(|_| {}), Ok(1));
        os.advance(10 * crate::client::RETRY_US);
        assert_eq!(hub.wait(0), Ok(0), "and the timer is quiet");
    }
}
