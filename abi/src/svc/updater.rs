//! The updater's view of the system service (#640, #861): the status of the P4 slot update and its C6 pair, and the
//! install from the card. The ops are the system service's (`system::op::UPDATER_*`, the caller needs `cap::UPDATE` for
//! the mutating two); the types live here to keep `system.rs` small.
//!
//! The signed update manifest, the P4 slot image and the C6 bundle are three files on the card. The kernel verifies the
//! manifest against its trusted keys and the installed version before it erases anything, writes the other P4 slot,
//! installs the paired C6 bundle and only then sets TRIAL (`kernel::p4up`); the app only names the files and shows
//! where the update is and why it was refused. Progress and the refusal reason come from the kernel, never from the app.
use crate::wire::{wire_enum, Reader, WireEnum, WireResult, Writer};

/// The longest card path of an update file (a storage job's path).
pub const PATH_MAX: usize = crate::svc::blk::JOB_PATH_MAX;
/// The longest refusal reason (the kernel's short names, `sig_bad`, `not_confirmed`, ...).
pub const REASON_MAX: usize = 32;
/// `UpdaterStatus::slot` when the kernel was not booted from a known slot.
pub const NO_SLOT: u8 = 255;

wire_enum! {
    /// Where the update is.
    pub enum Phase {
        Idle = 0,
        /// The signed manifest is being read from the card and checked.
        Manifest = 1,
        /// The P4 slot image is being written into the other slot.
        Writing = 2,
        /// The written slot is being verified.
        Verifying = 3,
        /// The C6 bundle of the pair is being installed.
        Pairing = 4,
        /// The pair is installed and TRIAL is set: reboot to try it.
        Staged = 5,
        /// The last install ended with `reason`.
        Failed = 6,
    }
}

wire_enum! {
    /// A kernel slot's state in the boot record.
    pub enum SlotState {
        Empty = 0,
        Trial = 1,
        Good = 2,
        Bad = 3,
        /// The boot record could not be read.
        Unknown = 4,
    }
}

/// STATUS's reply. Wire: phase u8, slot u8, version u32, running u8, other u8, preferred u8, c6_fw u32, progress u16
/// (permille of all the update writes: the P4 image, the slot's copy of the C6 software, the C6), reason (str).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status<'a> {
    pub phase: Phase,
    /// The running kernel's slot (0 = a, 1 = b), `NO_SLOT` when unknown.
    pub slot: u8,
    /// The running image's version (`updsig::IMAGE_VERSION`).
    pub version: u32,
    pub running: SlotState,
    pub other: SlotState,
    /// The slot the next boot prefers (`NO_SLOT` when unknown): the other slot while a TRIAL is set.
    pub preferred: u8,
    /// The firmware id of the C6 image the last install paired (0: none this boot).
    pub c6_fw: u32,
    pub progress: u16,
    /// Why the last install failed (`Phase::Failed`), empty otherwise.
    pub reason: &'a str,
}

impl<'a> Status<'a> {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        if self.progress > 1000 {
            return Err(crate::wire::WireError::BadValue);
        }
        self.phase.put(w)?;
        w.u8(self.slot)?;
        w.u32(self.version)?;
        self.running.put(w)?;
        self.other.put(w)?;
        w.u8(self.preferred)?;
        w.u32(self.c6_fw)?;
        w.u16(self.progress)?;
        w.str(self.reason, REASON_MAX)
    }

    pub fn get(r: &mut Reader<'a>) -> WireResult<Self> {
        let s = Status {
            phase: Phase::get(r)?,
            slot: r.u8()?,
            version: r.u32()?,
            running: SlotState::get(r)?,
            other: SlotState::get(r)?,
            preferred: r.u8()?,
            c6_fw: r.u32()?,
            progress: r.u16()?,
            reason: r.str(REASON_MAX)?,
        };
        if s.progress > 1000 {
            return Err(crate::wire::WireError::BadValue);
        }
        Ok(s)
    }
}

/// INSTALL's request: the three files on the card. Wire: manifest, image, c6 (str each, at most `PATH_MAX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Install<'a> {
    pub manifest: &'a str,
    pub image: &'a str,
    pub c6: &'a str,
}

impl<'a> Install<'a> {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        w.str(self.manifest, PATH_MAX)?;
        w.str(self.image, PATH_MAX)?;
        w.str(self.c6, PATH_MAX)
    }
    pub fn get(r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(Install { manifest: r.str(PATH_MAX)?, image: r.str(PATH_MAX)?, c6: r.str(PATH_MAX)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_install_round_trip_and_refuse_bad_values() {
        let s = Status {
            phase: Phase::Failed,
            slot: 0,
            version: 7,
            running: SlotState::Good,
            other: SlotState::Empty,
            preferred: 0,
            c6_fw: 0,
            progress: 999,
            reason: "sig_bad",
        };
        let mut b = [0u8; 96];
        let mut w = Writer::new(&mut b);
        s.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(Status::get(&mut Reader::new(&b[..n])).unwrap(), s);
        let mut over = s;
        over.progress = 1001;
        assert!(over.put(&mut Writer::new(&mut b)).is_err());
        let i = Install { manifest: "/update/m.sig", image: "/update/p4.bin", c6: "/update/c6.bundle" };
        let mut w = Writer::new(&mut b);
        i.put(&mut w).unwrap();
        let n = w.len();
        assert_eq!(Install::get(&mut Reader::new(&b[..n])).unwrap(), i);
    }
}
