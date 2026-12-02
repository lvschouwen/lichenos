//! The degraded-boot gate (#682 K1): one decision, before prod starts any app, whether this boot runs apps at all.
//! A degraded boot starts none but keeps the kernel, its console and its watchdog running, reports the reason once
//! (`apps: none (<reason>)`) and in the console's `boot` reply, and writes no GOOD (the kernel confirms it as SAFE:
//! the backstop is cleared, the slot is not promoted).
//!
//! Degraded, in this order (the first that holds is the reason):
//! - the stage booted SAFE (BootInfo FLAG_SAFE: a crash loop, or only BAD slots, #681);
//! - core 0 or core 1 is not on the kernel's PMA table (the ROM's was not there to program, or core 1's read back
//!   differently; review-662a L4): the apps' PSRAM attributes would be unknown;
//! - PSRAM is not up, or smaller than `palloc::PSRAM_BYTES` (MR2 density, #662): the arenas assume the whole chip.
//!
//! Core 1 runs its tick, and with it its heartbeat, only once it has apps (OP_PROCS), so a degraded boot's watch
//! expects core 0's heartbeat only (`beating`).
use crate::palloc::PSRAM_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Degraded {
    Safe,
    /// This core's PMA is not the kernel's table.
    Pma(u8),
    Psram,
}

impl Degraded {
    /// For the log line `apps: none (<reason>)`.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Safe => "SAFE",
            Self::Pma(0) => "PMA core 0 not the kernel's table",
            Self::Pma(_) => "PMA core 1 not the kernel's table",
            Self::Psram => "PSRAM down or short",
        }
    }

    /// For the console's `boot` reply (`degraded=<token>`): no space, no `=`.
    pub const fn token(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Pma(0) => "pma0",
            Self::Pma(_) => "pma1",
            Self::Psram => "psram",
        }
    }
}

/// What the kernel found by the time it would start the apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The stage booted SAFE (BootInfo FLAG_SAFE); false without a BootInfo (load-ram).
    pub safe: bool,
    /// Each core runs on the kernel's PMA table.
    pub pma: [bool; 2],
    /// The PSRAM size init found (MR2 density); None when PSRAM did not come up.
    pub psram_bytes: Option<usize>,
}

/// None: start the apps. Some: start none, for this reason.
pub fn gate(f: &Facts) -> Option<Degraded> {
    if f.safe {
        return Some(Degraded::Safe);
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

    const OK: Facts = Facts { safe: false, pma: [true; 2], psram_bytes: Some(PSRAM_BYTES) };

    #[test]
    fn a_healthy_boot_starts_its_apps() {
        assert_eq!(gate(&OK), None);
        assert_eq!(beating(gate(&OK)), [true, true]);
    }

    #[test]
    fn each_reason_alone_stops_the_apps() {
        assert_eq!(gate(&Facts { safe: true, ..OK }), Some(Degraded::Safe));
        assert_eq!(gate(&Facts { pma: [false, true], ..OK }), Some(Degraded::Pma(0)));
        assert_eq!(gate(&Facts { pma: [true, false], ..OK }), Some(Degraded::Pma(1)));
        assert_eq!(gate(&Facts { psram_bytes: None, ..OK }), Some(Degraded::Psram));
        assert_eq!(gate(&Facts { psram_bytes: Some(PSRAM_BYTES / 2), ..OK }), Some(Degraded::Psram));
        assert_eq!(gate(&Facts { psram_bytes: Some(PSRAM_BYTES * 2), ..OK }), None, "a larger chip is fine");
    }

    #[test]
    fn safe_wins_then_core_0_then_psram() {
        let all = Facts { safe: true, pma: [false; 2], psram_bytes: None };
        assert_eq!(gate(&all), Some(Degraded::Safe));
        assert_eq!(gate(&Facts { safe: false, ..all }), Some(Degraded::Pma(0)));
        assert_eq!(gate(&Facts { psram_bytes: None, ..OK }).map(|d| beating(Some(d))), Some([true, false]));
    }

    #[test]
    fn the_reasons_read_and_tokenise() {
        assert_eq!(Degraded::Safe.reason(), "SAFE");
        for d in [Degraded::Safe, Degraded::Pma(0), Degraded::Pma(1), Degraded::Psram] {
            assert!(d.token().bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()), "{d:?}");
        }
    }
}
