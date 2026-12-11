//! The P4's GOOD and the C6 (#734, decision (A) of 2026-12-11). A NEW pair (the P4 boots its slot on trial, and the
//! slot carries a C6 manifest) becomes GOOD only once the C6 manager has shown the paired C6 image running: its
//! identity (the manifest's fw_id), its protocol (the link major) and its health (an answering image, not up from a
//! watchdog reset). A boot that is not a trial, or a slot without a C6 manifest, never waits for the C6. A trial whose
//! check fails, or does not come to rest within `GATE_MS`, writes no GOOD: the stage's attempts then roll the pair back.
//!
//! The manager publishes its verdict as a byte (`Gate::code`, cold code writes it); the resident health path reads it
//! through `decide`. Resident: no `c6mgr` path (the link script sends that to KCOLD).

/// How long after boot a trial waits for the manager's verdict before it counts as failed: the manager's longest boot
/// path (a HELLO wait, the ID line, a ROM check, the recovery image written, a second HELLO and ID wait) is well
/// under a minute.
pub const GATE_MS: u64 = 90_000;

/// Why a trial pair gets no GOOD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// The manager holds the C6 in its ROM loader.
    Held,
    /// The C6 runs the recovery image (c6rec), not the pair's.
    Rescue,
    /// The right image is on the C6 but does not answer, or came up from a watchdog reset.
    Hung,
    /// The C6 was released without a check (a secured or silent ROM, or a failed check).
    Unchecked,
    /// The C6 runs and answers, but not as the paired image (fw_id or link major).
    Identity,
    /// No verdict within `GATE_MS`.
    Timeout,
    /// The manager could not start (no PSRAM block).
    NoManager,
}

impl Closed {
    const ALL: [Closed; 7] = [
        Closed::Held,
        Closed::Rescue,
        Closed::Hung,
        Closed::Unchecked,
        Closed::Identity,
        Closed::Timeout,
        Closed::NoManager,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Closed::Held => "c6 held",
            Closed::Rescue => "c6 on c6rec",
            Closed::Hung => "c6 hung",
            Closed::Unchecked => "c6 unchecked",
            Closed::Identity => "c6 not the paired image",
            Closed::Timeout => "c6 check did not finish",
            Closed::NoManager => "no c6 manager",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// GOOD may be written (as far as the C6 goes).
    Open,
    /// The manager has not come to rest yet.
    Wait,
    Closed(Closed),
}

impl Gate {
    /// The published byte: 0 Wait (the power-on value), 1 Open, 2.. Closed.
    pub const fn code(self) -> u8 {
        match self {
            Gate::Wait => 0,
            Gate::Open => 1,
            Gate::Closed(c) => 2 + c as u8,
        }
    }

    /// An unknown byte reads as Wait: it can never open the gate.
    pub fn from_code(b: u8) -> Gate {
        match b {
            1 => Gate::Open,
            n if n >= 2 => Closed::ALL.get(usize::from(n - 2)).map_or(Gate::Wait, |&c| Gate::Closed(c)),
            _ => Gate::Wait,
        }
    }
}

/// What the P4's GOOD may do now: `trial` and `manifest` are this boot's (BootInfo's trial flag, the slot's C6
/// manifest present), `mgr` the manager's published verdict, `now_ms` the time since boot.
pub fn decide(trial: bool, manifest: bool, mgr: Gate, now_ms: u64) -> Gate {
    if !trial || !manifest {
        return Gate::Open;
    }
    match mgr {
        Gate::Wait if now_ms >= GATE_MS => Gate::Closed(Closed::Timeout),
        g => g,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_trial_with_a_manifest_waits_for_the_c6() {
        for mgr in [Gate::Wait, Gate::Closed(Closed::Identity), Gate::Open] {
            assert_eq!(decide(false, true, mgr, 0), Gate::Open, "not a trial: {mgr:?}");
            assert_eq!(decide(true, false, mgr, 0), Gate::Open, "no manifest: {mgr:?}");
        }
        assert_eq!(decide(true, true, Gate::Wait, 1_000), Gate::Wait);
        assert_eq!(decide(true, true, Gate::Open, 1_000), Gate::Open, "the pass path");
        let held = Gate::Closed(Closed::Held);
        assert_eq!(decide(true, true, held, 1_000), held, "the roll-back path: no GOOD");
    }

    /// A manager that never comes to rest (or never runs: cold code not installed) is bounded: no GOOD after GATE_MS.
    #[test]
    fn a_verdict_that_never_comes_closes_the_gate_at_the_bound() {
        assert_eq!(decide(true, true, Gate::Wait, GATE_MS - 1), Gate::Wait);
        assert_eq!(decide(true, true, Gate::Wait, GATE_MS), Gate::Closed(Closed::Timeout));
        assert_eq!(decide(true, true, Gate::Open, GATE_MS * 10), Gate::Open, "a verdict given stands");
    }

    #[test]
    fn the_published_byte_round_trips_and_junk_never_opens() {
        let all = [Gate::Wait, Gate::Open].into_iter().chain(Closed::ALL.map(Gate::Closed));
        for g in all {
            assert_eq!(Gate::from_code(g.code()), g);
        }
        for b in [9u8, 200, 255] {
            assert_eq!(Gate::from_code(b), Gate::Wait);
        }
    }
}
