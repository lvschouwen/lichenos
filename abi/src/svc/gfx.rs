//! The gfx service, protocol version 2 (#624, #790): surfaces and the display. A surface's pixels live in shared
//! memory that the SERVICE creates: SURFACE_CREATE's reply moves an SHM handle to the client (`IpcDesc::out_handle`,
//! rights READ | WRITE | MAP, never REVOKE), the client maps and draws, marks DAMAGE and PRESENTs. The server keeps the
//! creating handle, which alone can revoke: releasing the surface, or the client's end (PEER_CLOSED / PEER_LOST),
//! revokes the client's copy, so a client can never pull the mapping the compositor reads. Surface ids are per
//! connection, like fs files.
//!
//! v2 (nothing of v1 shipped, so v1 is replaced, not kept):
//! - `PixelFormat::Rgb565Panel`, the only format the compositor takes: pixels in the panel's own scan order, `stride`
//!   the bytes of one run of `height` pixels (a logical column), `bytes = width * stride`. The upright formats stay in
//!   the enum for the SDK's mock and a later per-surface layout; the service refuses them with EINVAL.
//! - EVENT_POLL: the client asks for the next event (Configure, Close, PresentDone); the service signals the client's notify bit
//!   (SVC_CONNECT) when one is queued. One call, no async message type.
//! - The service checks every rectangle against the surface and refuses one that leaves it (`Rect::inside`); it no
//!   longer clips.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 2;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 2;

pub mod op {
    pub const DISPLAY_INFO: u16 = 1;
    pub const SURFACE_CREATE: u16 = 2;
    pub const SURFACE_RELEASE: u16 = 3;
    pub const DAMAGE: u16 = 4;
    pub const PRESENT: u16 = 5;
    pub const EVENT_POLL: u16 = 6;
    pub const FOCUS: u16 = 7;
    /// Ask for (or stop) `Event::PresentDone` on one surface (#876, additive: no capability, a client only ever gets
    /// events of its own surfaces).
    pub const SUBSCRIBE: u16 = 8;
    // 9..=14 are the notices (#953, #957, #956, `svc::notice`), 15 the pictures of characters (#884, `svc::glyphs`).
}

wire_enum! {
    pub enum PixelFormat {
        Rgb565 = 1,
        Rgb888 = 2,
        Argb8888 = 3,
        L8 = 4,
        /// RGB565 in the panel's scan order (the compositor's layout, abi.md "Surface pixel order").
        Rgb565Panel = 5,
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
            PixelFormat::Rgb565 | PixelFormat::Rgb565Panel => 2,
            PixelFormat::Rgb888 => 3,
            PixelFormat::Argb8888 => 4,
            PixelFormat::L8 => 1,
        }
    }
}

/// (stride, bytes) of a surface, in checked arithmetic; None for a size outside the bounds. Rows of the width for the
/// upright formats; for `Rgb565Panel` the stride is one run of `height` pixels and there are `width` runs.
pub fn surface_bytes(width: u16, height: u16, format: PixelFormat) -> Option<(u32, u32)> {
    if !dims_ok(width, height) {
        return None;
    }
    let (line, lines) = match format {
        PixelFormat::Rgb565Panel => (height, width),
        _ => (width, height),
    };
    let stride = (line as u32).checked_mul(format.bytes_per_pixel())?;
    Some((stride, stride.checked_mul(lines as u32)?))
}

/// A rectangle in surface pixels. Wire: x, y, w, h as u16; w and h are non-zero and the rectangle lies inside
/// DIM_MAX (`x + w <= DIM_MAX`, `y + h <= DIM_MAX`). The server refuses one outside the surface (`inside`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    /// Does the rectangle lie wholly inside a `width x height` surface? The service refuses one that does not.
    pub fn inside(&self, width: u16, height: u16) -> bool {
        self.x as u32 + self.w as u32 <= width as u32 && self.y as u32 + self.h as u32 <= height as u32
    }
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

/// What the service tells a client, fetched with EVENT_POLL. Wire: kind u8 (0 none, 1 configure, 2 close, 3 present done), surface u32,
/// then for configure width u16, height u16.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The shell placed or resized the surface: this is its size now. A client that does not accept it closes.
    Configure { surface: u32, width: u16, height: u16 },
    /// The shell closes the surface; the client releases it.
    Close { surface: u32 },
    /// The frame `frame` (the number PRESENT answered with, #876) of the surface reached the panel: the client may draw
    /// its next frame into the buffer without tearing and paces itself on this instead of a timer. A surface that another one
    /// covers completely gets it once a second instead (#987). Wire kind 3, surface u32, frame u32. Appended: a service sends
    /// it only to a client that asked for it, so an older client never meets it.
    PresentDone { surface: u32, frame: u32 },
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
    /// The next queued event, or none.
    EventPoll,
    /// The shell (`cap::SHELL`, kernel-attested; EPERM for anyone else) raises the topmost surface of process `pid`
    /// and gives it input focus. A process that has no shown surface yet gets it as soon as its first present lands;
    /// pid 0 cancels a waiting request. A new surface never takes focus on its own (#633).
    Focus {
        pid: u32,
    },
    /// `done`: the service queues `Event::PresentDone` for each present of `surface` once the frame is composed and
    /// queued to the panel, or once a second while another surface covers this one completely (at most one pending per
    /// surface: a client that polls late sees the newest frame). Off by default; a surface that is released takes the
    /// setting with it.
    Subscribe {
        surface: u32,
        done: bool,
    },
}

impl Request {
    #[inline(always)]
    fn op_of(&self) -> u16 {
        match self {
            Request::DisplayInfo => op::DISPLAY_INFO,
            Request::SurfaceCreate { .. } => op::SURFACE_CREATE,
            Request::SurfaceRelease { .. } => op::SURFACE_RELEASE,
            Request::Damage { .. } => op::DAMAGE,
            Request::Present { .. } => op::PRESENT,
            Request::EventPoll => op::EVENT_POLL,
            Request::Focus { .. } => op::FOCUS,
            Request::Subscribe { .. } => op::SUBSCRIBE,
        }
    }
    #[inline(always)]
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::DisplayInfo | Request::EventPoll => Ok(()),
            Request::SurfaceCreate { width, height, format } => {
                if !dims_ok(width, height) {
                    return Err(WireError::BadValue);
                }
                w.u16(width)?;
                w.u16(height)?;
                format.put(w)
            }
            Request::SurfaceRelease { surface } | Request::Present { surface } => w.u32(surface),
            Request::Focus { pid } => w.u32(pid),
            Request::Subscribe { surface, done } => {
                w.u32(surface)?;
                w.bool(done)
            }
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
            op::EVENT_POLL => Request::EventPoll,
            op::FOCUS => Request::Focus { pid: r.u32()? },
            op::SUBSCRIBE => Request::Subscribe { surface: r.u32()?, done: r.bool()? },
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
    /// The next event, None when the queue is empty.
    Event(Option<Event>),
    Focused,
    Subscribed,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Display(_) => op::DISPLAY_INFO,
            Reply::Surface(_) => op::SURFACE_CREATE,
            Reply::Released => op::SURFACE_RELEASE,
            Reply::Damaged => op::DAMAGE,
            Reply::Presented { .. } => op::PRESENT,
            Reply::Event(_) => op::EVENT_POLL,
            Reply::Focused => op::FOCUS,
            Reply::Subscribed => op::SUBSCRIBE,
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
            Reply::Released | Reply::Damaged | Reply::Focused | Reply::Subscribed => Ok(()),
            Reply::Presented { frame } => w.u32(frame),
            Reply::Event(None) => w.u8(0),
            Reply::Event(Some(Event::Configure { surface, width, height })) => {
                if !dims_ok(width, height) {
                    return Err(WireError::BadValue);
                }
                w.u8(1)?;
                w.u32(surface)?;
                w.u16(width)?;
                w.u16(height)
            }
            Reply::Event(Some(Event::Close { surface })) => {
                w.u8(2)?;
                w.u32(surface)
            }
            Reply::Event(Some(Event::PresentDone { surface, frame })) => {
                w.u8(3)?;
                w.u32(surface)?;
                w.u32(frame)
            }
        }
    }
    #[inline(always)]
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
            op::FOCUS => Reply::Focused,
            op::SUBSCRIBE => Reply::Subscribed,
            op::EVENT_POLL => Reply::Event(match r.u8()? {
                0 => None,
                1 => {
                    let (surface, width, height) = (r.u32()?, r.u16()?, r.u16()?);
                    if !dims_ok(width, height) {
                        return Err(WireError::BadValue);
                    }
                    Some(Event::Configure { surface, width, height })
                }
                2 => Some(Event::Close { surface: r.u32()? }),
                3 => Some(Event::PresentDone { surface: r.u32()?, frame: r.u32()? }),
                _ => return Err(WireError::BadValue),
            }),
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
                Request::EventPoll,
                Request::Focus { pid: 77 },
                Request::Subscribe { surface: 3, done: true },
            ]
        );
        assert!((op::DISPLAY_INFO..=op::SUBSCRIBE).all(|o| ops[o as usize]));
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
                Reply::Event(None),
                Reply::Event(Some(Event::Configure { surface: 3, width: 400, height: 300 })),
                Reply::Event(Some(Event::Close { surface: 3 })),
                Reply::Event(Some(Event::PresentDone { surface: 3, frame: 99 })),
                Reply::Focused,
                Reply::Subscribed,
            ]
        );
        assert!((op::DISPLAY_INFO..=op::SUBSCRIBE).all(|o| ops[o as usize]));
    }

    #[test]
    fn the_op_numbers_are_append_only() {
        assert_eq!((op::PRESENT, op::EVENT_POLL, op::FOCUS, op::SUBSCRIBE), (5, 6, 7, 8));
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

    #[test]
    fn a_panel_surface_is_measured_by_runs_of_its_height() {
        // 100 wide, 50 high: 100 columns of 50 pixels
        assert_eq!(surface_bytes(100, 50, PixelFormat::Rgb565Panel), Some((100, 100 * 100)));
        assert_eq!(surface_bytes(100, 50, PixelFormat::Rgb565), Some((200, 200 * 50)));
        assert_eq!(surface_bytes(720, 720, PixelFormat::Rgb565Panel), Some((1440, 1440 * 720)));
    }

    #[test]
    fn a_rect_is_refused_outside_the_surface_without_wrapping() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        assert!(r(0, 0, 100, 50).inside(100, 50));
        assert!(r(99, 49, 1, 1).inside(100, 50));
        for bad in [r(0, 0, 101, 50), r(0, 0, 100, 51), r(100, 0, 1, 1), r(0, 50, 1, 1), r(u16::MAX, 0, u16::MAX, 1)] {
            assert!(!bad.inside(100, 50), "{bad:?}");
        }
    }
}
