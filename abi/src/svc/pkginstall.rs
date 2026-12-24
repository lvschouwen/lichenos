//! Installing an app package from the card and the publishers the owner trusts (#863, #864), as the system service
//! carries them. The Apps core app starts an install, shows where it is and lists and revokes publishers (the Updater keeps
//! to firmware updates). No op confirms or adds a publisher: the kernel takes that only from its own key scan
//! (`kcore::pubtrust`).
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const ID_LEN: usize = 8;
pub const REASON_MAX: usize = 32;
pub const TITLE_MAX: usize = 32;
pub const VERSION_MAX: usize = crate::manifest::VERSION_MAX;
/// How many publishers the kernel trusts at most.
pub const PUBLISHERS_MAX: usize = 8;

wire_enum! {
    /// Where the install is.
    pub enum Phase {
        Idle = 0,
        /// The package is being read from the card.
        Reading = 1,
        /// An unknown publisher: the owner is asked at the badge (a key press there is the only answer).
        Asking = 2,
        Writing = 3,
        /// The app is installed. A `reason` that is not empty names what did not work all the same: `secret_pin`, the app
        /// cannot read what it kept before until it is installed again (#896).
        Done = 4,
        /// Ended with `reason`.
        Failed = 5,
    }
}

wire_enum! {
    /// What the owner is asked while `Phase::Asking`.
    pub enum Question {
        /// Whether to trust an unknown publisher (and install this app of theirs).
        Publisher = 0,
        /// A trusted publisher's app that is not installed (#968): whether it may be, with its rights.
        NewApp = 1,
        /// A trusted publisher's update that gets more than the installed version has.
        MoreRights = 2,
    }
}

/// PKG_STATUS's reply. Wire: phase u8, reason str, then publisher (8 raw), title str, version str, caps u32: the
/// question's content, zeros and empty strings outside `Asking`. At the end come question u8, heap u32, shm u32 and
/// services u32 (#968), left out when they would say `Publisher` and three zeros, so one encoding per value stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PkgStatus<'a> {
    pub phase: Phase,
    pub reason: &'a str,
    pub publisher: [u8; ID_LEN],
    /// The publisher's own claim, not verified by anything.
    pub title: &'a str,
    pub version: &'a str,
    /// The app's rights; of `Question::MoreRights` only the new ones.
    pub caps: u32,
    pub question: Question,
    /// The memory granted in bytes: the heap block past the default heap, and the graphics memory; 0 for none beyond
    /// what every app has. Of `MoreRights` only one that grew.
    pub heap: u32,
    pub shm: u32,
    /// Service bits (`svc::id`) that give something without a capability; of `MoreRights` only new ones.
    pub services: u32,
}

impl<'a> PkgStatus<'a> {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        self.phase.put(w)?;
        w.str(self.reason, REASON_MAX)?;
        w.raw(&self.publisher)?;
        w.str(self.title, TITLE_MAX)?;
        w.str(self.version, VERSION_MAX)?;
        w.u32(self.caps)?;
        if self.question == Question::Publisher && self.heap | self.shm | self.services == 0 {
            return Ok(());
        }
        self.question.put(w)?;
        w.u32(self.heap)?;
        w.u32(self.shm)?;
        w.u32(self.services)
    }
    pub fn get(r: &mut Reader<'a>) -> WireResult<Self> {
        let (phase, reason) = (Phase::get(r)?, r.str(REASON_MAX)?);
        let mut publisher = [0u8; ID_LEN];
        publisher.copy_from_slice(r.raw(ID_LEN)?);
        let (title, version, caps) = (r.str(TITLE_MAX)?, r.str(VERSION_MAX)?, r.u32()?);
        let (mut question, mut heap, mut shm, mut services) = (Question::Publisher, 0, 0, 0);
        if r.remaining() != 0 {
            question = Question::get(r)?;
            (heap, shm, services) = (r.u32()?, r.u32()?, r.u32()?);
            if question == Question::Publisher && heap | shm | services == 0 {
                return Err(WireError::BadValue);
            }
        }
        Ok(PkgStatus { phase, reason, publisher, title, version, caps, question, heap, shm, services })
    }
}

/// PUBLISHERS' reply: trusted publisher `index` (None: past the end) of `count`. Ids only, never keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Publisher {
    pub count: u8,
    pub id: Option<[u8; ID_LEN]>,
}

impl Publisher {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        if usize::from(self.count) > PUBLISHERS_MAX {
            return Err(WireError::BadValue);
        }
        w.u8(self.count)?;
        w.bool(self.id.is_some())?;
        w.raw(&self.id.unwrap_or([0; ID_LEN]))
    }
    pub fn get(r: &mut Reader<'_>) -> WireResult<Self> {
        let count = r.u8()?;
        let some = r.bool()?;
        let mut id = [0u8; ID_LEN];
        id.copy_from_slice(r.raw(ID_LEN)?);
        if usize::from(count) > PUBLISHERS_MAX || (!some && id != [0; ID_LEN]) {
            return Err(WireError::BadValue);
        }
        Ok(Publisher { count, id: some.then_some(id) })
    }
}

/// The five requests an app that installs, removes and revokes makes, as their own payload type. Wire-identical to the same
/// variants of `system::Request` (a test pins it), but an app that sends only these links only their encoding: the whole
/// system service's request and reply codecs are 3.6 KB of a 64 KiB core app (#864). A server never decodes this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkgRequest<'a> {
    Install { id: &'a str },
    Status,
    Publishers { index: u8 },
    Revoke { id: [u8; ID_LEN] },
    Remove { id: &'a str },
}

impl PkgRequest<'_> {
    #[inline(always)]
    fn op_of(&self) -> u16 {
        use super::system::op;
        match self {
            PkgRequest::Install { .. } => op::PKG_INSTALL,
            PkgRequest::Status => op::PKG_STATUS,
            PkgRequest::Publishers { .. } => op::PUBLISHERS,
            PkgRequest::Revoke { .. } => op::PUBLISHER_REVOKE,
            PkgRequest::Remove { .. } => op::APP_REMOVE,
        }
    }
    #[inline(always)]
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            PkgRequest::Install { id } | PkgRequest::Remove { id } => w.str(id, super::proc::NAME_MAX),
            PkgRequest::Status => Ok(()),
            PkgRequest::Publishers { index } => w.u8(index),
            PkgRequest::Revoke { id } => w.raw(&id),
        }
    }
    fn get_body(_: u16, _: &mut Reader<'_>) -> WireResult<Self> {
        Err(WireError::UnknownOp)
    }
}
super::payload!(
    PkgRequest<'a>,
    super::id::SYSTEM,
    super::system::VERSION_MIN,
    super::system::VERSION,
    crate::msg::Kind::Request
);

/// The replies to `PkgRequest`, wire-identical to `system::Reply`'s five variants for those ops. A client never encodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkgReply<'a> {
    Accepted,
    Status(PkgStatus<'a>),
    Publisher(Publisher),
    Revoked,
    Removed,
}

impl<'a> PkgReply<'a> {
    fn op_of(&self) -> u16 {
        use super::system::op;
        match self {
            PkgReply::Accepted => op::PKG_INSTALL,
            PkgReply::Status(_) => op::PKG_STATUS,
            PkgReply::Publisher(_) => op::PUBLISHERS,
            PkgReply::Revoked => op::PUBLISHER_REVOKE,
            PkgReply::Removed => op::APP_REMOVE,
        }
    }
    fn put_body(&self, _: &mut Writer) -> WireResult<()> {
        Err(WireError::UnknownOp)
    }
    #[inline(always)]
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        use super::system::op as o;
        Ok(match op {
            o::PKG_INSTALL => PkgReply::Accepted,
            o::PKG_STATUS => PkgReply::Status(PkgStatus::get(r)?),
            o::PUBLISHERS => PkgReply::Publisher(Publisher::get(r)?),
            o::PUBLISHER_REVOKE => PkgReply::Revoked,
            o::APP_REMOVE => PkgReply::Removed,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
super::payload!(
    PkgReply<'a>,
    super::id::SYSTEM,
    super::system::VERSION_MIN,
    super::system::VERSION,
    crate::msg::Kind::Reply
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_publisher_round_trip_and_refuse_bad_values() {
        let s = PkgStatus {
            phase: Phase::Asking,
            reason: "",
            publisher: [1, 2, 3, 4, 5, 6, 7, 8],
            title: "Tetris",
            version: "1.0.0",
            caps: 0x14,
            question: Question::Publisher,
            heap: 0,
            shm: 0,
            services: 0,
        };
        let mut b = [0u8; 128];
        let mut w = Writer::new(&mut b);
        s.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(PkgStatus::get(&mut Reader::new(&b[..n])).unwrap(), s);
        // #968: the fields at the end, there only when they say something
        let more = PkgStatus { question: Question::MoreRights, heap: 2 << 20, shm: 4096, services: 1 << 16, ..s };
        let mut c = [0u8; 128];
        let mut w = Writer::new(&mut c);
        more.put(&mut w).unwrap();
        let m = w.len();
        assert_eq!((m, &c[..n]), (n + 13, &b[..n]));
        assert_eq!(PkgStatus::get(&mut Reader::new(&c[..m])).unwrap(), more);
        assert!(PkgStatus::get(&mut Reader::new(&c[..m - 1])).is_err(), "cut short");
        c[n] = Question::Publisher as u8;
        assert!(PkgStatus::get(&mut Reader::new(&c[..m])).is_ok(), "a publisher question may name memory");
        c[n + 1..m].fill(0);
        assert!(PkgStatus::get(&mut Reader::new(&c[..m])).is_err(), "an empty tail is not written");
        let p = Publisher { count: 2, id: Some([9; ID_LEN]) };
        let mut w = Writer::new(&mut b);
        p.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(Publisher::get(&mut Reader::new(&b[..n])).unwrap(), p);
        assert!(Publisher { count: 9, id: None }.put(&mut Writer::new(&mut b)).is_err());
    }

    #[test]
    fn the_narrow_payloads_are_wire_identical_to_the_system_services() {
        use crate::msg::{decode, encode};
        use crate::svc::system::{Reply, Request};
        let mut a = [0u8; 256];
        let mut b = [0u8; 256];
        let pairs: [(PkgRequest, Request); 5] = [
            (PkgRequest::Install { id: "tetris" }, Request::PkgInstall { id: "tetris" }),
            (PkgRequest::Status, Request::PkgStatus),
            (PkgRequest::Publishers { index: 3 }, Request::Publishers { index: 3 }),
            (PkgRequest::Revoke { id: [7; 8] }, Request::PublisherRevoke { id: [7; 8] }),
            (PkgRequest::Remove { id: "tetris" }, Request::AppRemove { id: "tetris" }),
        ];
        for (n, w) in pairs {
            let (la, lb) = (encode(&n, 5, &mut a).unwrap(), encode(&w, 5, &mut b).unwrap());
            assert_eq!(a[..la], b[..lb], "{n:?}");
        }
        let st = PkgStatus {
            phase: Phase::Asking,
            reason: "",
            publisher: [1; 8],
            title: "T",
            version: "1",
            caps: 4,
            question: Question::NewApp,
            heap: 1,
            shm: 2,
            services: 4,
        };
        let replies: [(Reply, PkgReply); 5] = [
            (Reply::PkgAccepted, PkgReply::Accepted),
            (Reply::PkgStatus(st), PkgReply::Status(st)),
            (
                Reply::Publisher(Publisher { count: 1, id: Some([2; 8]) }),
                PkgReply::Publisher(Publisher { count: 1, id: Some([2; 8]) }),
            ),
            (Reply::PublisherRevoked, PkgReply::Revoked),
            (Reply::AppRemoved, PkgReply::Removed),
        ];
        for (w, n) in replies {
            let lb = encode(&w, 9, &mut b).unwrap();
            let (_, got) = decode::<PkgReply>(&b[..lb]).unwrap();
            assert_eq!(got.unwrap(), n);
        }
        // any other op is not this type's
        let lb = encode(&Reply::Logged, 9, &mut b).unwrap();
        assert!(decode::<PkgReply>(&b[..lb]).map_or(true, |(_, r)| r.is_err()));
    }
}
