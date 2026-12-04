//! Which kernel slot boots (#615 boot contract, 2026-11-28). Pure: the caller supplies the bootstate record, the
//! SHA-256 each slot's header claims (from a header walk, before any hashing), the LP_STORE backstop and a verify
//! oracle.
//!
//! Effective state: no record, or a slot whose claimed sha256[0..8] differs from its record's binding, is UNKNOWN:
//! bootable, no trial (an esptool dev write needs no bootstate work). A BAD mark for corruption (SHA, HEADER, SEGMENT,
//! ERASED) is UNKNOWN too (#697): it describes bytes that failed verification, and every candidate is verified
//! anyway, so a slot that is still corrupt is skipped again while a rewrite of the same image boots. Its binding
//! cannot tell the two apart: a body flip keeps the claim, and a flip in the appended digest's tail keeps its first 8
//! bytes. Otherwise the recorded state counts; a runtime BAD (ATTEMPTS) stays BAD.
//!
//! Order (p = preferred, o = the other slot; "looping" = jumped to `MAX_ATTEMPTS` times without a confirmed boot, see
//! `Backstop`):
//! 1. p if GOOD or UNKNOWN and not looping, or TRIAL with fewer than `MAX_ATTEMPTS` attempts used;
//! 2. o if GOOD or UNKNOWN and not looping;
//! 3. o if TRIAL;
//! 4. any slot not yet tried, with the SAFE flag (no apps): a recorded GOOD, UNKNOWN or TRIAL slot before a BAD or
//!    EMPTY one, looping or not (#685: a looping GOOD slot whose apps crash it is saved only by a SAFE boot, which
//!    confirms it; a BAD preferred slot that still verifies would otherwise take every SAFE boot).
//!
//! Every candidate is verified (SHA-256) before it can be chosen; a slot that fails is never tried twice, and a slot
//! that verifies always boots (the backstop only reorders). A TRIAL beats a verifying GOOD or UNKNOWN slot only as the
//! preferred slot with attempts left (that is what a trial is); the other slot's TRIAL (rule 3) runs only when nothing
//! GOOD or UNKNOWN verified. A GOOD preferred slot that verifies always wins unless it is looping.
//!
//! What the kernel owns (the stage only reads; #659 implements these, review-615 M4):
//! - It burns one attempt bit (`bootstate::next_attempt`) right after it validates a BootInfo with FLAG_TRIAL, before
//!   PSRAM, the C6 or any app, and writes GOOD once services have been stable for 10 s.
//! - It confirms every boot at that same point (stable for 10 s, also on an UNKNOWN slot or with layout_id 0, where it
//!   writes no bootstate): first the bootstate write, if any, then `BACKSTOP_CONFIRMED` (0) to LP_STORE13
//!   (0x5011_0060). That clears the jump counts; until a kernel does it, every warm reset counts (review-615b C3).
//! - A new record seq also resets the backstop: the LP_STORE value is tagged with the seq's low byte.
//! - Rule 3 has no attempt limit here: the other slot's TRIAL runs on every boot where nothing GOOD or UNKNOWN
//!   verifies. The kernel must resolve it (GOOD or BAD) and not leave it in TRIAL.
//! - A GOOD slot is never rolled back automatically: a looping slot is passed over (UNCONFIRMED) but keeps its record,
//!   and gets its jumps back once any boot is confirmed or the power cycles. Repeated WDT or panic resets (the reset
//!   reasons in BootInfo) may also put the kernel into SAFE mode itself.
//! - It marks `skipped_slot` BAD only when `Reason::marks_bad(skip_reason)` (SHA, HEADER, SEGMENT, ERASED: corrupt;
//!   ATTEMPTS: runtime), never on FLASH or UNCONFIRMED.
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
        // A still corrupt slot fails its verify again and is re-marked; the kernel's write is a no-op then, but for
        // one convergent write when the skip carries a higher attempt count (a rule-3 TRIAL boot, review-697 L2).
        State::Bad if s.bad_reason.corrupt() => Eff::Unknown,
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
    /// The first slot passed over before any verify, and why: ATTEMPTS for an exhausted preferred trial, UNCONFIRMED
    /// for a looping slot that would otherwise have come first.
    pub passed: Option<(u8, Reason)>,
}

impl Order {
    pub fn candidates(&self) -> &[Candidate] {
        &self.cands[..self.n]
    }
    pub(crate) fn empty() -> Order {
        Order { cands: [Candidate { slot: 0, mode: Mode::default() }; 4], n: 0, passed: None }
    }
    fn push(&mut self, slot: u8, eff: Eff, safe: bool) {
        self.push_mode(Candidate {
            slot,
            mode: Mode { trial: !safe && eff == Eff::Trial, safe, unknown: eff == Eff::Unknown },
        });
    }
    /// Append `c` unless its slot is already a candidate.
    pub(crate) fn push_mode(&mut self, c: Candidate) {
        if self.n < 4 && !self.candidates().iter().any(|x| x.slot == c.slot) {
            self.cands[self.n] = c;
            self.n += 1;
        }
    }
    fn pass(&mut self, slot: u8, why: Reason) {
        if self.passed.is_none() && self.n == 0 {
            self.passed = Some((slot, why));
        }
    }
    /// Drop every candidate of `slot` (it has no partition, review-615b L1): it is never verified or reported.
    pub fn without(mut self, slot: u8) -> Order {
        let mut n = 0;
        for i in 0..self.n {
            if self.cands[i].slot != slot {
                self.cands[n] = self.cands[i];
                n += 1;
            }
        }
        self.n = n;
        if self.passed.is_some_and(|(s, _)| s == slot) {
            self.passed = None;
        }
        self
    }
}

/// The candidate list. `attempts` = attempts used by the current trial (bitmap and backstop, whichever is higher);
/// `looping[s]` = slot s has used up its unconfirmed jumps (`Backstop::looping`).
pub fn order(eff: [Eff; 2], preferred: u8, attempts: u32, looping: [bool; 2]) -> Order {
    let p = preferred & 1;
    let o = p ^ 1;
    let (ep, eo) = (eff[p as usize], eff[o as usize]);
    let mut out = Order::empty();
    match ep {
        Eff::Good | Eff::Unknown if looping[p as usize] => out.pass(p, Reason::Unconfirmed),
        Eff::Good | Eff::Unknown => out.push(p, ep, false),
        Eff::Trial if attempts < MAX_ATTEMPTS => out.push(p, ep, false),
        Eff::Trial => out.pass(p, Reason::Attempts),
        _ => {}
    }
    match eo {
        Eff::Good | Eff::Unknown if looping[o as usize] => out.pass(o, Reason::Unconfirmed),
        Eff::Good | Eff::Unknown | Eff::Trial => out.push(o, eo, false),
        _ => {}
    }
    // Rule 4: the preferred slot first, unless it is BAD or EMPTY and the other is not (#685).
    let weak = |e: Eff| matches!(e, Eff::Bad | Eff::Empty);
    let (first, second) = if weak(ep) && !weak(eo) { ((o, eo), (p, ep)) } else { ((p, ep), (o, eo)) };
    out.push(first.0, first.1, true);
    out.push(second.0, second.1, true);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub slot: u8,
    pub mode: Mode,
    /// The first slot passed over and why: `Order::passed`, else the first failed verify. Never the chosen slot.
    pub skipped: Option<(u8, Reason)>,
}

/// Walk the order, verifying each slot at most once. `Err` holds each slot's failure (None = never tried).
pub fn choose(order: &Order, verify: &mut dyn FnMut(u8) -> Result<(), Reason>) -> Result<Choice, [Option<Reason>; 2]> {
    let mut result: [Option<Result<(), Reason>>; 2] = [None, None];
    let mut first_fail = None;
    for c in order.candidates() {
        let r = *result[c.slot as usize].get_or_insert_with(|| verify(c.slot));
        match r {
            Ok(()) => {
                // A passed-over slot that boots after all (in SAFE mode) was not skipped (review-615b M1).
                let skipped = match order.passed {
                    Some((s, _)) if s != c.slot => order.passed,
                    _ => first_fail,
                };
                return Ok(Choice { slot: c.slot, mode: c.mode, skipped });
            }
            Err(e) => {
                if first_fail.is_none() {
                    first_fail = Some((c.slot, e));
                }
            }
        }
    }
    Err([result[0].and_then(|r| r.err()), result[1].and_then(|r| r.err())])
}

/// The LP_STORE13 backstop (survives SW, panic and WDT system resets; a power-on clears it): what the stage jumped to
/// since the last confirmed boot, for one bootstate seq. Bits 31..24 `BACKSTOP_TAG`, 23..16 the seq's low byte, 15..12
/// trial jumps, 11..8 zero, 7..4 slot 1's and 3..0 slot 0's non-trial jumps. Counts saturate at 15; once both slots'
/// are full, a jump to one drops the other to 14 instead, so the crash loop's last row (which boots the slot with fewer
/// jumps) keeps taking turns (review-685 L1).
///
/// The stage only ever adds to it, but for that drop. It reads as all zero after a power-on, for another seq, for a foreign value, and
/// after the kernel writes `BACKSTOP_CONFIRMED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Backstop {
    /// Jumps with FLAG_TRIAL: they count as attempts even when the kernel never burned its bit (review-615 H1).
    pub trial: u32,
    /// Non-trial jumps per slot (GOOD, UNKNOWN, SAFE; review-615b C3).
    pub jumps: [u32; 2],
}

pub const BACKSTOP_TAG: u32 = 0x4C; // 'L'
/// What the kernel writes to LP_STORE13 to confirm a boot (after its bootstate write, if any).
pub const BACKSTOP_CONFIRMED: u32 = 0;
/// The stage's wdttest build writes this before it starves the RWDT; the next boot finds it if LP_STORE13 survived the
/// reset (review-615b B1). A foreign tag, so it decodes as no jumps.
pub const BACKSTOP_WDTTEST_MARKER: u32 = 0x5744_544D; // "WDTM"
const COUNT_MAX: u32 = 0xF;

impl Backstop {
    pub fn decode(store: u32, seq: u32) -> Backstop {
        if store >> 24 != BACKSTOP_TAG || (store >> 16) & 0xFF != seq & 0xFF || (store >> 8) & 0xF != 0 {
            return Backstop::default();
        }
        Backstop { trial: (store >> 12) & 0xF, jumps: [store & 0xF, (store >> 4) & 0xF] }
    }
    pub fn encode(&self, seq: u32) -> u32 {
        let c = |v: u32| v.min(COUNT_MAX);
        BACKSTOP_TAG << 24 | (seq & 0xFF) << 16 | c(self.trial) << 12 | c(self.jumps[1]) << 4 | c(self.jumps[0])
    }
    /// The slots that used up their unconfirmed jumps.
    pub fn looping(&self) -> [bool; 2] {
        [self.jumps[0] >= MAX_ATTEMPTS, self.jumps[1] >= MAX_ATTEMPTS]
    }
}

/// The value to store before a jump to `slot`: one more trial jump, or one more non-trial jump for that slot.
pub fn backstop_next(store: u32, seq: u32, slot: u8, trial: bool) -> u32 {
    let mut b = Backstop::decode(store, seq);
    if trial {
        b.trial += 1;
    } else {
        let s = slot as usize & 1;
        if b.jumps[s] >= COUNT_MAX && b.jumps[s ^ 1] >= COUNT_MAX {
            b.jumps[s ^ 1] = COUNT_MAX - 1;
        } else {
            b.jumps[s] += 1;
        }
    }
    b.encode(seq)
}

/// Attempts used by the current trial: the bitmap or the backstop, whichever counted more.
pub fn attempts_used(rec: &Record, store: u32) -> u32 {
    rec.attempts.max(Backstop::decode(store, rec.seq).trial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::SlotRecord;
    use proptest::prelude::*;
    use std::vec::Vec;

    const EFFS: [Eff; 5] = [Eff::Unknown, Eff::Empty, Eff::Trial, Eff::Good, Eff::Bad];

    /// Reference, written as a tier per slot rather than as a list: the verifying slot with the lowest tier wins.
    fn tier(eff: [Eff; 2], p: u8, attempts: u32, lp: [bool; 2], s: u8) -> u8 {
        let e = eff[s as usize];
        let up = matches!(e, Eff::Good | Eff::Unknown) && !lp[s as usize];
        if s == p {
            match e {
                _ if up => 1,
                Eff::Trial if attempts < 3 => 1,
                _ => 4,
            }
        } else {
            match e {
                _ if up => 2,
                Eff::Trial => 3,
                _ => 4,
            }
        }
    }

    fn reference(eff: [Eff; 2], p: u8, attempts: u32, lp: [bool; 2], ok: [bool; 2]) -> Option<(u8, Mode)> {
        let t = |s| tier(eff, p, attempts, lp, s);
        // among the SAFE (tier 4) slots a BAD or EMPTY one comes last (#685)
        let weak = |s: u8| matches!(eff[s as usize], Eff::Bad | Eff::Empty);
        (0..2u8).filter(|&s| ok[s as usize]).min_by_key(|&s| (t(s), weak(s), s != p)).map(|s| {
            let e = eff[s as usize];
            (s, Mode { trial: t(s) < 4 && e == Eff::Trial, safe: t(s) == 4, unknown: e == Eff::Unknown })
        })
    }

    type Run = (Result<Choice, [Option<Reason>; 2]>, Vec<u8>);

    fn run_l(eff: [Eff; 2], p: u8, attempts: u32, lp: [bool; 2], ok: [bool; 2]) -> Run {
        let mut calls = Vec::new();
        let r = choose(&order(eff, p, attempts, lp), &mut |s| {
            calls.push(s);
            if ok[s as usize] {
                Ok(())
            } else {
                Err(Reason::Sha)
            }
        });
        (r, calls)
    }

    fn run(eff: [Eff; 2], p: u8, attempts: u32, ok: [bool; 2]) -> Run {
        run_l(eff, p, attempts, [false; 2], ok)
    }

    /// The rules the reference does not spell out, for one case.
    fn check_rules(eff: [Eff; 2], p: u8, a: u32, lp: [bool; 2], ok: [bool; 2], c: Choice, ctx: &str) {
        assert!(ok[c.slot as usize], "{ctx}: chose an unverified slot");
        assert_ne!(c.skipped.map(|s| s.0), Some(c.slot), "{ctx}: skipped names the chosen slot (review-615b M1)");
        let x = (c.slot ^ 1) as usize;
        if c.mode.trial && ok[x] && matches!(eff[x], Eff::Good | Eff::Unknown) && !lp[x] {
            assert!(c.slot == p && a < 3, "{ctx}: a TRIAL beat a GOOD slot outside its own trial");
        }
        if c.mode.trial && c.slot == p {
            assert!(a < 3, "{ctx}: an exhausted trial ran again");
        }
        if eff[p as usize] == Eff::Good && ok[p as usize] && !lp[p as usize] {
            assert_eq!((c.slot, c.mode.trial, c.mode.safe), (p, false, false), "{ctx}");
        }
        if c.mode.safe {
            assert!(!(ok[x] && tier(eff, p, a, lp, x as u8) < 4), "{ctx}: SAFE with a normal slot up");
        }
        if c.slot != p {
            if eff[p as usize] == Eff::Trial && a >= 3 {
                assert_eq!(c.skipped, Some((p, Reason::Attempts)), "{ctx}");
            }
            if matches!(eff[p as usize], Eff::Good | Eff::Unknown) && lp[p as usize] {
                assert_eq!(c.skipped, Some((p, Reason::Unconfirmed)), "{ctx}");
            }
        }
    }

    /// Every combination: 5 x 5 effective states, 2 preferred slots, attempts 0..=4, 4 looping masks, 4 verify
    /// outcomes.
    #[test]
    fn exhaustive_against_the_reference_and_the_rules() {
        let mut cases = 0;
        for e0 in EFFS {
            for e1 in EFFS {
                for p in 0..2u8 {
                    for a in 0..=4u32 {
                        for lm in 0..4u8 {
                            for okm in 0..4u8 {
                                let ok = [okm & 1 != 0, okm & 2 != 0];
                                let lp = [lm & 1 != 0, lm & 2 != 0];
                                let eff = [e0, e1];
                                let (r, calls) = run_l(eff, p, a, lp, ok);
                                let ctx = std::format!("{eff:?} p={p} a={a} looping={lp:?} ok={ok:?}");
                                assert_eq!(r.ok().map(|c| (c.slot, c.mode)), reference(eff, p, a, lp, ok), "{ctx}");
                                // each slot verified at most once
                                assert!(
                                    calls.len() <= 2 && (calls.len() < 2 || calls[0] != calls[1]),
                                    "{ctx} {calls:?}"
                                );
                                match r {
                                    Ok(c) => check_rules(eff, p, a, lp, ok, c, &ctx),
                                    Err(_) => assert_eq!(ok, [false, false], "{ctx}: a verifying slot did not boot"),
                                }
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 4000);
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
        // review-615b M1: the exhausted trial boots SAFE (the BAD slot 0 comes after it): it was not skipped, so the
        // kernel must not mark it BAD for ATTEMPTS; nothing else was tried
        let r = run([Eff::Bad, Eff::Trial], 1, 3, [false, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, true, None));
        // the same with a GOOD slot 0 that fails: its SHA failure is what is reported
        let r = run([Eff::Good, Eff::Trial], 1, 3, [false, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, true, Some((0, Reason::Sha))));
        let r = run([Eff::Bad, Eff::Trial], 1, 3, [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, true, None));
    }

    #[test]
    fn a_looping_slot_falls_to_the_other_and_never_to_no_boot() {
        // review-615b C3: GOOD slot 0 jumped 3 times unconfirmed, GOOD slot 1 boots instead
        let r = run_l([Eff::Good, Eff::Good], 0, 0, [true, false], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, false, Some((0, Reason::Unconfirmed))));
        // UNKNOWN (a dev write, no bootstate) the same
        let r = run_l([Eff::Unknown, Eff::Unknown], 0, 0, [true, false], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.unknown), (1, true));
        // both looping: the preferred slot in SAFE mode, nothing reported as skipped
        let r = run_l([Eff::Good, Eff::Good], 0, 0, [true, true], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (0, true, None));
        // the only bootable slot loops (today's v2 table: ota_0 is an IDF image): it still boots, SAFE
        let r = run_l([Eff::Unknown, Eff::Unknown], 0, 0, [false, true], [false, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, true, Some((0, Reason::Sha))));
        // a looping other slot that would not have run first is not reported
        let r = run_l([Eff::Good, Eff::Good], 0, 0, [false, true], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.skipped), (0, None));
        // #685: a BAD preferred slot that verifies does not take the SAFE boot from a looping GOOD one
        let r = run_l([Eff::Bad, Eff::Good], 0, 0, [false, true], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (1, true, None));
        let r = run_l([Eff::Empty, Eff::Unknown], 0, 0, [false, true], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe), (1, true));
        // and when the GOOD one does not verify, the BAD one still boots SAFE
        let r = run_l([Eff::Bad, Eff::Good], 0, 0, [false, true], [true, false]).0.unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (0, true, Some((1, Reason::Unconfirmed))));
        // a preferred trial with attempts left is not held back by its own jump count
        let r = run_l([Eff::Good, Eff::Trial], 1, 1, [false, true], [true, true]).0.unwrap();
        assert_eq!((r.slot, r.mode.trial), (1, true));
    }

    #[test]
    fn a_missing_slot_is_never_a_candidate() {
        // review-615b L1: no partition for slot 1, its recorded trial ran out; nothing about it is reported
        let o = order([Eff::Good, Eff::Trial], 1, 3, [false; 2]).without(1);
        assert!(o.candidates().iter().all(|c| c.slot == 0) && o.passed.is_none());
        let r = choose(&o, &mut |s| if s == 0 { Ok(()) } else { panic!("slot 1 verified") }).unwrap();
        assert_eq!((r.slot, r.skipped), (0, None));
        assert_eq!(choose(&o, &mut |_| Err(Reason::Sha)).err(), Some([Some(Reason::Sha), None]));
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

    /// #697: a corruption mark is UNKNOWN whatever its binding (verification decides); a runtime BAD keeps its state.
    #[test]
    fn a_corruption_mark_is_unknown_and_a_runtime_bad_stays() {
        use Reason::*;
        for (reason, eff) in
            [(Sha, Eff::Unknown), (Header, Eff::Unknown), (Segment, Eff::Unknown), (Erased, Eff::Unknown)]
                .into_iter()
                .chain([(Attempts, Eff::Bad), (None, Eff::Bad)])
        {
            let s = SlotRecord { state: State::Bad, bad_reason: reason, sha8: [1; 8] };
            let rec = Record { seq: 3, preferred: 0, slots: [s; 2], attempts: 0 };
            for claim in [Some([1; 8]), Option::None] {
                assert_eq!(effective(Some(&rec), 0, claim), eff, "{reason:?} claim {claim:?}");
            }
        }
    }

    #[test]
    fn backstop() {
        assert_eq!(Backstop::decode(0, 5), Backstop::default(), "power-on value");
        assert_eq!(Backstop::decode(BACKSTOP_CONFIRMED, 5), Backstop::default(), "the kernel's confirm");
        let a = backstop_next(0, 5, 1, true);
        assert_eq!((a, Backstop::decode(a, 5).trial), (0x4C05_1000, 1));
        let b = backstop_next(a, 5, 1, true);
        assert_eq!(Backstop::decode(b, 5).trial, 2);
        assert_eq!(Backstop::decode(b, 6), Backstop::default(), "a new record seq starts over");
        // a non-trial jump counts for its slot and keeps the trial count (the exhausted trial stays exhausted, M1)
        let c = backstop_next(b, 5, 0, false);
        assert_eq!(Backstop::decode(c, 5), Backstop { trial: 2, jumps: [1, 0] });
        let d = backstop_next(backstop_next(c, 5, 1, false), 5, 0, false);
        assert_eq!(Backstop::decode(d, 5), Backstop { trial: 2, jumps: [2, 1] });
        assert_eq!(Backstop::decode(d, 5).looping(), [false, false]);
        assert_eq!(Backstop::decode(backstop_next(d, 5, 0, false), 5).looping(), [true, false]);
        // review-685 L1: once both slots' counts are full, a jump to one drops the other to 14 (the last row's turn)
        let full = Backstop { trial: 0, jumps: [15, 15] }.encode(5);
        assert_eq!(Backstop::decode(backstop_next(full, 5, 1, false), 5).jumps, [14, 15]);
        assert_eq!(Backstop::decode(backstop_next(full, 5, 0, false), 5).jumps, [15, 14]);
        let one = Backstop { trial: 0, jumps: [15, 3] }.encode(5);
        assert_eq!(Backstop::decode(backstop_next(one, 5, 0, false), 5).jumps, [15, 3], "one full count saturates");
        assert_eq!(Backstop::decode(0x1234_0505, 5), Backstop::default(), "foreign tag");
        assert_eq!(Backstop::decode(0x4C05_0100, 5), Backstop::default(), "reserved bits set");
        for seq in [0, 0x44, 0x4D, 5] {
            assert_eq!(Backstop::decode(BACKSTOP_WDTTEST_MARKER, seq), Backstop::default(), "the wdttest marker");
        }
        let mut v = 0;
        for _ in 0..300 {
            v = backstop_next(backstop_next(v, 5, 1, false), 5, 0, true);
        }
        assert_eq!(Backstop::decode(v, 5), Backstop { trial: 15, jumps: [0, 15] }, "saturates");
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
        /// Through the whole reader: any two sector images, any claims, any looping, any verify outcome. The chosen
        /// slot verified, it is never the skipped one, and a TRIAL only wins over a GOOD slot that is not looping as
        /// the preferred slot with attempts left.
        #[test]
        fn never_unverified_and_good_never_loses_to_a_foreign_trial(
            a in proptest::collection::vec(any::<u8>(), crate::bootstate::RECORD_LEN),
            states in (0u8..4, 0u8..4, 0u8..2, 0u32..6),
            claims in (any::<bool>(), any::<bool>()),
            ok in (any::<bool>(), any::<bool>()),
            lp in (any::<bool>(), any::<bool>()),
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
            let lpv = [lp.0, lp.1];
            let o = order(eff, rec.preferred, att, lpv);
            if let Ok(c) = choose(&o, &mut |s| if okv[s as usize] { Ok(()) } else { Err(Reason::Header) }) {
                prop_assert!(okv[c.slot as usize]);
                let other = (c.slot ^ 1) as usize;
                prop_assert!(c.skipped.map(|s| s.0) != Some(c.slot));
                if c.mode.trial && okv[other] && matches!(eff[other], Eff::Good | Eff::Unknown) && !lpv[other] {
                    prop_assert!(c.slot == rec.preferred && att < 3);
                }
                if c.mode.trial && c.slot == rec.preferred {
                    prop_assert!(att < 3);
                }
            }
        }
    }
}
