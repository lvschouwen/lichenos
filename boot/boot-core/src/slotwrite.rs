//! When the kernel may rewrite the other kernel slot (#640, the P4 inactive-slot writer): feature `writer`, the kernel
//! only. The writer's first erase destroys the other slot's image, which is the running pair's only fallback, so it may
//! start only when the running slot does not need one: the stage booted it as a plain boot of the v3 layout (no trial,
//! no SAFE, no crash loop), and the bootstate record already holds it GOOD for exactly this image. Otherwise nothing is
//! erased.
use crate::bootinfo::{self, BootInfo};
use crate::bootstate::{Record, State};
use crate::layout::LAYOUT_ID;

/// Why the other slot may not be written now; `name` is the console's `reason=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refuse {
    /// No BootInfo: a load-ram kernel, which no slot booted.
    NoBootInfo,
    /// The flash table is not the v3 layout's.
    Layout,
    /// The running slot is itself a trial: its GOOD is not written yet, the other slot is its rollback.
    Trial,
    /// A SAFE or crash-loop boot: the running slot is not known to work.
    NotHealthy,
    /// No bootstate record, or it does not hold the running slot GOOD for this image.
    NotGood,
}

impl Refuse {
    pub const fn name(self) -> &'static str {
        match self {
            Refuse::NoBootInfo => "no_bootinfo",
            Refuse::Layout => "layout",
            Refuse::Trial => "on_trial",
            Refuse::NotHealthy => "not_healthy",
            Refuse::NotGood => "not_good",
        }
    }
}

/// The slot the kernel may rewrite (the one it did not boot from), or why not.
pub fn other_slot(rec: Option<&Record>, info: Option<&BootInfo>) -> Result<u8, Refuse> {
    let info = info.ok_or(Refuse::NoBootInfo)?;
    if info.layout_id != LAYOUT_ID {
        return Err(Refuse::Layout);
    }
    if info.flags & bootinfo::FLAG_TRIAL != 0 {
        return Err(Refuse::Trial);
    }
    if info.flags & (bootinfo::FLAG_SAFE | bootinfo::FLAG_CRASH) != 0 {
        return Err(Refuse::NotHealthy);
    }
    let own = info.slot & 1;
    let s = rec.ok_or(Refuse::NotGood)?.slots[usize::from(own)];
    if s.state != State::Good || s.sha8[..] != info.sha256[..8] {
        return Err(Refuse::NotGood);
    }
    Ok(own ^ 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::tests::rec;

    fn booted(slot: u8, flags: u8) -> BootInfo {
        let mut sha256 = [0u8; 32];
        sha256[..8].copy_from_slice(&if slot == 0 { [0xA0; 8] } else { [0xB1; 8] });
        BootInfo { slot, flags, layout_id: LAYOUT_ID, sha256, ..BootInfo::default() }
    }

    #[test]
    fn a_plain_boot_of_a_good_slot_may_write_the_other_slot() {
        let r = rec(4, 0, State::Good, State::Good);
        assert_eq!(other_slot(Some(&r), Some(&booted(0, 0))), Ok(1));
        assert_eq!(other_slot(Some(&r), Some(&booted(1, 0))), Ok(0));
        // the other slot's state does not matter: it is what gets replaced
        let r = rec(4, 1, State::Bad, State::Good);
        assert_eq!(other_slot(Some(&r), Some(&booted(1, bootinfo::FLAG_FALLBACK))), Ok(0));
    }

    /// The fallback is needed, or the running slot is not proven: nothing may be erased.
    #[test]
    fn the_only_fallback_is_never_written() {
        let r = rec(4, 0, State::Good, State::Good);
        assert_eq!(other_slot(Some(&r), None), Err(Refuse::NoBootInfo));
        let mut foreign = booted(0, 0);
        foreign.layout_id = 0;
        assert_eq!(other_slot(Some(&r), Some(&foreign)), Err(Refuse::Layout));
        assert_eq!(other_slot(Some(&r), Some(&booted(0, bootinfo::FLAG_TRIAL))), Err(Refuse::Trial));
        assert_eq!(other_slot(Some(&r), Some(&booted(0, bootinfo::FLAG_SAFE))), Err(Refuse::NotHealthy));
        assert_eq!(other_slot(Some(&r), Some(&booted(0, bootinfo::FLAG_CRASH))), Err(Refuse::NotHealthy));
        assert_eq!(other_slot(None, Some(&booted(0, 0))), Err(Refuse::NotGood));
        // the running slot still a trial in the record, BAD, or GOOD for another image
        for s in [State::Trial, State::Bad, State::Empty] {
            assert_eq!(other_slot(Some(&rec(4, 0, s, State::Good)), Some(&booted(0, 0))), Err(Refuse::NotGood));
        }
        let mut other_image = booted(0, 0);
        other_image.sha256[3] ^= 1;
        assert_eq!(other_slot(Some(&r), Some(&other_image)), Err(Refuse::NotGood));
    }
}
