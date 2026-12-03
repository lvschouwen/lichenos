//! The degraded-boot gate (#682 K1): one decision, before prod starts any app, whether this boot runs apps at all.
//! A degraded boot starts none but keeps the kernel, its console and its watchdog running, reports the reason once
//! (`apps: none (<reason>)`) and in the console's `boot` reply, and writes no GOOD (the kernel confirms it as SAFE:
//! the backstop is cleared, the slot is not promoted).
//!
//! Degraded, in this order (the first that holds is the reason):
//! - the stage booted SAFE (BootInfo FLAG_SAFE: a crash loop, or only BAD slots, #681);
//! - a1 is the BootInfo address but the block fails validation (CRC, magic, major, size; review-681 L5): a stage ran,
//!   but whether it asked for SAFE is unknown, so the boot is treated as one;
//! - core 0 or core 1 is not on the kernel's PMA table (the ROM's was not there to program, or core 1's read back
//!   differently; review-662a L4): the apps' PSRAM attributes would be unknown;
//! - PSRAM is not up, or smaller than `palloc::PSRAM_BYTES` (MR2 density, #662): the arenas assume the whole chip.
//!
//! Core 1 runs its tick, and with it its heartbeat, only once it has apps (OP_PROCS), so a degraded boot's watch
//! expects core 0's heartbeat only (`beating`).
use crate::crash::BootFacts;
use crate::palloc::PSRAM_BYTES;

/// What kmain found in a1 (boot-core `bootinfo::recognise`), as the gate and the health policy need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handoff {
    /// a1 is not the BootInfo address: load-ram, no stage ran.
    LoadRam,
    /// a1 is the BootInfo address but the block is bad: a stage ran (its RWDT is live), what it decided is unknown.
    Invalid,
    /// A valid BootInfo: its FLAG_SAFE, its FLAG_TRIAL and core 0's ROM reset reason.
    Stage { safe: bool, trial: bool, reset_reason: u32 },
}

impl Handoff {
    /// The health policy's facts to arm with, None for load-ram (unarmed: a crash parks). An invalid block arms as a
    /// stage boot (review-681 L5): the stage's RWDT is running and its crash-loop count is the only recovery left, so
    /// a crash must reset, not halt. Its reset reason is unknown (0), so an RWDT reset before it is not counted.
    pub const fn boot_facts(self) -> Option<BootFacts> {
        match self {
            Self::LoadRam => None,
            Self::Invalid => Some(BootFacts { stage: true, trial: false, reset_reason: 0 }),
            Self::Stage { trial, reset_reason, .. } => Some(BootFacts { stage: true, trial, reset_reason }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Degraded {
    Safe,
    /// The stage's BootInfo failed validation.
    BootInfo,
    /// This core's PMA is not the kernel's table.
    Pma(u8),
    Psram,
}

impl Degraded {
    /// For the log line `apps: none (<reason>)`.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Safe => "SAFE",
            Self::BootInfo => "BootInfo invalid",
            Self::Pma(0) => "PMA core 0 not the kernel's table",
            Self::Pma(_) => "PMA core 1 not the kernel's table",
            Self::Psram => "PSRAM down or short",
        }
    }

    /// For the console's `boot` reply (`degraded=<token>`): no space, no `=`.
    pub const fn token(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::BootInfo => "bootinfo",
            Self::Pma(0) => "pma0",
            Self::Pma(_) => "pma1",
            Self::Psram => "psram",
        }
    }
}

/// What the kernel found by the time it would start the apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// What a1 held (the health bench's `safe` injection reports a SAFE stage).
    pub boot: Handoff,
    /// Each core runs on the kernel's PMA table.
    pub pma: [bool; 2],
    /// The PSRAM size init found (MR2 density); None when PSRAM did not come up.
    pub psram_bytes: Option<usize>,
}

/// None: start the apps. Some: start none, for this reason.
pub fn gate(f: &Facts) -> Option<Degraded> {
    match f.boot {
        Handoff::Stage { safe: true, .. } => return Some(Degraded::Safe),
        Handoff::Invalid => return Some(Degraded::BootInfo),
        _ => {}
    }
    if let Some(core) = (0..2u8).find(|&c| !f.pma[c as usize]) {
        return Some(Degraded::Pma(core));
    }
    match f.psram_bytes {
        Some(b) if b >= PSRAM_BYTES => None,
        _ => Some(Degraded::Psram),
    }
}

/// The cores whose heartbeat the health watch expects (`crash::Watch::cores`): core 1 beats only once it runs apps.
pub fn beating(d: Option<Degraded>) -> [bool; 2] {
    [true, d.is_none()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGE: Handoff = Handoff::Stage { safe: false, trial: false, reset_reason: 3 };
    const SAFE: Handoff = Handoff::Stage { safe: true, trial: false, reset_reason: 3 };
    const OK: Facts = Facts { boot: STAGE, pma: [true; 2], psram_bytes: Some(PSRAM_BYTES) };
    const ALL: [Degraded; 5] =
        [Degraded::Safe, Degraded::BootInfo, Degraded::Pma(0), Degraded::Pma(1), Degraded::Psram];

    #[test]
    fn a_healthy_boot_starts_its_apps() {
        assert_eq!(gate(&OK), None);
        assert_eq!(gate(&Facts { boot: Handoff::LoadRam, ..OK }), None, "load-ram is not degraded");
        assert_eq!(beating(gate(&OK)), [true, true]);
    }

    #[test]
    fn each_reason_alone_stops_the_apps() {
        assert_eq!(gate(&Facts { boot: SAFE, ..OK }), Some(Degraded::Safe));
        assert_eq!(gate(&Facts { boot: Handoff::Invalid, ..OK }), Some(Degraded::BootInfo));
        assert_eq!(gate(&Facts { pma: [false, true], ..OK }), Some(Degraded::Pma(0)));
        assert_eq!(gate(&Facts { pma: [true, false], ..OK }), Some(Degraded::Pma(1)));
        assert_eq!(gate(&Facts { psram_bytes: None, ..OK }), Some(Degraded::Psram));
        assert_eq!(gate(&Facts { psram_bytes: Some(PSRAM_BYTES / 2), ..OK }), Some(Degraded::Psram));
        assert_eq!(gate(&Facts { psram_bytes: Some(PSRAM_BYTES * 2), ..OK }), None, "a larger chip is fine");
        let trial = Handoff::Stage { safe: false, trial: true, reset_reason: 9 };
        assert_eq!(gate(&Facts { boot: trial, ..OK }), None, "a TRIAL is not degraded");
    }

    #[test]
    fn safe_wins_then_bootinfo_then_core_0_then_psram() {
        let all = Facts { boot: SAFE, pma: [false; 2], psram_bytes: None };
        assert_eq!(gate(&all), Some(Degraded::Safe));
        assert_eq!(gate(&Facts { boot: Handoff::Invalid, ..all }), Some(Degraded::BootInfo));
        assert_eq!(gate(&Facts { boot: STAGE, ..all }), Some(Degraded::Pma(0)));
        assert_eq!(gate(&Facts { boot: STAGE, pma: [true, false], ..all }), Some(Degraded::Pma(1)));
        assert_eq!(gate(&Facts { psram_bytes: None, ..OK }).map(|d| beating(Some(d))), Some([true, false]));
    }

    /// review-681 L5: what a1 held decides whether the crash path is armed. An invalid block is a stage boot: a crash
    /// resets (the stage's count recovers it) instead of halting at the budget, and the confirm runs (it writes
    /// nothing without a BootInfo, so the stage's backstop is left alone).
    #[test]
    fn an_invalid_bootinfo_arms_as_a_stage_boot() {
        use crate::crash::{Action, RESET_BUDGET};
        assert_eq!(Handoff::LoadRam.boot_facts(), None);
        let bad = Handoff::Invalid.boot_facts().expect("armed");
        assert_eq!(bad.after_crash(RESET_BUDGET + 3), Action::Reset);
        assert!(bad.confirms());
        assert!(!bad.counts_rwdt_reset(), "reset reason unknown: an RWDT reset before it is not counted");
        assert_eq!(bad, BootFacts { stage: true, trial: false, reset_reason: 0 });
        let s = Handoff::Stage { safe: true, trial: true, reset_reason: 9 }.boot_facts();
        assert_eq!(s, Some(BootFacts { stage: true, trial: true, reset_reason: 9 }));
        assert!(s.unwrap().counts_rwdt_reset());
        // and without a stage the old budget halts
        assert_eq!(BootFacts::default().after_crash(RESET_BUDGET + 1), Action::Halt);
    }

    #[test]
    fn the_reasons_read_and_tokenise() {
        assert_eq!(Degraded::Safe.reason(), "SAFE");
        for (i, d) in ALL.iter().enumerate() {
            assert!(d.token().bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()), "{d:?}");
            assert!(ALL[..i].iter().all(|e| e.token() != d.token() && e.reason() != d.reason()), "{d:?} unique");
        }
    }
}
