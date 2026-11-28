//! Which kernel slot boots (#615 boot contract, 2026-11-28). Pure: the caller supplies the bootstate record, the
//! SHA-256 each slot's header claims (from a header walk, before any hashing) and a verify oracle.
//!
//! Effective state: no record, or a slot whose claimed sha256[0..8] differs from its record's binding, is UNKNOWN:
//! bootable, no trial (an esptool dev write needs no bootstate work). Otherwise the recorded state counts.
//!
//! Order (p = preferred, o = the other slot):
//! 1. p if GOOD or UNKNOWN, or TRIAL with fewer than `MAX_ATTEMPTS` attempts used;
//! 2. o if GOOD or UNKNOWN;
//! 3. o if TRIAL;
//! 4. any slot not yet tried, with the SAFE flag (no apps).
//!
//! Every candidate is verified (SHA-256) before it can be chosen; a slot that fails is never tried twice. A TRIAL beats
//! a verifying GOOD or UNKNOWN slot only as the preferred slot with attempts left (that is what a trial is); the other
//! slot's TRIAL (rule 3) runs only when nothing GOOD or UNKNOWN verified. A GOOD preferred slot that verifies always
//! wins.
//!
//! What the kernel owns (the stage only reads; #659 implements these, review-615 M4):
//! - It burns one attempt bit (`bootstate::next_attempt`) right after it validates a BootInfo with FLAG_TRIAL, before
//!   PSRAM, the C6 or any app, and writes GOOD once services have been stable for 10 s.
//! - A new record seq resets the backstop by itself: the LP_STORE value is tagged with the seq's low byte, so a count
//!   for an older record reads 0 (`backstop_count`).
//! - Rule 3 has no attempt limit here: the other slot's TRIAL runs on every boot where nothing GOOD or UNKNOWN
//!   verifies. The kernel must resolve it (GOOD or BAD) and not leave it in TRIAL.
//! - The stage does not detect reset loops: repeated WDT or panic resets (the reset reasons in BootInfo) put the
//!   kernel into SAFE mode itself. A GOOD slot is never rolled back automatically.
//! - It marks `skipped_slot` BAD with `skip_reason` (SHA, HEADER, SEGMENT, ERASED: corrupt; ATTEMPTS: runtime).
//! - It never writes bootstate when BootInfo's layout_id is 0 (the flash table is not the v3 layout).
use crate::bootstate::{Reason, Record, State, MAX_ATTEMPTS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eff {
    Unknown,
    Empty,
    Trial,
    Good,
    Bad,
}

/// The effective state of `slot` (0 or 1). `claimed` = the header's appended sha256[0..8]; `None` when the header
/// walk failed (the slot then keeps its recorded state and fails verification anyway).
pub fn effective(rec: Option<&Record>, slot: usize, claimed: Option<[u8; 8]>) -> Eff {
    let Some(r) = rec else { return Eff::Unknown };
    let s = &r.slots[slot & 1];
    if claimed.is_some_and(|c| c != s.sha8) {
        return Eff::Unknown;
    }
    match s.state {
        State::Empty => Eff::Empty,
        State::Trial => Eff::Trial,
        State::Good => Eff::Good,
        State::Bad => Eff::Bad,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mode {
    pub trial: bool,
    pub safe: bool,
    pub unknown: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub slot: u8,
    pub mode: Mode,
}

#[derive(Debug, Clone, Copy)]
pub struct Order {
    cands: [Candidate; 4],
    n: usize,
    /// The preferred slot was a TRIAL with its attempts used up (skip reason ATTEMPTS).
    pub exhausted: Option<u8>,
}

impl Order {
    pub fn candidates(&self) -> &[Candidate] {
        &self.cands[..self.n]
    }
    fn push(&mut self, slot: u8, eff: Eff, safe: bool) {
        if self.n < 4 && !self.candidates().iter().any(|c| c.slot == slot) {
            let mode = Mode { trial: !safe && eff == Eff::Trial, safe, unknown: eff == Eff::Unknown };
            self.cands[self.n] = Candidate { slot, mode };
            self.n += 1;
        }
    }
}

/// The candidate list. `attempts` = attempts used by the current trial (bitmap and backstop, whichever is higher).
pub fn order(eff: [Eff; 2], preferred: u8, attempts: u32) -> Order {
    let p = preferred & 1;
    let o = p ^ 1;
    let (ep, eo) = (eff[p as usize], eff[o as usize]);
    let mut out = Order { cands: [Candidate { slot: 0, mode: Mode::default() }; 4], n: 0, exhausted: None };
    match ep {
        Eff::Good | Eff::Unknown => out.push(p, ep, false),
        Eff::Trial if attempts < MAX_ATTEMPTS => out.push(p, ep, false),
        Eff::Trial => out.exhausted = Some(p),
        _ => {}
    }
    if matches!(eo, Eff::Good | Eff::Unknown) {
        out.push(o, eo, false);
    }
    if eo == Eff::Trial {
        out.push(o, eo, false);
    }
    out.push(p, ep, true);
    out.push(o, eo, true);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub slot: u8,
    pub mode: Mode,
    /// The first slot passed over and why: ATTEMPTS for an exhausted preferred trial, else the first failed verify.
    pub skipped: Option<(u8, Reason)>,
}

/// Walk the order, verifying each slot at most once. `Err` holds each slot's failure (None = never tried).
pub fn choose(order: &Order, verify: &mut dyn FnMut(u8) -> Result<(), Reason>) -> Result<Choice, [Option<Reason>; 2]> {
    let mut result: [Option<Result<(), Reason>>; 2] = [None, None];
    let mut skipped = order.exhausted.map(|s| (s, Reason::Attempts));
    for c in order.candidates() {
        let r = *result[c.slot as usize].get_or_insert_with(|| verify(c.slot));
        match r {
            Ok(()) => return Ok(Choice { slot: c.slot, mode: c.mode, skipped }),
            Err(e) => {
                if skipped.is_none() {
                    skipped = Some((c.slot, e));
                }
            }
        }
    }
    Err([result[0].and_then(|r| r.err()), result[1].and_then(|r| r.err())])
}

/// Backstop trial counter in an LP_STORE register (survives SW, panic and WDT resets; cleared by power-on): `LB` in
/// bits 31..16, the bootstate seq's low byte in 15..8, the trial jumps so far in 7..0.
pub const BACKSTOP_TAG: u32 = 0x4C42;

/// Trial jumps the backstop counted for record `seq` (0 for a foreign or stale value).
pub fn backstop_count(store: u32, seq: u32) -> u32 {
    if store >> 16 == BACKSTOP_TAG && (store >> 8) & 0xFF == seq & 0xFF {
        store & 0xFF
    } else {
        0
    }
}

/// The value to store before a jump: one more trial jump for `seq`; unchanged when the preferred trial was skipped as
/// exhausted (`exhausted`: clearing it would hand the trial new attempts when its bits never burned, review-615 M1);
/// else 0.
pub fn backstop_next(store: u32, seq: u32, trial: bool, exhausted: bool) -> u32 {
    if !trial {
        return if exhausted { store } else { 0 };
    }
    let n = (backstop_count(store, seq) + 1).min(0xFF);
    BACKSTOP_TAG << 16 | (seq & 0xFF) << 8 | n
}

/// Attempts used by the current trial: the bitmap or the backstop, whichever counted more.
pub fn attempts_used(rec: &Record, store: u32) -> u32 {
    rec.attempts.max(backstop_count(store, rec.seq))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::SlotRecord;
    use proptest::prelude::*;
    use std::vec::Vec;

    const EFFS: [Eff; 5] = [Eff::Unknown, Eff::Empty, Eff::Trial, Eff::Good, Eff::Bad];

    /// Reference, written as a tier per slot rather than as a list: the verifying slot with the lowest tier wins.
    fn tier(eff: [Eff; 2], p: u8, attempts: u32, s: u8) -> u8 {
        let e = eff[s as usize];
        if s == p {
            match e {
                Eff::Good | Eff::Unknown => 1,
                Eff::Trial if attempts < 3 => 1,
                _ => 4,
            }
        } else {
            match e {
                Eff::Good | Eff::Unknown => 2,
                Eff::Trial => 3,
                _ => 4,
            }
        }
    }

    fn reference(eff: [Eff; 2], p: u8, attempts: u32, ok: [bool; 2]) -> Option<(u8, Mode)> {
        (0..2u8).filter(|&s| ok[s as usize]).min_by_key(|&s| (tier(eff, p, attempts, s), s != p)).map(|s| {
            let t = tier(eff, p, attempts, s);
            let e = eff[s as usize];
            (s, Mode { trial: t < 4 && e == Eff::Trial, safe: t == 4, unknown: e == Eff::Unknown })
        })
    }

    fn run(eff: [Eff; 2], p: u8, attempts: u32, ok: [bool; 2]) -> (Result<Choice, [Option<Reason>; 2]>, Vec<u8>) {
        let mut calls = Vec::new();
        let r = choose(&order(eff, p, attempts), &mut |s| {
            calls.push(s);
            if ok[s as usize] {
                Ok(())
            } else {
                Err(Reason::Sha)
            }
        });
        (r, calls)
    }

    /// Every combination: 5 x 5 effective states, 2 preferred slots, attempts 0..=4, 4 verify outcomes.
    #[test]
    fn exhaustive_against_the_reference_and_the_rules() {
        let mut cases = 0;
        for e0 in EFFS {
            for e1 in EFFS {
                for p in 0..2u8 {
                    for a in 0..=4u32 {
                        for okm in 0..4u8 {
                            let ok = [okm & 1 != 0, okm & 2 != 0];
                            let eff = [e0, e1];
                            let (r, calls) = run(eff, p, a, ok);
                            let ctx = std::format!("{eff:?} p={p} a={a} ok={ok:?}");
                            assert_eq!(r.ok().map(|c| (c.slot, c.mode)), reference(eff, p, a, ok), "{ctx}");
                            // each slot verified at most once
                            assert!(calls.len() <= 2 && (calls.len() < 2 || calls[0] != calls[1]), "{ctx} {calls:?}");
                            match r {
                                Ok(c) => {
                                    assert!(ok[c.slot as usize], "{ctx}: chose an unverified slot");
                                    let x = (c.slot ^ 1) as usize;
                                    if c.mode.trial && ok[x] && matches!(eff[x], Eff::Good | Eff::Unknown) {
                                        assert!(
                                            c.slot == p && a < 3,
                                            "{ctx}: a TRIAL beat a GOOD slot outside its own trial"
                                        );
                                    }
                                    if c.mode.trial && c.slot == p {
                                        assert!(a < 3, "{ctx}: an exhausted trial ran again");
                                    }
                                    if eff[p as usize] == Eff::Good && ok[p as usize] {
                                        assert_eq!((c.slot, c.mode.trial, c.mode.safe), (p, false, false), "{ctx}");
                                    }
                                    if c.mode.safe {
                                        let o = (c.slot ^ 1) as usize;
                                        assert!(
                                            !(ok[o] && tier(eff, p, a, o as u8) < 4),
                                            "{ctx}: SAFE with a normal slot up"
                                        );
                                    }
                                    if eff[p as usize] == Eff::Trial && a >= 3 && c.slot != p {
                                        assert_eq!(c.skipped, Some((p, Reason::Attempts)), "{ctx}");
                                    }
                                }
                                Err(_) => assert_eq!(ok, [false, false], "{ctx}"),
                            }
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 1000);
    }

    #[test]
    fn named_cases() {
        // a dev write with esptool (no record): preferred slot 0 first, UNKNOWN, no trial
        let r = run([Eff::Unknown, Eff::Unknown], 0, 0, [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode), (0, Mode { trial: false, safe: false, unknown: true }));
        // a trial of slot 1 with the GOOD slot 0 behind it
        let r = run([Eff::Good, Eff::Trial], 1, 2, [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.trial), (1, true));
        // the trial ran out: back to GOOD, reported as ATTEMPTS
        let r = run([Eff::Good, Eff::Trial], 1, 3, [true, true]).0.unwrap();
        assert_eq!((r.slot, r.skipped), (0, Some((1, Reason::Attempts))));
        // corrupt preferred GOOD: the other GOOD boots and the skip says why
        let r = run([Eff::Good, Eff::Good], 0, 0, [false, true]).0.unwrap();
        assert_eq!((r.slot, r.skipped, r.mode.safe), (1, Some((0, Reason::Sha)), false));
        // only BAD slots left: SAFE
        let r = run([Eff::Bad, Eff::Bad], 0, 0, [false, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe), (1, true));
        assert_eq!(run([Eff::Bad, Eff::Good], 0, 0, [false, false]).0.err(), Some([Some(Reason::Sha); 2]));
    }

    #[test]
    fn unknown_follows_the_sha_binding() {
        let rec = Record {
            seq: 3,
            preferred: 0,
            slots: [
                SlotRecord { state: State::Bad, bad_reason: Reason::Attempts, sha8: [1; 8] },
                SlotRecord { state: State::Good, bad_reason: Reason::None, sha8: [2; 8] },
            ],
            attempts: 0,
        };
        assert_eq!(effective(Some(&rec), 0, Some([1; 8])), Eff::Bad);
        assert_eq!(effective(Some(&rec), 0, Some([9; 8])), Eff::Unknown, "a rewritten slot is UNKNOWN");
        assert_eq!(effective(Some(&rec), 0, None), Eff::Bad, "an unreadable header keeps the record");
        assert_eq!(effective(Some(&rec), 1, Some([2; 8])), Eff::Good);
        assert_eq!(effective(None, 1, Some([2; 8])), Eff::Unknown);
    }

    #[test]
    fn backstop() {
        assert_eq!(backstop_count(0, 5), 0, "power-on value");
        let a = backstop_next(0, 5, true, false);
        assert_eq!((a, backstop_count(a, 5)), (0x4C42_0501, 1));
        let b = backstop_next(a, 5, true, false);
        assert_eq!(backstop_count(b, 5), 2);
        assert_eq!(backstop_count(b, 6), 0, "a new record seq starts over");
        assert_eq!(backstop_next(b, 5, false, false), 0, "a non-trial boot clears it");
        assert_eq!(backstop_next(b, 5, false, true), b, "a fallback past an exhausted trial keeps the count");
        assert_eq!(backstop_count(0x1234_0505, 5), 0, "foreign tag");
        let mut v = 0;
        for _ in 0..300 {
            v = backstop_next(v, 5, true, false);
        }
        assert_eq!(backstop_count(v, 5), 255, "saturates");
        let rec = Record {
            seq: 5,
            preferred: 0,
            slots: [SlotRecord { state: State::Trial, bad_reason: Reason::None, sha8: [0; 8] }; 2],
            attempts: 1,
        };
        assert_eq!(attempts_used(&rec, b), 2, "the backstop counted a jump whose bit never burned");
        assert_eq!(attempts_used(&Record { attempts: 4, ..rec }, b), 4);
    }

    proptest! {
        /// Through the whole reader: any two sector images, any claims, any verify outcome. The chosen slot verified,
        /// and a TRIAL only wins as the preferred slot with attempts left.
        #[test]
        fn never_unverified_and_good_never_loses_to_a_foreign_trial(
            a in proptest::collection::vec(any::<u8>(), crate::bootstate::RECORD_LEN),
            states in (0u8..4, 0u8..4, 0u8..2, 0u32..6),
            claims in (any::<bool>(), any::<bool>()),
            ok in (any::<bool>(), any::<bool>()),
        ) {
            let mut r = crate::bootstate::tests::rec(1, states.2, State::Empty, State::Empty);
            let st = |v| [State::Empty, State::Trial, State::Good, State::Bad][v as usize];
            r.slots[0].state = st(states.0);
            r.slots[1].state = st(states.1);
            let mut bytes = r.to_bytes();
            for (i, b) in bytes.iter_mut().enumerate().skip(crate::bootstate::BITMAP_OFF) {
                *b = if (i - crate::bootstate::BITMAP_OFF) < states.3 as usize { 0xFE } else { 0xFF };
            }
            let junk: [u8; crate::bootstate::RECORD_LEN] = a.try_into().unwrap();
            let (rec, _) = crate::bootstate::pick(&bytes, &junk).unwrap();
            let claim = |s: usize, m: bool| if m { Some(rec.slots[s].sha8) } else { Some([0x77; 8]) };
            let eff = [effective(Some(&rec), 0, claim(0, claims.0)), effective(Some(&rec), 1, claim(1, claims.1))];
            let att = attempts_used(&rec, 0);
            let okv = [ok.0, ok.1];
            let o = order(eff, rec.preferred, att);
            if let Ok(c) = choose(&o, &mut |s| if okv[s as usize] { Ok(()) } else { Err(Reason::Header) }) {
                prop_assert!(okv[c.slot as usize]);
                let other = (c.slot ^ 1) as usize;
                if c.mode.trial && okv[other] && matches!(eff[other], Eff::Good | Eff::Unknown) {
                    prop_assert!(c.slot == rec.preferred && att < 3);
                }
                if c.mode.trial && c.slot == rec.preferred {
                    prop_assert!(att < 3);
                }
            }
        }
    }
}
