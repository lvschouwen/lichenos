//! Notices (#953): a short title and one line of text an app leaves for the person, shown as a banner over whatever is in
//! front and kept in a list. Served by the gfx service (`id::GFX`, its protocol version) as ops of their own number range,
//! with payload types of their own: an app that only draws never links them. The gfx service keeps them because it draws
//! the banner and lives in PSRAM; they last until the badge restarts (or that service does).
//!
//! - NOTICE_POST needs `cap::BACKGROUND`. The sender's name is the kernel's word on the calling process (system ALERT_STATE),
//!   never a field here. Control characters and invisible ones are removed and long text is cut. EAGAIN: this process
//!   posts too fast. EINVAL: nothing is left of the title.
//! - NOTICE_READ and NOTICE_REMOVE need `cap::NOTICES` (the Notices core app; outside `SD_CEILING`). No app reads or removes
//!   another app's notices.
//! - NOTICE_TAKE_BACK (#957) needs `cap::BACKGROUND`: a process takes away what it posted itself, all of it or what carries
//!   one tag. Whose they are is the kernel's word on the caller (its pid), so a later start of the app does not reach the
//!   notices of the one before. Done also when there was nothing to take back.
use super::{gfx, id, payload, proc};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub mod op {
    /// After `gfx::op::SUBSCRIBE` (8), append only.
    pub const POST: u16 = 9;
    pub const READ: u16 = 10;
    pub const REMOVE: u16 = 11;
    pub const TAKE_BACK: u16 = 12;

    /// Whether gfx op `op` is one of the notices'.
    pub const fn is_notice(op: u16) -> bool {
        matches!(op, POST..=TAKE_BACK)
    }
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
        /// The app's own number for what this is about (one per conversation), for TAKE_BACK; 0: none. On the wire only
        /// when it is not 0, so a post from before tags (#957) reads as one without.
        tag: u32,
    },
    /// The newest notice with an id below `before`; 0 asks for the newest of all. ENOENT when there is none. `seen`: the
    /// person is looking, so the notice counts as read from now on (and its banner goes); without it nothing changes.
    Read { before: u32, seen: bool },
    /// Take notice `id` away (ENOENT when it is not there), or every notice with 0.
    Remove { id: u32 },
    /// Take away the caller's own notices with `tag`, or every one of its own with 0.
    TakeBack { tag: u32 },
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
    TakenBack,
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Post { .. } => op::POST,
            Request::Read { .. } => op::READ,
            Request::Remove { .. } => op::REMOVE,
            Request::TakeBack { .. } => op::TAKE_BACK,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Post { title, text, tag } => {
                w.str(title, TITLE_WIRE)?;
                w.str(text, TEXT_WIRE)?;
                if tag == 0 {
                    return Ok(());
                }
                w.u32(tag)
            }
            Request::Read { before, seen } => {
                w.u32(before)?;
                w.bool(seen)
            }
            Request::Remove { id } => w.u32(id),
            Request::TakeBack { tag } => w.u32(tag),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::POST => Request::Post { title: r.str(TITLE_WIRE)?, text: r.str(TEXT_WIRE)?, tag: get_tag(r)? },
            op::READ => Request::Read { before: r.u32()?, seen: r.bool()? },
            op::REMOVE => Request::Remove { id: r.u32()? },
            op::TAKE_BACK => Request::TakeBack { tag: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}

/// The tag that may end a POST. A written 0 is refused: no tag has one encoding. Less than a tag is left for the reader's
/// end check.
fn get_tag(r: &mut Reader) -> WireResult<u32> {
    if r.remaining() < 4 {
        return Ok(0);
    }
    match r.u32()? {
        0 => Err(WireError::BadValue),
        tag => Ok(tag),
    }
}
payload!(Request<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Request);

impl<'a> Reply<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Posted => op::POST,
            Reply::Item(_) => op::READ,
            Reply::Removed => op::REMOVE,
            Reply::TakenBack => op::TAKE_BACK,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Posted | Reply::Removed | Reply::TakenBack => Ok(()),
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
            op::TAKE_BACK => Reply::TakenBack,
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
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 0 },
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 3 },
                Request::Read { before: 0, seen: true },
                Request::Remove { id: 7 },
                Request::TakeBack { tag: 3 },
            ]
        );
        assert!((op::POST..=op::TAKE_BACK).all(|o| ops[o as usize]));
        let item = Item { id: 9, age_s: 61, new: true, app: "lichen-meshcore", title: "Town square", text: "Ada: tea" };
        let ops = check_payload!(Reply, &[Reply::Posted, Reply::Item(item), Reply::Removed, Reply::TakenBack]);
        assert!((op::POST..=op::TAKE_BACK).all(|o| ops[o as usize]));
    }

    #[test]
    fn the_longest_of_everything_fits_a_message() {
        let long = [b'w'; TEXT_WIRE];
        let s = |n: usize| core::str::from_utf8(&long[..n]).unwrap();
        let mut buf = [0u8; crate::msg::MSG_MAX];
        let post = Request::Post { title: s(TITLE_WIRE), text: s(TEXT_WIRE), tag: u32::MAX };
        assert!(crate::msg::encode(&post, 1, &mut buf).is_ok());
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

    /// The bytes an app from before tags sends (#957): the body ends after the text.
    #[test]
    fn a_post_from_before_tags_still_reads() {
        let mut buf = [0u8; crate::msg::MSG_MAX];
        let mut w = Writer::new(&mut buf[crate::msg::HEADER_LEN..]);
        w.str("Ada", TITLE_WIRE).unwrap();
        w.str("tea?", TEXT_WIRE).unwrap();
        let len = w.len();
        let new = Request::Post { title: "Ada", text: "tea?", tag: 0 };
        let mut sent = [0u8; crate::msg::MSG_MAX];
        let n = crate::msg::encode(&new, 1, &mut sent).unwrap();
        assert_eq!(&sent[crate::msg::HEADER_LEN..n], &buf[crate::msg::HEADER_LEN..][..len], "no tag adds nothing");
        assert_eq!(crate::msg::decode::<Request>(&sent[..n]).unwrap().1, Ok(new));
    }

    #[test]
    fn the_numbers_follow_the_gfx_ops_and_each_needs_its_capability() {
        assert_eq!((op::POST, op::READ, op::REMOVE, op::TAKE_BACK), (gfx::op::SUBSCRIBE + 1, 10, 11, 12));
        assert!(!op::is_notice(gfx::op::SUBSCRIBE) && op::is_notice(op::POST));
        assert!(op::is_notice(op::TAKE_BACK) && !op::is_notice(op::TAKE_BACK + 1));
        for o in [op::POST, op::TAKE_BACK] {
            assert_eq!(op_needs(id::GFX, o), cap::BACKGROUND);
        }
        assert_eq!(op_needs(id::GFX, gfx::op::SUBSCRIBE), 0);
        for o in [op::READ, op::REMOVE] {
            assert_eq!(op_needs(id::GFX, o), cap::NOTICES);
            assert!(permits(cap::SD_CEILING, id::GFX, o, None).is_err(), "no SD app reads what others posted");
        }
    }
}
