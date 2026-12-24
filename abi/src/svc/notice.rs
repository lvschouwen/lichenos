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
//! - NOTICE_OPEN (#956) needs `cap::NOTICES`: the person chose notice `id`, so its sender is to come to the front. The service
//!   keeps that name (the kernel's, from when it was posted) for a few seconds and marks the notice read. ENOENT: the
//!   notice is gone, or nobody knows who sent it. No request carries an app's name.
//! - NOTICE_TAKE_OPEN needs `cap::SHELL`: the launcher takes that name, once (ENOENT: there is none), and opens the app. Its
//!   payload types are its own, so the launcher does not link the rest.
use super::{gfx, id, payload, proc};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub mod op {
    /// After `gfx::op::SUBSCRIBE` (8), append only.
    pub const POST: u16 = 9;
    pub const READ: u16 = 10;
    pub const REMOVE: u16 = 11;
    pub const TAKE_BACK: u16 = 12;
    pub const OPEN: u16 = 13;
    pub const TAKE_OPEN: u16 = 14;

    /// Whether gfx op `op` is one of the notices'.
    pub const fn is_notice(op: u16) -> bool {
        matches!(op, POST..=TAKE_OPEN)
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

/// How much a notice asks for attention (#874). A number that this Lichen does not know counts as `NORMAL`, so a level can be
/// added later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Level(pub u8);

impl Level {
    /// A banner and one short tone, as far as the person wants them. What a post without a level is.
    pub const NORMAL: Level = Level(0);
    /// No tone.
    pub const QUIET: Level = Level(1);

    pub const fn sounds(self) -> bool {
        self.0 != Level::QUIET.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Post {
        title: &'a str,
        text: &'a str,
        /// The app's own number for what this is about (one per conversation), for TAKE_BACK; 0: none. On the wire only
        /// when it is not 0, so a post from before tags (#957) reads as one without.
        tag: u32,
        /// On the wire after the tag, and only when it is not `NORMAL`: a post from before levels (#874) is a normal one.
        level: Level,
    },
    /// The newest notice with an id below `before`; 0 asks for the newest of all. ENOENT when there is none. `seen`: the
    /// person is looking, so the notice counts as read from now on (and its banner goes); without it nothing changes.
    Read { before: u32, seen: bool },
    /// Take notice `id` away (ENOENT when it is not there), or every notice with 0.
    Remove { id: u32 },
    /// Take away the caller's own notices with `tag`, or every one of its own with 0.
    TakeBack { tag: u32 },
    /// Have the sender of notice `id` opened once the caller has ended.
    Open { id: u32 },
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
    Opening,
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Post { .. } => op::POST,
            Request::Read { .. } => op::READ,
            Request::Remove { .. } => op::REMOVE,
            Request::TakeBack { .. } => op::TAKE_BACK,
            Request::Open { .. } => op::OPEN,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Post { title, text, tag, level } => {
                w.str(title, TITLE_WIRE)?;
                w.str(text, TEXT_WIRE)?;
                if tag != 0 {
                    w.u32(tag)?;
                }
                if level != Level::NORMAL {
                    w.u8(level.0)?;
                }
                Ok(())
            }
            Request::Read { before, seen } => {
                w.u32(before)?;
                w.bool(seen)
            }
            Request::Remove { id } | Request::Open { id } => w.u32(id),
            Request::TakeBack { tag } => w.u32(tag),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::POST => Request::Post {
                title: r.str(TITLE_WIRE)?,
                text: r.str(TEXT_WIRE)?,
                tag: get_tag(r)?,
                level: get_level(r)?,
            },
            op::READ => Request::Read { before: r.u32()?, seen: r.bool()? },
            op::REMOVE => Request::Remove { id: r.u32()? },
            op::TAKE_BACK => Request::TakeBack { tag: r.u32()? },
            op::OPEN => Request::Open { id: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}

/// The tag that may follow a POST's text. A written 0 is refused: no tag has one encoding. Less than a tag is not one: a
/// level is one byte (`get_level`), so the length alone tells which of the two are there.
fn get_tag(r: &mut Reader) -> WireResult<u32> {
    if r.remaining() < 4 {
        return Ok(0);
    }
    match r.u32()? {
        0 => Err(WireError::BadValue),
        tag => Ok(tag),
    }
}

/// The level that may end a POST. A written `NORMAL` is a byte too many: leaving it out is its one encoding.
fn get_level(r: &mut Reader) -> WireResult<Level> {
    if r.remaining() == 0 {
        return Ok(Level::NORMAL);
    }
    match Level(r.u8()?) {
        Level::NORMAL => Err(WireError::Trailing),
        level => Ok(level),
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
            Reply::Opening => op::OPEN,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Posted | Reply::Removed | Reply::TakenBack | Reply::Opening => Ok(()),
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
            op::OPEN => Reply::Opening,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Reply);

/// NOTICE_TAKE_OPEN: which app the person wants opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TakeOpen;

/// Its answer: the app, as the kernel named it when it posted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToOpen<'a> {
    pub app: &'a str,
}

impl TakeOpen {
    fn op_of(&self) -> u16 {
        op::TAKE_OPEN
    }
    fn put_body(&self, _: &mut Writer) -> WireResult<()> {
        Ok(())
    }
    fn get_body(op: u16, _: &mut Reader) -> WireResult<Self> {
        if op == op::TAKE_OPEN {
            Ok(TakeOpen)
        } else {
            Err(WireError::UnknownOp)
        }
    }
}
payload!(TakeOpen, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Request);

impl<'a> ToOpen<'a> {
    fn op_of(&self) -> u16 {
        op::TAKE_OPEN
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        w.str(self.app, proc::NAME_MAX)
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        if op == op::TAKE_OPEN {
            Ok(ToOpen { app: r.str(proc::NAME_MAX)? })
        } else {
            Err(WireError::UnknownOp)
        }
    }
}
payload!(ToOpen<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Reply);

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
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 0, level: Level::NORMAL },
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 3, level: Level::NORMAL },
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 0, level: Level::QUIET },
                Request::Post { title: "Town square", text: "Ada: tea at the tent", tag: 3, level: Level(200) },
                Request::Read { before: 0, seen: true },
                Request::Remove { id: 7 },
                Request::TakeBack { tag: 3 },
                Request::Open { id: 7 },
            ]
        );
        assert!((op::POST..=op::OPEN).all(|o| ops[o as usize]));
        let item = Item { id: 9, age_s: 61, new: true, app: "lichen-meshcore", title: "Town square", text: "Ada: tea" };
        let ops = check_payload!(
            Reply,
            &[Reply::Posted, Reply::Item(item), Reply::Removed, Reply::TakenBack, Reply::Opening]
        );
        assert!((op::POST..=op::OPEN).all(|o| ops[o as usize]));
    }

    #[test]
    fn what_to_open_round_trips_in_types_of_its_own() {
        assert!(check_payload!(TakeOpen, &[TakeOpen])[op::TAKE_OPEN as usize]);
        let long = "w".repeat(proc::NAME_MAX);
        assert!(
            check_payload!(ToOpen, &[ToOpen { app: "lichen-meshcore" }, ToOpen { app: &long }])[op::TAKE_OPEN as usize]
        );
        // neither set reads the other's op
        let mut buf = [0u8; crate::msg::MSG_MAX];
        let n = crate::msg::encode(&TakeOpen, 1, &mut buf).unwrap();
        assert!(crate::msg::decode::<Request>(&buf[..n]).is_err());
        let n = crate::msg::encode(&Request::Open { id: 7 }, 1, &mut buf).unwrap();
        assert!(crate::msg::decode::<TakeOpen>(&buf[..n]).is_err());
    }

    #[test]
    fn the_longest_of_everything_fits_a_message() {
        let long = [b'w'; TEXT_WIRE];
        let s = |n: usize| core::str::from_utf8(&long[..n]).unwrap();
        let mut buf = [0u8; crate::msg::MSG_MAX];
        let post = Request::Post { title: s(TITLE_WIRE), text: s(TEXT_WIRE), tag: u32::MAX, level: Level(255) };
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
        let new = Request::Post { title: "Ada", text: "tea?", tag: 0, level: Level::NORMAL };
        let mut sent = [0u8; crate::msg::MSG_MAX];
        let n = crate::msg::encode(&new, 1, &mut sent).unwrap();
        assert_eq!(&sent[crate::msg::HEADER_LEN..n], &buf[crate::msg::HEADER_LEN..][..len], "no tag adds nothing");
        assert_eq!(crate::msg::decode::<Request>(&sent[..n]).unwrap().1, Ok(new));
    }

    /// The same for one from before levels (#874): it ends after the tag, and is a normal one.
    #[test]
    fn a_post_from_before_levels_still_reads_and_sounds() {
        let mut buf = [0u8; 64];
        let mut w = Writer::new(&mut buf);
        w.str("Ada", TITLE_WIRE).unwrap();
        w.str("tea?", TEXT_WIRE).unwrap();
        w.u32(7).unwrap();
        let len = w.len();
        let mut r = Reader::new(&buf[..len]);
        let old = Request::get_body(op::POST, &mut r).unwrap();
        assert_eq!(old, Request::Post { title: "Ada", text: "tea?", tag: 7, level: Level::NORMAL });
        assert!(r.finish().is_ok());
        assert!(Level::NORMAL.sounds() && !Level::QUIET.sounds());
        assert!((2..=255).all(|l| Level(l).sounds()), "a level from later is a normal one here");
    }

    #[test]
    fn the_numbers_follow_the_gfx_ops_and_each_needs_its_capability() {
        assert_eq!((op::POST, op::READ, op::REMOVE, op::TAKE_BACK), (gfx::op::SUBSCRIBE + 1, 10, 11, 12));
        assert!(!op::is_notice(gfx::op::SUBSCRIBE) && op::is_notice(op::POST));
        assert_eq!((op::OPEN, op::TAKE_OPEN), (13, 14));
        assert!(op::is_notice(op::TAKE_OPEN) && !op::is_notice(op::TAKE_OPEN + 1));
        for o in [op::POST, op::TAKE_BACK] {
            assert_eq!(op_needs(id::GFX, o), cap::BACKGROUND);
        }
        assert_eq!(op_needs(id::GFX, gfx::op::SUBSCRIBE), 0);
        for (o, needs) in [
            (op::READ, cap::NOTICES),
            (op::REMOVE, cap::NOTICES),
            (op::OPEN, cap::NOTICES),
            (op::TAKE_OPEN, cap::SHELL),
        ] {
            assert_eq!(op_needs(id::GFX, o), needs);
            assert!(
                permits(cap::SD_CEILING, id::GFX, o, None).is_err(),
                "no SD app reads others' notices or opens an app"
            );
        }
    }
}
