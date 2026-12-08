//! The stage's crash-loop policy (#681, owner decision 2026-11-28): the badge recovers from a crash loop without USB.
//!
//! The count is the kernel's: its crash record in LP_STORE12/14 (kcore `crash`, the format mirrored by `stored_count`
//! and cross-checked against kcore in `tests/crash_loop.rs`) holds the crash resets in a row, and only `STABLE_MS` of
//! healthy uptime (or a power-on) clears it. The stage reads it before it chooses:
//!
//! | crashes in a row | boot |
//! |---|---|
//! | 0..=2 | the normal choice (`select::order`) |
//! | 3..=5 | the normal choice, SAFE (no apps) |
//! | 6..=8 | the other slot if it is GOOD or UNKNOWN and verifies (not SAFE); else the normal choice SAFE |
//! | 9.. | the two slots take turns SAFE: fewer LP_STORE13 jumps first; a tie: odd count the other, even the normal |
//!
//! "The other slot" is the other one of the normal choice: the slot `select` would boot (verified), not merely its
//! first candidate, so a preferred slot that never verifies (today's table: ota_0 is an IDF image) is no reference.
//! A boot with FLAG_CRASH never changes bootstate (its
//! confirm only clears the backstop, `bootstate_write::confirm`), so the preferred slot and with it the normal choice
//! stay put for the whole run; a slot that keeps dying before its confirm (`Backstop::looping`) is not the other slot,
//! except in the last row once the normal choice loops too (#685).
//! From 3 on BootInfo carries FLAG_CRASH, and from 6 on, when the policy has nowhere better to go, the stage prints the
//! download-mode hint. Nothing halts: the kernel resets after every crash on a stage boot. The last row takes turns by
//! the jumps the stage itself counts in LP_STORE13 (`select::backstop_next` keeps two saturated counts apart), and by
//! the count only on a tie: a count alone could pin one slot (review-685 L1: before #696 an image that hung before
//! `ready` never moved it; now the stage counts that RWDT reset, but a full count only steps between 14 and 15).
//!
//! The preferred slot's TRIAL is bounded by its attempts, not by this count, and is never overridden (the other slot's
//! TRIAL, select rule 3, has no attempt limit, so the count governs it). Its
//! crashes would land on the slot after it, so two boots start a new run (`Crashes::fresh`, the stage clears
//! LP_STORE12/14 before the jump): a trial's first jump, and the first jump to the fallback after a trial ran out of
//! attempts. The count this boot sees is the stored one plus one when this boot follows an RWDT reset the store has
//! not counted (the stage writes that one before the jump), or the normal choice's unconfirmed jumps in LP_STORE13 if
//! that is more: a kernel that dies before `ready` records nothing itself, and its jumps move as the stage's count.
//!
//! One crash, one count (#696): the stage owns the record's this-boot mark (bit 0 of LP_STORE14, kcore `crash`), the
//! only code that runs on every boot. A mark it finds was set by the boot just before (the stage clears it before
//! every jump, `store_next`), so an RWDT reset with the mark set is the tail of a crash that boot recorded and adds
//! nothing; without the mark (no record, a wedge, a hang before the kernel's `arm`) the stage counts the RWDT reset in
//! the store itself, as a hang record. The mark is outside the record's check and each write changes one word, so a
//! reset in between leaves the old record or the new one, never a torn one (#676 review-L1).
use crate::bootinfo;
use crate::bootstate::{Reason, Record};
use crate::select::{self, Backstop, Candidate, Choice, Eff, Mode, Order};

pub const SAFE_AT: u32 = 3;
pub const OTHER_AT: u32 = 6;
pub const OTHER_SAFE_AT: u32 = 9;

/// kcore crash.rs `TAG`, in bits 31..24 of LP_STORE12.
pub const CRASH_TAG: u32 = 0xC7;
/// kcore crash.rs: `Kind::Hang`'s bits, `CODE_RWDT`, `COUNT_MAX`.
const KIND_HANG: u32 = 2;
const CODE_RWDT: u32 = 7;
const COUNT_MAX: u32 = 15;
/// ROM reset reasons that are the RWDT's (kcore crash.rs `RWDT_RESETS`): HP_SYS_LP_WDT_RESET, HP_CORE_LP_WDT_RESET,
/// CHIP_LP_WDT_RESET.
pub const RWDT_RESETS: [u32; 3] = [9, 13, 16];

/// The crash count in the kernel's record words [LP_STORE12, LP_STORE14]; 0 for no record (power-on, foreign, bad
/// check). Word 0: tag 31..24, count 23..20, kind 19..18, ..., check 3..0 (kcore `Record::encode`).
pub fn stored_count(w: [u32; 2]) -> u32 {
    if w[0] >> 24 != CRASH_TAG || w[0] & 0xF != check(w[0], w[1]) || (w[0] >> 18) & 3 == 3 {
        return 0;
    }
    (w[0] >> 20) & 0xF
}

/// kcore crash.rs `check`: over word 0's high bits and word 1 without its this-boot mark. No code reads the format
/// before #696 (one dev badge, no migrations): the #695/#696 deploy writes the stage and both kernel slots (kernel_a
/// and kernel_b) with the new kernel.
fn check(w0: u32, w1: u32) -> u32 {
    let w1 = w1 & !1;
    let x = w0 & !0xF ^ w1 ^ (w1 >> 16) ^ 0x5A5A;
    (x ^ (x >> 4) ^ (x >> 8) ^ (x >> 12)) & 0xF
}

/// The record's this-boot mark: set by the crash the boot before recorded (kcore `on_crash`).
pub fn marked(w: [u32; 2]) -> bool {
    stored_count(w) != 0 && w[1] & 1 != 0
}

/// The words to write before the jump (#696), None to keep the store: for an RWDT reset the store has not counted
/// (`counted`), a hang record one up (kcore `next_count`; core 0, code `CODE_RWDT`, the epc word kept so only LP_STORE12
/// changes); else the boot before's this-boot mark cleared (only LP_STORE14 changes).
pub fn store_next(w: [u32; 2], counted: bool) -> Option<[u32; 2]> {
    if counted {
        let n = stored_count(w);
        let w1 = if n == 0 { 0 } else { w[1] };
        let n = if n >= COUNT_MAX { COUNT_MAX - 1 } else { n + 1 };
        let high = CRASH_TAG << 24 | n << 20 | KIND_HANG << 18 | CODE_RWDT << 4;
        Some([high | check(high, w1), w1])
    } else {
        marked(w).then_some([w[0], w[1] & !1])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Normal,
    Safe,
    Other,
    OtherSafe,
}

pub fn level(count: u32) -> Level {
    match count {
        c if c >= OTHER_SAFE_AT => Level::OtherSafe,
        c if c >= OTHER_AT => Level::Other,
        c if c >= SAFE_AT => Level::Safe,
        _ => Level::Normal,
    }
}

/// What the stage knows about the run of crashes at this boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crashes {
    /// The kernel's stored count (`stored_count`).
    pub stored: u32,
    /// This boot follows an RWDT reset that the store has not counted (#696: the boot before recorded no crash).
    pub rwdt: bool,
    /// The normal first choice's unconfirmed jumps (LP_STORE13): a kernel that dies before it can record anything
    /// (before its `ready`) still adds one per boot here.
    pub jumps: u32,
    /// This boot starts a new run: the stage clears the record before the jump, and the count is 0.
    pub fresh: bool,
}

impl Crashes {
    pub fn count(&self) -> u32 {
        if self.fresh {
            0
        } else {
            (self.stored + self.rwdt as u32).max(self.jumps)
        }
    }
}

/// What the crash policy does with the normal choice: keep it (maybe SAFE), or try the other slot first and fall back
/// to the normal choice SAFE when that one does not verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    Keep(Choice),
    Try { other: Candidate, fallback: Choice },
}

/// The policy for one boot: what to do, what it saw, and the BootInfo flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub after: After,
    pub crashes: Crashes,
    pub count: u32,
    pub flag: u8,
}

/// What the stage read before it chose: the inputs `select` and the host model (tests/crash_loop.rs) both hand to
/// `normal` and `finish`, so the two compose the same way (review-681 L3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub eff: [Eff; 2],
    /// Which slots have a partition: a missing one is never a candidate, not even "the other slot" (review-681 L2).
    pub present: [bool; 2],
    pub preferred: u8,
    /// The current trial's attempts (`select::attempts_used`).
    pub attempts: u32,
    /// LP_STORE13 as read, and the record seq it is bound to (the next value comes from `select::backstop_next`).
    pub store: u32,
    pub seq: u32,
    pub back: Backstop,
    /// LP_STORE12/14 as read, and their `stored_count`.
    pub crash: [u32; 2],
    pub stored: u32,
    /// This boot follows an RWDT reset (core 0's reset reason is in `RWDT_RESETS`) and the boot before recorded no
    /// crash (no this-boot mark, #696): the stage counts it.
    pub rwdt: bool,
}

impl Seen {
    /// `rec` = the bootstate record, `store` = LP_STORE13, `crash` = [LP_STORE12, LP_STORE14], `reset_reason` = core
    /// 0's raw ROM reset reason.
    pub fn read(
        eff: [Eff; 2],
        present: [bool; 2],
        rec: Option<&Record>,
        store: u32,
        crash: [u32; 2],
        reset_reason: u32,
    ) -> Seen {
        let seq = rec.map_or(0, |r| r.seq);
        let (preferred, attempts) = rec.map_or((0, 0), |r| (r.preferred, select::attempts_used(r, store)));
        Seen {
            eff,
            present,
            preferred,
            attempts,
            store,
            seq,
            back: Backstop::decode(store, seq),
            crash,
            stored: stored_count(crash),
            rwdt: RWDT_RESETS.contains(&reset_reason) && !marked(crash),
        }
    }

    /// The normal order (`select::order`) without the slots that have no partition (review-615b L1: no candidate, no
    /// skip report).
    pub fn normal(&self) -> Order {
        let mut o = select::order(self.eff, self.preferred, self.attempts, self.back.looping());
        for s in 0..2u8 {
            if !self.present[s as usize] {
                o = o.without(s);
            }
        }
        o
    }
}

/// The policy for the normal choice `n` (`select::choose` over `Seen::normal`: verified, so it is the slot that
/// really boots and the reference for "the other slot").
pub fn plan(n: Choice, s: &Seen) -> Plan {
    let slot = n.slot as usize & 1;
    let back = s.back;
    let bounded = n.mode.trial && n.slot == s.preferred & 1;
    // all unconfirmed jumps to that slot: a trial's are counted apart (Backstop::trial)
    let jumps = back.jumps[slot] + if n.mode.trial { back.trial } else { 0 };
    // A new run: a bounded trial's first jump, or the first fallback jump after a trial ran out of attempts. That
    // trial never confirmed, so LP_STORE13 still holds its jumps then (back.trial > 0); after any confirm or a
    // power-on it does not, so a stale Attempts skip (its BAD write failed) cannot clear the count every boot
    // (review-681 L1).
    let fresh = (bounded && s.attempts == 0 && back.trial == 0)
        || (!n.mode.trial
            && matches!(n.skipped, Some((_, Reason::Attempts)))
            && back.jumps[slot] == 0
            && back.trial > 0);
    let crashes = Crashes { stored: s.stored, rwdt: s.rwdt, jumps, fresh };
    let count = crashes.count();
    let lv = level(count);
    let flag = if lv != Level::Normal && !bounded { bootinfo::FLAG_CRASH } else { 0 };
    let after = if lv == Level::Normal || bounded { After::Keep(n) } else { crash(n, s, count) };
    Plan { after, crashes, count, flag }
}

/// Past `SAFE_AT`: the normal choice SAFE, or the other slot first. Never a slot without a partition, and never one
/// that keeps dying before its confirm (`Backstop::looping`) unless the normal choice loops too: then the last row
/// alternates them SAFE (#685).
fn crash(n: Choice, s: &Seen, count: u32) -> After {
    let fallback = Choice { mode: Mode { trial: false, safe: true, ..n.mode }, ..n };
    let other = n.slot ^ 1;
    let o = s.eff[other as usize];
    let mode = |safe| Mode { trial: false, safe, unknown: o == Eff::Unknown };
    let lv = level(count);
    match lv {
        _ if !s.present[other as usize] => After::Keep(fallback),
        // a looping other slot only once the normal choice loops too (#685): both then take turns SAFE
        _ if s.back.looping()[other as usize] && (lv == Level::Other || !s.back.looping()[n.slot as usize & 1]) => {
            After::Keep(fallback)
        }
        Level::Other if matches!(o, Eff::Good | Eff::Unknown) => {
            After::Try { other: Candidate { slot: other, mode: mode(false) }, fallback }
        }
        // the last row: both take turns SAFE, the one the stage jumped to less often first, on a tie by the count's
        // parity. A boot that hangs before `ready` moves the jumps (and the count only by the stage's RWDT count,
        // which steps 14/15 once full), one that confirms clears the jumps but its crash moves the count, so neither
        // can pin one slot (review-685 L1).
        Level::OtherSafe if last_row_other(s.back.jumps[other as usize], s.back.jumps[n.slot as usize & 1], count) => {
            After::Try { other: Candidate { slot: other, mode: mode(true) }, fallback }
        }
        _ => After::Keep(fallback),
    }
}

/// The last row's turn: the other slot when it has fewer unconfirmed jumps, or as many and the count is odd.
fn last_row_other(other_jumps: u32, normal_jumps: u32, count: u32) -> bool {
    other_jumps < normal_jumps || (other_jumps == normal_jumps && count % 2 == 1)
}

/// The boot `after` ends in. `verify` stages a slot (the staging buffer holds only the last one, so the fallback is
/// verified again when the other slot fails). Err only when the fallback, verified moments before, fails now.
pub fn resolve(after: After, verify: &mut dyn FnMut(u8) -> Result<(), Reason>) -> Result<Choice, Reason> {
    match after {
        After::Keep(c) => Ok(c),
        After::Try { other, fallback } => match verify(other.slot) {
            Ok(()) => {
                Ok(Choice { slot: other.slot, mode: other.mode, skipped: Some((fallback.slot, Reason::CrashLoop)) })
            }
            Err(e) => verify(fallback.slot).map(|_| Choice { skipped: Some((other.slot, e)), ..fallback }),
        },
    }
}

/// Everything the stage decides after the normal choice: the boot, its BootInfo flags, the LP_STORE13 value to write
/// before the jump, and whether to clear LP_STORE12/14 first or what to write there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    pub choice: Choice,
    pub plan: Plan,
    pub flags: u8,
    pub backstop: u32,
    pub clear_crash: bool,
    /// Without a clear: `store_next`, the words to write to LP_STORE12/14 (#696).
    pub crash_write: Option<[u32; 2]>,
}

/// The composition after `select::choose` (review-681 L3: `boot::select` and the host model both call this): the
/// crash policy, its resolution, the flags and the backstop.
pub fn finish(n: Choice, s: &Seen, verify: &mut dyn FnMut(u8) -> Result<(), Reason>) -> Result<Finished, Reason> {
    let plan = plan(n, s);
    let choice = resolve(plan.after, verify)?;
    let m = choice.mode;
    let flags = (m.trial as u8 * bootinfo::FLAG_TRIAL)
        | ((choice.slot != s.preferred) as u8 * bootinfo::FLAG_FALLBACK)
        | (m.safe as u8 * bootinfo::FLAG_SAFE)
        | (m.unknown as u8 * bootinfo::FLAG_UNKNOWN)
        | plan.flag;
    let backstop = select::backstop_next(s.store, s.seq, choice.slot, m.trial);
    let fresh = plan.crashes.fresh;
    let crash_write = if fresh { None } else { store_next(s.crash, s.rwdt) };
    Ok(Finished { choice, plan, flags, backstop, clear_crash: fresh, crash_write })
}

/// The download-mode hint is due: the policy is past SAFE and the boot is SAFE (it had no better slot to go to).
pub fn hint(count: u32, safe: bool) -> bool {
    level(count) >= Level::Other && safe
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select::{self, choose, order};

    const EFFS: [Eff; 5] = [Eff::Unknown, Eff::Empty, Eff::Trial, Eff::Good, Eff::Bad];

    fn seen(eff: [Eff; 2], p: u8, a: u32, back: Backstop, stored: u32) -> Seen {
        let store = back.encode(0);
        Seen {
            eff,
            present: [true; 2],
            preferred: p,
            attempts: a,
            store,
            seq: 0,
            back,
            crash: [0; 2],
            stored,
            rwdt: false,
        }
    }

    fn pick_s(s: &Seen, ok: [bool; 2]) -> Option<(Choice, Plan)> {
        let mut v = |x: u8| if ok[x as usize] { Ok(()) } else { Err(Reason::Sha) };
        let n = choose(&s.normal(), &mut v).ok()?;
        let f = finish(n, s, &mut v).expect("the fallback verified before");
        Some((f.choice, f.plan))
    }

    fn pick_l(eff: [Eff; 2], p: u8, a: u32, count: u32, ok: [bool; 2], lp: [bool; 2]) -> Option<(Choice, Plan)> {
        // the count as stored, with the jumps folded in by `plan` (looping slots add 3)
        let back = Backstop { trial: 0, jumps: lp.map(|l| if l { 3 } else { 0 }) };
        pick_s(&seen(eff, p, a, back, count), ok)
    }

    fn pick(eff: [Eff; 2], p: u8, a: u32, count: u32, ok: [bool; 2]) -> Option<Choice> {
        pick_l(eff, p, a, count, ok, [false; 2]).map(|x| x.0)
    }

    #[test]
    fn the_table() {
        let g = [Eff::Good, Eff::Good];
        let row = |c| pick(g, 0, 0, c, [true, true]).map(|x| (x.slot, x.mode.safe, x.skipped));
        for c in 0..3 {
            assert_eq!(row(c), Some((0, false, None)), "{c}");
        }
        for c in 3..6 {
            assert_eq!(row(c), Some((0, true, None)), "{c}");
        }
        for c in 6..9 {
            assert_eq!(row(c), Some((1, false, Some((0, Reason::CrashLoop)))), "{c}");
        }
        for c in 9..=16 {
            let want = if c % 2 == 1 { Some((1, true, Some((0, Reason::CrashLoop)))) } else { Some((0, true, None)) };
            assert_eq!(row(c), want, "{c}");
        }
        // no other GOOD slot at 6: the normal choice SAFE, with the hint
        let r = pick([Eff::Good, Eff::Bad], 0, 0, 6, [true, true]).unwrap();
        assert_eq!((r.slot, r.mode.safe), (0, true));
        assert!(hint(6, r.mode.safe));
        // the other slot does not verify: the normal choice SAFE, the other's failure reported
        let r = pick(g, 0, 0, 7, [true, false]).unwrap();
        assert_eq!((r.slot, r.mode.safe, r.skipped), (0, true, Some((1, Reason::Sha))));
    }

    /// #685: a looping other slot is never tried at 6-8, nor at 9+ while the normal choice runs; once both loop, the
    /// last row alternates them SAFE, so the one that is healthy without apps gets its confirming boot.
    #[test]
    fn a_looping_other_slot_takes_its_safe_turn_only_when_both_loop() {
        let g = [Eff::Good, Eff::Good];
        let row = |c, lp| pick_l(g, 0, 0, c, [true, true], lp).map(|x| (x.0.slot, x.0.mode.safe));
        for c in 6..=16 {
            assert_eq!(row(c, [false, true]), Some((0, true)), "{c}: the other loops, the normal choice does not");
        }
        for c in 6..=8 {
            assert_eq!(row(c, [true, true]), Some((0, true)), "{c}");
        }
        for c in 9..=16 {
            assert_eq!(row(c, [true, true]), Some((c as u8 % 2, true)), "{c}: both loop, they take turns");
        }
    }

    /// review-685 L1: the last row goes by the jumps first, by the count's parity only on a tie.
    #[test]
    fn the_last_row_takes_turns_by_the_jumps() {
        let g = [Eff::Good, Eff::Good];
        for c in [9u32, 10, 15, 16] {
            let at = |j: [u32; 2]| {
                let s = seen(g, 0, 0, Backstop { trial: 0, jumps: j }, c);
                pick_s(&s, [true, true]).map(|x| (x.0.slot, x.0.mode.safe))
            };
            assert_eq!(at([5, 4]), Some((1, true)), "{c}: the other slot jumped less");
            assert_eq!(at([4, 5]), Some((0, true)), "{c}: the normal choice jumped less");
            assert_eq!(at([4, 4]), Some(((c % 2) as u8, true)), "{c}: a tie goes by the parity");
        }
        assert!(last_row_other(0, 1, 10) && !last_row_other(1, 0, 9) && last_row_other(2, 2, 9));
    }

    #[test]
    fn todays_table_the_crashing_slot_is_never_promoted() {
        // review: ota_0 is an IDF image (never verifies), ota_1 the kernel, both UNKNOWN (no bootstate)
        let u = [Eff::Unknown, Eff::Unknown];
        for c in 0..=16 {
            let r = pick(u, 0, 0, c, [false, true]).unwrap();
            assert_eq!((r.slot, r.mode.safe), (1, c >= SAFE_AT), "{c}");
        }
    }

    #[test]
    fn a_trial_is_bounded_by_its_attempts_not_the_count() {
        let eff = [Eff::Good, Eff::Trial];
        for c in 0..=15 {
            let (r, plan) = pick_l(eff, 1, 1, c, [true, true], [false; 2]).unwrap();
            assert_eq!((r.slot, r.mode.trial, r.mode.safe, plan.flag), (1, true, false, 0), "{c}");
        }
        // the other slot's TRIAL (rule 3) has no attempt limit: the count governs it
        let eff = [Eff::Trial, Eff::Bad];
        for c in 3..=15 {
            let r = pick(eff, 1, 0, c, [true, true]).unwrap();
            assert!(!r.mode.trial && (r.mode.safe || r.slot == 1), "{c}");
        }
    }

    /// Every count x effective states x preferred x attempts x looping x verify outcome: something that verifies
    /// always boots, never an unverified slot, SAFE from 3 on unless the boot is a bounded trial or the other slot
    /// at 6..=8, and with one verifying slot every crash-loop boot is SAFE.
    #[test]
    fn exhaustive() {
        let mut n = 0;
        for e0 in EFFS {
            for e1 in EFFS {
                for p in 0..2u8 {
                    for a in 0..=3u32 {
                        for c in 0..=16u32 {
                            for okm in 0..4u8 {
                                for lm in 0..4u8 {
                                    let ok = [okm & 1 != 0, okm & 2 != 0];
                                    let lp = [lm & 1 != 0, lm & 2 != 0];
                                    let eff = [e0, e1];
                                    let ctx = std::format!("{eff:?} p={p} a={a} c={c} ok={ok:?} lp={lp:?}");
                                    let got = pick_l(eff, p, a, c, ok, lp);
                                    assert_eq!(got.is_some(), ok[0] || ok[1], "{ctx}");
                                    n += 1;
                                    let Some((r, plan)) = got else { continue };
                                    check(eff, p, ok, r, plan, &ctx);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(n, 5 * 5 * 2 * 4 * 17 * 4 * 4);
    }

    fn check(eff: [Eff; 2], p: u8, ok: [bool; 2], r: Choice, plan: Plan, ctx: &str) {
        assert!(ok[r.slot as usize], "{ctx}");
        assert_ne!(r.skipped.map(|s| s.0), Some(r.slot), "{ctx}");
        let c = plan.count;
        let bounded = matches!(plan.after, After::Keep(k) if k.mode.trial && k.slot == p);
        if bounded || c < SAFE_AT {
            assert_eq!(plan.after, After::Keep(r), "{ctx}: unchanged");
            return;
        }
        assert!(!r.mode.trial, "{ctx}");
        let other_up =
            (OTHER_AT..OTHER_SAFE_AT).contains(&c) && matches!(eff[r.slot as usize], Eff::Good | Eff::Unknown);
        assert!(r.mode.safe || other_up, "{ctx}: not SAFE in a crash loop");
        if !(ok[0] && ok[1]) {
            assert!(r.mode.safe, "{ctx}: the only verifying slot is the crashing one");
        }
        assert_ne!(plan.flag, 0, "{ctx}");
    }

    #[test]
    fn a_new_run_starts_at_a_trial_and_after_it() {
        let ok = |_| Ok(());
        let n = |eff, p, a| choose(&order(eff, p, a, [false; 2]), &mut { ok }).unwrap();
        let back = Backstop::default();
        let t = [Eff::Good, Eff::Trial];
        let fresh = |c: Choice, a, back| plan(c, &seen(t, 1, a, back, 5)).crashes.fresh;
        // a trial's first jump, not its second
        assert!(fresh(n(t, 1, 0), 0, back));
        assert!(!fresh(n(t, 1, 1), 1, Backstop { trial: 1, jumps: [0; 2] }));
        // the first jump to the GOOD slot after the trial ran out (its jumps still in LP_STORE13), not the ones after
        let out = n(t, 1, 3);
        assert!(fresh(out, 3, Backstop { trial: 3, jumps: [0, 0] }));
        assert!(!fresh(out, 3, Backstop { trial: 3, jumps: [1, 0] }));
        // review-681 L1: the trial still recorded TRIAL (its BAD write failed) after a confirm cleared LP_STORE13
        // (BACKSTOP_CONFIRMED decodes as no jumps at all): no new run, the count stands
        let confirmed = Backstop::decode(select::BACKSTOP_CONFIRMED, 0);
        assert!(!fresh(out, 3, confirmed));
        assert_eq!(plan(out, &seen(t, 1, 3, confirmed, 5)).count, 5);
        assert!(!plan(n([Eff::Good, Eff::Good], 0, 0), &seen([Eff::Good; 2], 0, 0, back, 5)).crashes.fresh);
        // an unbounded trial (rule 3) starts nothing
        let u = n([Eff::Trial, Eff::Bad], 1, 0);
        assert!(!plan(u, &seen([Eff::Trial, Eff::Bad], 1, 0, back, 5)).crashes.fresh);
        let c = Crashes { stored: 5, rwdt: true, jumps: 2, fresh: false };
        assert_eq!(c.count(), 6);
        assert_eq!(Crashes { jumps: 9, ..c }.count(), 9, "unrecorded early deaths count through the jumps");
        assert_eq!(Crashes { fresh: true, ..c }.count(), 0);
    }

    #[test]
    fn a_slot_without_a_partition_is_never_the_other_slot() {
        // review-681 L2: no ota_1 partition (its state UNKNOWN for want of bootstate): 6..=8 and 9.. stay on the
        // normal choice SAFE and never try slot 1
        let u = [Eff::Unknown; 2];
        for c in 0..=16 {
            let s = Seen { present: [true, false], ..seen(u, 0, 0, Backstop::default(), c) };
            let mut tried = std::vec::Vec::new();
            let mut v = |x: u8| {
                tried.push(x);
                Ok(())
            };
            let n = choose(&s.normal(), &mut v).unwrap();
            let f = finish(n, &s, &mut v).unwrap();
            assert_eq!((f.choice.slot, f.choice.mode.safe, f.choice.skipped), (0, c >= SAFE_AT, None), "{c}");
            assert!(!tried.contains(&1), "{c}: tried the missing slot");
        }
    }

    #[test]
    fn finish_sets_the_flags_and_the_backstop() {
        let g = [Eff::Good, Eff::Good];
        let s = Seen { seq: 7, store: 0, ..seen(g, 0, 0, Backstop::default(), 6) };
        let mut v = |_| Ok(());
        let f = finish(choose(&s.normal(), &mut v).unwrap(), &s, &mut v).unwrap();
        assert_eq!(f.choice.slot, 1);
        assert_eq!(f.flags, bootinfo::FLAG_FALLBACK | bootinfo::FLAG_CRASH);
        assert_eq!(Backstop::decode(f.backstop, 7), Backstop { trial: 0, jumps: [0, 1] });
        assert!(!f.clear_crash);
        assert_eq!(f.crash_write, None, "no record, no RWDT: nothing to write");
    }

    #[test]
    fn the_stored_count_is_the_kernels() {
        assert_eq!(stored_count([0, 0]), 0, "power-on");
        assert_eq!(stored_count([0xFFFF_FFFF, 0xFFFF_FFFF]), 0);
        // the cross-check against kcore's encoder is tests/crash_loop.rs
    }
}
