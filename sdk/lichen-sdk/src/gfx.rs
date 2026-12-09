//! The graphics service (gfx, service 4, protocol v2). An app draws into a surface's shared memory and tells the service what
//! changed (`damage`), then shows it (`present`). The pixels never travel in a message: SURFACE_CREATE's reply carries
//! the shared-memory handle.
use crate::abi::calls::prot;
use crate::abi::msg::MSG_MAX;
use crate::abi::rights::{self, Kind};
use crate::abi::svc::gfx::{Reply, Request};
use crate::abi::svc::id;
use crate::client::Client;
use crate::handle::{Handle, Mapping, Shm};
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
    c: Client<O>,
}

impl<O: Os> Gfx<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Gfx { os, c: Client::connect(os, id::GFX, None)? })
    }
    pub fn display_info(&mut self) -> Result<DisplayInfo> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::DisplayInfo, &mut b)? {
            Reply::Display(d) => Ok(d),
            _ => Err(Error::PROTO),
        }
    }
    /// A surface of `width` x `height` (each 1..=`DIM_MAX`) in `format`, with its pixels mapped on `Surface::map`.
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
    /// The next event the service queued for this client (a surface to resize or close), None when there is none. The
    /// service signals the connection's notify bit when it queues one (`Client::connect`'s notify).
    pub fn poll_event(&mut self) -> Result<Option<Event>> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::EventPoll, &mut b)? {
            Reply::Event(e) => Ok(e),
            _ => Err(Error::PROTO),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::reply;
    use crate::mock::MockOs;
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
}
