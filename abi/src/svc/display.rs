//! The display service (#790, `id::DISPLAY`): the kernel's side of scan-out, served to the gfx system process only.
//! gfx renders into one back framebuffer through its PMP window; the kernel owns scan-out, the flip and the cache
//! write-back, and no DMA ever reads gfx's or an app's memory (#622 rule 2). Reaching it takes the `DISPLAY` bit in
//! the caller's `services` manifest mask, which `SD_SERVICES` excludes, so no SD app can connect; a flash core app could
//! still ask for it, so the real gate is the service's own check that the caller's kernel-attested pid is the running
//! gfx process (`kcore::dispsvc`, EPERM otherwise).
//!
//! - BACK: which framebuffer gfx may draw now. The window to it is open from the kernel's reply (it re-points the
//!   window when a flip lands); EBUSY while a flip is pending (no window then). The buffer's U address is
//!   `FRAME_ADDR[buffer]`.
//! - FLIP: physical rows `first..first + rows` of the back buffer changed. The kernel validates the span, writes those
//!   rows back out of the cache, points scan-out at the buffer and queues the flip; the window is off until it lands.
//! - FOCUS: the process that now has input focus (0 for none), for the kernel's input routing (#633).
//! - RECLAIM: has the user held Esc for 2 s since the last ask (#633)? The kernel's input service sees the hold and
//!   cannot call gfx, so gfx asks (rate-limited) and, on yes, raises the shell's surface and focuses it. Taking the
//!   answer clears it.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

pub mod op {
    pub const BACK: u16 = 1;
    pub const FLIP: u16 = 2;
    pub const FOCUS: u16 = 3;
    pub const RECLAIM: u16 = 4;
}

/// U addresses of the two framebuffers' frames (the cached alias of `kcore::palloc` `DISPLAY_FB`/`DISPLAY_FB1`; a
/// kcore test pins them). The window covers exactly `FRAME_BYTES`: the scan-out ring items sit in FB0's slack after it.
pub const FRAME_ADDR: [u32; 2] = [0x4801_0000, 0x4812_0000];
pub const FRAME_BYTES: u32 = 720 * 720 * 2;
/// Physical rows of a frame.
pub const ROWS: u16 = 720;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Back,
    /// Rows `first..first + rows` (1..=ROWS, inside the frame).
    Flip {
        first: u16,
        rows: u16,
    },
    Focus {
        pid: u32,
    },
    Reclaim,
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Back => op::BACK,
            Request::Flip { .. } => op::FLIP,
            Request::Focus { .. } => op::FOCUS,
            Request::Reclaim => op::RECLAIM,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Back | Request::Reclaim => Ok(()),
            Request::Flip { first, rows } => {
                if !span_ok(first, rows) {
                    return Err(WireError::BadValue);
                }
                w.u16(first)?;
                w.u16(rows)
            }
            Request::Focus { pid } => w.u32(pid),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::BACK => Request::Back,
            op::FLIP => {
                let (first, rows) = (r.u16()?, r.u16()?);
                if !span_ok(first, rows) {
                    return Err(WireError::BadValue);
                }
                Request::Flip { first, rows }
            }
            op::FOCUS => Request::Focus { pid: r.u32()? },
            op::RECLAIM => Request::Reclaim,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request, id::DISPLAY, VERSION_MIN, VERSION, Kind::Request);

/// Rows `first..first + rows` lie inside the frame and are not empty.
pub const fn span_ok(first: u16, rows: u16) -> bool {
    rows != 0 && first as u32 + rows as u32 <= ROWS as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// The buffer (0 or 1) whose window is open.
    Back {
        buffer: u8,
    },
    Flipped,
    Focused,
    /// Whether the hold-Esc system raise is due (and now taken).
    Reclaim {
        due: bool,
    },
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Back { .. } => op::BACK,
            Reply::Flipped => op::FLIP,
            Reply::Focused => op::FOCUS,
            Reply::Reclaim { .. } => op::RECLAIM,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Back { buffer } if buffer <= 1 => w.u8(buffer),
            Reply::Back { .. } => Err(WireError::BadValue),
            Reply::Flipped | Reply::Focused => Ok(()),
            Reply::Reclaim { due } => w.u8(due as u8),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::BACK => match r.u8()? {
                buffer @ 0..=1 => Reply::Back { buffer },
                _ => return Err(WireError::BadValue),
            },
            op::FLIP => Reply::Flipped,
            op::FOCUS => Reply::Focused,
            op::RECLAIM => match r.u8()? {
                0 => Reply::Reclaim { due: false },
                1 => Reply::Reclaim { due: true },
                _ => return Err(WireError::BadValue),
            },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::DISPLAY, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Back,
                Request::Flip { first: 10, rows: 100 },
                Request::Flip { first: 719, rows: 1 },
                Request::Focus { pid: 9 },
                Request::Reclaim
            ]
        );
        assert!((op::BACK..=op::RECLAIM).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Back { buffer: 0 },
                Reply::Back { buffer: 1 },
                Reply::Flipped,
                Reply::Focused,
                Reply::Reclaim { due: false },
                Reply::Reclaim { due: true }
            ]
        );
        assert!((op::BACK..=op::RECLAIM).all(|o| ops[o as usize]));
    }

    #[test]
    fn no_app_manifest_can_name_the_display_service() {
        use crate::manifest::SD_SERVICES;
        assert_eq!(SD_SERVICES & (1 << id::DISPLAY), 0);
    }

    #[test]
    fn spans_leave_no_room_to_wrap() {
        assert!(span_ok(0, 720) && span_ok(719, 1));
        for (f, r) in [(0, 0), (720, 1), (719, 2), (u16::MAX, u16::MAX), (1, 720)] {
            assert!(!span_ok(f, r), "{f} {r}");
        }
    }
}
