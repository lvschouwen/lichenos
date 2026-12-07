//! The graphics service (gfx, service 4). An app draws into a surface's shared memory and tells the service what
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
pub use crate::abi::svc::gfx::{DisplayInfo, PixelFormat, Rect, Rotation, SurfaceInfo, DIM_MAX};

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
        // cannot confirm the object is that large (SHM_MAP returns an address only, HANDLE_INFO no size): an ABI gap
        // (#626), so a service that grants a smaller object than it declared is still trusted not to.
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
}
