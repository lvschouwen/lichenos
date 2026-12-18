//! Installing an app package from the card and the publishers the owner trusts (#863, #864), as the system service
//! carries them. The Apps core app starts an install, shows where it is and lists and revokes publishers (it shares core place 3 with
//! the Updater, which keeps to firmware updates). No op
//! confirms or adds a publisher: the kernel takes that only from its own key scan (`kcore::pubtrust`).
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
        Done = 4,
        /// Ended with `reason`.
        Failed = 5,
    }
}

/// PKG_STATUS's reply. Wire: phase u8, reason str, then publisher (8 raw), title str, version str, caps u32: the
/// question's content, zeros and empty strings outside `Asking`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PkgStatus<'a> {
    pub phase: Phase,
    pub reason: &'a str,
    pub publisher: [u8; ID_LEN],
    /// The publisher's own claim, not verified by anything.
    pub title: &'a str,
    pub version: &'a str,
    pub caps: u32,
}

impl<'a> PkgStatus<'a> {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        self.phase.put(w)?;
        w.str(self.reason, REASON_MAX)?;
        w.raw(&self.publisher)?;
        w.str(self.title, TITLE_MAX)?;
        w.str(self.version, VERSION_MAX)?;
        w.u32(self.caps)
    }
    pub fn get(r: &mut Reader<'a>) -> WireResult<Self> {
        let (phase, reason) = (Phase::get(r)?, r.str(REASON_MAX)?);
        let mut publisher = [0u8; ID_LEN];
        publisher.copy_from_slice(r.raw(ID_LEN)?);
        Ok(PkgStatus {
            phase,
            reason,
            publisher,
            title: r.str(TITLE_MAX)?,
            version: r.str(VERSION_MAX)?,
            caps: r.u32()?,
        })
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
        };
        let mut b = [0u8; 128];
        let mut w = Writer::new(&mut b);
        s.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(PkgStatus::get(&mut Reader::new(&b[..n])).unwrap(), s);
        let p = Publisher { count: 2, id: Some([9; ID_LEN]) };
        let mut w = Writer::new(&mut b);
        p.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(Publisher::get(&mut Reader::new(&b[..n])).unwrap(), p);
        assert!(Publisher { count: 9, id: None }.put(&mut Writer::new(&mut b)).is_err());
    }
}
