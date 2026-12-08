//! The gfx service, protocol version 1 (#624): surfaces and the display. A surface's pixels live in shared memory:
//! SURFACE_CREATE's reply moves an SHM handle to the client (`IpcDesc::out_handle`, rights READ | WRITE | MAP), the
//! client maps and draws, marks DAMAGE and PRESENTs. The server keeps its own handle; releasing the surface (or the
//! client's death) revokes the client's copy. Surface ids are per connection, like fs files.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 1;

pub mod op {
    pub const DISPLAY_INFO: u16 = 1;
    pub const SURFACE_CREATE: u16 = 2;
    pub const SURFACE_RELEASE: u16 = 3;
    pub const DAMAGE: u16 = 4;
    pub const PRESENT: u16 = 5;
}

wire_enum! {
    pub enum PixelFormat {
        Rgb565 = 1,
        Rgb888 = 2,
        Argb8888 = 3,
        L8 = 4,
    }
}

wire_enum! {
    /// The panel's rotation relative to its native scan order.
    pub enum Rotation {
        R0 = 0,
        R90 = 1,
        R180 = 2,
        R270 = 3,
    }
}

/// The largest surface side, and the bound of every coordinate: with it, `x + w`, `y + h` and `surface_bytes` cannot
/// overflow, so a server's blit and allocation maths stay in range (review L3).
pub const DIM_MAX: u16 = 4096;

fn dims_ok(w: u16, h: u16) -> bool {
    (1..=DIM_MAX).contains(&w) && (1..=DIM_MAX).contains(&h)
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            PixelFormat::Rgb565 => 2,
            PixelFormat::Rgb888 => 3,
            PixelFormat::Argb8888 => 4,
            PixelFormat::L8 => 1,
        }
    }
}

/// (stride, bytes) of a surface, in checked arithmetic; None for a size outside the bounds.
pub fn surface_bytes(width: u16, height: u16, format: PixelFormat) -> Option<(u32, u32)> {
    if !dims_ok(width, height) {
        return None;
    }
    let stride = (width as u32).checked_mul(format.bytes_per_pixel())?;
    Some((stride, stride.checked_mul(height as u32)?))
}

/// A rectangle in surface pixels. Wire: x, y, w, h as u16; w and h are non-zero and the rectangle lies inside
/// DIM_MAX (`x + w <= DIM_MAX`, `y + h <= DIM_MAX`). The server still clips it to the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    fn ok(&self) -> bool {
        let inside = |o: u16, l: u16| (o as u32) + (l as u32) <= DIM_MAX as u32;
        dims_ok(self.w, self.h) && inside(self.x, self.w) && inside(self.y, self.h)
    }
    fn put(&self, w: &mut Writer) -> WireResult<()> {
        if !self.ok() {
            return Err(WireError::BadValue);
        }
        [self.x, self.y, self.w, self.h].iter().try_for_each(|&v| w.u16(v))
    }
    fn get(r: &mut Reader) -> WireResult<Self> {
        let rect = Rect { x: r.u16()?, y: r.u16()?, w: r.u16()?, h: r.u16()? };
        if !rect.ok() {
            return Err(WireError::BadValue);
        }
        Ok(rect)
    }
}

/// Wire: width u16, height u16, format u8, rotation u8, refresh in mHz u32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    pub width: u16,
    pub height: u16,
    pub format: PixelFormat,
    pub rotation: Rotation,
    pub refresh_mhz: u32,
}

/// Wire: surface u32, stride u32 (bytes per row), bytes u32 (the shared memory's length).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceInfo {
    pub surface: u32,
    pub stride: u32,
    pub bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    DisplayInfo,
    /// Width and height in 1..=DIM_MAX.
    SurfaceCreate {
        width: u16,
        height: u16,
        format: PixelFormat,
    },
    SurfaceRelease {
        surface: u32,
    },
    Damage {
        surface: u32,
        rect: Rect,
    },
    Present {
        surface: u32,
    },
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::DisplayInfo => op::DISPLAY_INFO,
            Request::SurfaceCreate { .. } => op::SURFACE_CREATE,
            Request::SurfaceRelease { .. } => op::SURFACE_RELEASE,
            Request::Damage { .. } => op::DAMAGE,
            Request::Present { .. } => op::PRESENT,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::DisplayInfo => Ok(()),
            Request::SurfaceCreate { width, height, format } => {
                if !dims_ok(width, height) {
                    return Err(WireError::BadValue);
                }
                w.u16(width)?;
                w.u16(height)?;
                format.put(w)
            }
            Request::SurfaceRelease { surface } | Request::Present { surface } => w.u32(surface),
            Request::Damage { surface, rect } => {
                w.u32(surface)?;
                rect.put(w)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::DISPLAY_INFO => Request::DisplayInfo,
            op::SURFACE_CREATE => {
                let (width, height, format) = (r.u16()?, r.u16()?, PixelFormat::get(r)?);
                if !dims_ok(width, height) {
                    return Err(WireError::BadValue);
                }
                Request::SurfaceCreate { width, height, format }
            }
            op::SURFACE_RELEASE => Request::SurfaceRelease { surface: r.u32()? },
            op::DAMAGE => Request::Damage { surface: r.u32()?, rect: Rect::get(r)? },
            op::PRESENT => Request::Present { surface: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request, id::GFX, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Display(DisplayInfo),
    /// The SHM handle for the pixels comes with this reply (`IpcDesc::out_handle`).
    Surface(SurfaceInfo),
    Released,
    Damaged,
    /// The frame number the present was queued for.
    Presented {
        frame: u32,
    },
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Display(_) => op::DISPLAY_INFO,
            Reply::Surface(_) => op::SURFACE_CREATE,
            Reply::Released => op::SURFACE_RELEASE,
            Reply::Damaged => op::DAMAGE,
            Reply::Presented { .. } => op::PRESENT,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Display(d) => {
                w.u16(d.width)?;
                w.u16(d.height)?;
                d.format.put(w)?;
                d.rotation.put(w)?;
                w.u32(d.refresh_mhz)
            }
            Reply::Surface(s) => [s.surface, s.stride, s.bytes].iter().try_for_each(|&v| w.u32(v)),
            Reply::Released | Reply::Damaged => Ok(()),
            Reply::Presented { frame } => w.u32(frame),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::DISPLAY_INFO => Reply::Display(DisplayInfo {
                width: r.u16()?,
                height: r.u16()?,
                format: PixelFormat::get(r)?,
                rotation: Rotation::get(r)?,
                refresh_mhz: r.u32()?,
            }),
            op::SURFACE_CREATE => Reply::Surface(SurfaceInfo { surface: r.u32()?, stride: r.u32()?, bytes: r.u32()? }),
            op::SURFACE_RELEASE => Reply::Released,
            op::DAMAGE => Reply::Damaged,
            op::PRESENT => Reply::Presented { frame: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::GFX, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{encode, MSG_MAX};
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::DisplayInfo,
                Request::SurfaceCreate { width: 720, height: 720, format: PixelFormat::Rgb565 },
                Request::SurfaceRelease { surface: 1 },
                Request::Damage { surface: 1, rect: Rect { x: 0, y: 10, w: 720, h: 1 } },
                Request::Present { surface: 1 },
            ]
        );
        assert!((op::DISPLAY_INFO..=op::PRESENT).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let d = DisplayInfo {
            width: 720,
            height: 720,
            format: PixelFormat::Rgb565,
            rotation: Rotation::R270,
            refresh_mhz: 60_000,
        };
        let ops = check_payload!(
            Reply,
            &[
                Reply::Display(d),
                Reply::Surface(SurfaceInfo { surface: 1, stride: 1440, bytes: 1440 * 720 }),
                Reply::Released,
                Reply::Damaged,
                Reply::Presented { frame: 123_456 },
            ]
        );
        assert!((op::DISPLAY_INFO..=op::PRESENT).all(|o| ops[o as usize]));
    }

    #[test]
    fn rejects_empty_sizes() {
        let mut buf = [0u8; MSG_MAX];
        let zero = Request::SurfaceCreate { width: 0, height: 1, format: PixelFormat::L8 };
        assert_eq!(encode(&zero, 1, &mut buf), Err(WireError::BadValue));
        let flat = Request::Damage { surface: 1, rect: Rect { x: 0, y: 0, w: 1, h: 0 } };
        assert_eq!(encode(&flat, 1, &mut buf), Err(WireError::BadValue));
        let huge = Request::SurfaceCreate { width: 65535, height: 65535, format: PixelFormat::Argb8888 };
        assert_eq!(encode(&huge, 1, &mut buf), Err(WireError::BadValue));
        let wraps = Request::Damage { surface: 1, rect: Rect { x: 65000, y: 0, w: 1000, h: 1 } };
        assert_eq!(encode(&wraps, 1, &mut buf), Err(WireError::BadValue));
        let edge = Request::Damage { surface: 1, rect: Rect { x: DIM_MAX - 1, y: 0, w: 1, h: DIM_MAX } };
        assert!(encode(&edge, 1, &mut buf).is_ok());
    }

    #[test]
    fn surface_sizes_never_overflow() {
        assert_eq!(surface_bytes(720, 720, PixelFormat::Rgb565), Some((1440, 1440 * 720)));
        assert_eq!(surface_bytes(DIM_MAX, DIM_MAX, PixelFormat::Argb8888), Some((16384, 64 << 20)));
        assert_eq!(surface_bytes(DIM_MAX + 1, 1, PixelFormat::L8), None);
        assert_eq!(surface_bytes(0, 1, PixelFormat::L8), None);
    }
}
