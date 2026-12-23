//! Notices (#953): a short title and one line of text an app leaves for the person, shown as a banner over whatever is in
//! front and kept in a list. Served by the gfx service (`id::GFX`, its protocol version) as ops of their own number range,
//! with payload types of their own: an app that only draws never links them. The gfx service keeps them because it draws
//! the banner and lives in PSRAM; they last until the badge restarts (or that service does).
//!
//! - NOTICE_POST needs `cap::BACKGROUND`. The sender's name is the kernel's word on the calling process (system ALERT_STATE),
//!   never a field here. Control characters and invisible ones are removed and long text is cut. EAGAIN: this process
//!   posts too fast. EINVAL: nothing is left of the title.
//! - NOTICE_READ and NOTICE_REMOVE need `cap::NOTICES` (the Notices core app; outside `SD_CEILING`). No app reads or removes
//!   another app's notices; there is no op for an app's own either.
use super::{gfx, id, payload, proc};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub mod op {
    /// After `gfx::op::SUBSCRIBE` (8), append only.
    pub const POST: u16 = 9;
    pub const READ: u16 = 10;
    pub const REMOVE: u16 = 11;
}

/// A kept title and text, in bytes. What is longer is cut and ends in "...".
pub const TITLE_MAX: usize = 32;
pub const TEXT_MAX: usize = 80;
/// The longest title and text a POST carries.
pub const TITLE_WIRE: usize = 48;
pub const TEXT_WIRE: usize = 128;
/// How many are kept.
pub const KEEP: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Post {
        title: &'a str,
        text: &'a str,
    },
    /// The newest notice with an id below `before`; 0 asks for the newest of all. ENOENT when there is none. `seen`: the
    /// person is looking, so the notice counts as read from now on (and its banner goes); without it nothing changes.
    Read {
        before: u32,
        seen: bool,
    },
    /// Take notice `id` away (ENOENT when it is not there), or every notice with 0.
    Remove {
        id: u32,
    },
}

/// One kept notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    /// Never 0; a newer notice has a higher one.
    pub id: u32,
    pub age_s: u32,
    /// Nobody had read it before this call.
    pub new: bool,
    /// The sender as the kernel names it.
    pub app: &'a str,
    pub title: &'a str,
    pub text: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Posted,
    Item(Item<'a>),
    Removed,
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Post { .. } => op::POST,
            Request::Read { .. } => op::READ,
            Request::Remove { .. } => op::REMOVE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Post { title, text } => {
                w.str(title, TITLE_WIRE)?;
                w.str(text, TEXT_WIRE)
            }
            Request::Read { before, seen } => {
                w.u32(before)?;
                w.bool(seen)
            }
            Request::Remove { id } => w.u32(id),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::POST => Request::Post { title: r.str(TITLE_WIRE)?, text: r.str(TEXT_WIRE)? },
            op::READ => Request::Read { before: r.u32()?, seen: r.bool()? },
            op::REMOVE => Request::Remove { id: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Request);

impl<'a> Reply<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Posted => op::POST,
            Reply::Item(_) => op::READ,
            Reply::Removed => op::REMOVE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Posted | Reply::Removed => Ok(()),
            Reply::Item(i) => {
                w.u32(i.id)?;
                w.u32(i.age_s)?;
                w.bool(i.new)?;
                w.str(i.app, proc::NAME_MAX)?;
                w.str(i.title, TITLE_MAX)?;
                w.str(i.text, TEXT_MAX)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::POST => Reply::Posted,
            op::READ => Reply::Item(Item {
                id: r.u32()?,
                age_s: r.u32()?,
                new: r.bool()?,
                app: r.str(proc::NAME_MAX)?,
                title: r.str(TITLE_MAX)?,
                text: r.str(TEXT_MAX)?,
            }),
            op::REMOVE => Reply::Removed,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{cap, op_needs, permits};
    use crate::testkit::check_payload;

    #[test]
    fn every_op_round_trips() {
        let ops = check_payload!(
            Request,
            &[
                Request::Post { title: "Town square", text: "Ada: tea at the tent" },
                Request::Read { before: 0, seen: true },
                Request::Remove { id: 7 },
            ]
        );
        assert!((op::POST..=op::REMOVE).all(|o| ops[o as usize]));
        let item = Item { id: 9, age_s: 61, new: true, app: "lichen-meshcore", title: "Town square", text: "Ada: tea" };
        let ops = check_payload!(Reply, &[Reply::Posted, Reply::Item(item), Reply::Removed]);
        assert!((op::POST..=op::REMOVE).all(|o| ops[o as usize]));
    }

    #[test]
    fn the_longest_of_everything_fits_a_message() {
        let long = [b'w'; TEXT_WIRE];
        let s = |n: usize| core::str::from_utf8(&long[..n]).unwrap();
        let mut buf = [0u8; crate::msg::MSG_MAX];
        assert!(crate::msg::encode(&Request::Post { title: s(TITLE_WIRE), text: s(TEXT_WIRE) }, 1, &mut buf).is_ok());
        let item = Item {
            id: u32::MAX,
            age_s: u32::MAX,
            new: true,
            app: s(proc::NAME_MAX),
            title: s(TITLE_MAX),
            text: s(TEXT_MAX),
        };
        assert!(crate::msg::encode(&Reply::Item(item), 1, &mut buf).is_ok());
    }

    #[test]
    fn the_numbers_follow_the_gfx_ops_and_each_needs_its_capability() {
        assert_eq!((op::POST, op::READ, op::REMOVE), (gfx::op::SUBSCRIBE + 1, 10, 11));
        assert_eq!(op_needs(id::GFX, op::POST), cap::BACKGROUND);
        assert_eq!(op_needs(id::GFX, gfx::op::SUBSCRIBE), 0);
        for o in [op::READ, op::REMOVE] {
            assert_eq!(op_needs(id::GFX, o), cap::NOTICES);
            assert!(permits(cap::SD_CEILING, id::GFX, o, None).is_err(), "no SD app reads what others posted");
        }
    }
}
