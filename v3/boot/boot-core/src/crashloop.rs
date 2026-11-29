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
//! | 9.. | odd: the other slot SAFE if it verifies, even: the normal choice SAFE (the two take turns) |
//!
//! "The other slot" is the other one of the normal choice: the slot `select` would boot (verified), not merely its
//! first candidate, so a preferred slot that never verifies (today's table: ota_0 is an IDF image) is no reference.
//! A boot with FLAG_CRASH never changes bootstate (its
//! confirm only clears the backstop, `bootstate_write::confirm`), so the preferred slot and with it the normal choice
//! stay put for the whole run; a slot that keeps dying before its confirm (`Backstop::looping`) is not the other slot.
//! From 3 on BootInfo carries FLAG_CRASH, and from 6 on, when the policy has nowhere better to go, the stage prints the
//! download-mode hint. Nothing halts: the kernel resets after every crash on a stage boot, and once its count is full
//! it steps 14, 15, 14, ..., so the last row keeps trying both slots.
//!
//! The preferred slot's TRIAL is bounded by its attempts, not by this count, and is never overridden (the other slot's
//! TRIAL, select rule 3, has no attempt limit, so the count governs it). Its
//! crashes would land on the slot after it, so two boots start a new run (`Crashes::fresh`, the stage clears
//! LP_STORE12/14 before the jump): a trial's first jump, and the first jump to the fallback after a trial ran out of
//! attempts. The count this boot sees is the stored one plus one when this boot follows an RWDT reset (the kernel adds
//! that one only later, in its `ready`), or the normal choice's unconfirmed jumps in LP_STORE13 if that is more: a
//! kernel that dies before `ready` every boot records nothing, and only the jumps move.
use crate::bootinfo;
use crate::bootstate::Reason;
use crate::select::{Backstop, Candidate, Choice, Eff, Mode};

pub const SAFE_AT: u32 = 3;
pub const OTHER_AT: u32 = 6;
pub const OTHER_SAFE_AT: u32 = 9;

/// kcore crash.rs `TAG`, in bits 31..24 of LP_STORE12.
pub const CRASH_TAG: u32 = 0xC7;
/// ROM reset reasons that are the RWDT's (kcore crash.rs `RWDT_RESETS`): HP_SYS_LP_WDT_RESET, HP_CORE_LP_WDT_RESET,
/// CHIP_LP_WDT_RESET.
pub const RWDT_RESETS: [u32; 3] = [9, 13, 16];

/// The crash count in the kernel's record words [LP_STORE12, LP_STORE14]; 0 for no record (power-on, foreign, bad
/// check). Word 0: tag 31..24, count 23..20, kind 19..18, ..., check 3..0 (kcore `Record::encode`).
pub fn stored_count(w: [u32; 2]) -> u32 {
    let high = w[0] & !0xF;
    let x = high ^ w[1] ^ (w[1] >> 16) ^ 0x5A5A;
    let check = (x ^ (x >> 4) ^ (x >> 8) ^ (x >> 12)) & 0xF;
    if w[0] >> 24 != CRASH_TAG || w[0] & 0xF != check || (w[0] >> 18) & 3 == 3 {
        return 0;
    }
    (w[0] >> 20) & 0xF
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
    /// This boot follows an RWDT reset (core 0's reset reason is in `RWDT_RESETS`).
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

/// `n` = the normal choice (`select::choose` over `select::order`: verified, so it is the slot that really boots and
/// the reference for "the other slot"); `stored` = `stored_count` of LP_STORE12/14; `rwdt` = this boot follows an
/// RWDT reset. The stage and the host model (tests/crash_loop.rs) both go through this and `resolve`.
pub fn plan(n: Choice, eff: [Eff; 2], preferred: u8, attempts: u32, back: Backstop, stored: u32, rwdt: bool) -> Plan {
    let slot = n.slot as usize & 1;
    let bounded = n.mode.trial && n.slot == preferred & 1;
    // all unconfirmed jumps to that slot: a trial's are counted apart (Backstop::trial)
    let jumps = back.jumps[slot] + if n.mode.trial { back.trial } else { 0 };
    let fresh = (bounded && attempts == 0 && back.trial == 0)
        || (!n.mode.trial && matches!(n.skipped, Some((_, Reason::Attempts))) && back.jumps[slot] == 0);
    let crashes = Crashes { stored, rwdt, jumps, fresh };
    let count = crashes.count();
    let lv = level(count);
    let flag = if lv != Level::Normal && !bounded { bootinfo::FLAG_CRASH } else { 0 };
    let after = if lv == Level::Normal || bounded { After::Keep(n) } else { crash(n, eff, count, back.looping()) };
    Plan { after, crashes, count, flag }
}

/// Past `SAFE_AT`: the normal choice SAFE, or the other slot first (`looping` = `Backstop::looping`: a slot that keeps
/// dying before its confirm is not tried).
fn crash(n: Choice, eff: [Eff; 2], count: u32, looping: [bool; 2]) -> After {
    let fallback = Choice { mode: Mode { trial: false, safe: true, ..n.mode }, ..n };
    let other = n.slot ^ 1;
    let o = eff[other as usize];
    let mode = |safe| Mode { trial: false, safe, unknown: o == Eff::Unknown };
    match level(count) {
        _ if looping[other as usize] => After::Keep(fallback),
        Level::Other if matches!(o, Eff::Good | Eff::Unknown) => {
            After::Try { other: Candidate { slot: other, mode: mode(false) }, fallback }
        }
        // the last row alternates the two slots SAFE (the kernel's count steps 14, 15, 14, ... once it is full)
        Level::OtherSafe if count % 2 == 1 => {
            After::Try { other: Candidate { slot: other, mode: mode(true) }, fallback }
        }
        _ => After::Keep(fallback),
    }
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

/// The download-mode hint is due: the policy is past SAFE and the boot is SAFE (it had no better slot to go to).
pub fn hint(count: u32, safe: bool) -> bool {
    level(count) >= Level::Other && safe
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select::{choose, order};

    const EFFS: [Eff; 5] = [Eff::Unknown, Eff::Empty, Eff::Trial, Eff::Good, Eff::Bad];

    fn pick_l(eff: [Eff; 2], p: u8, a: u32, count: u32, ok: [bool; 2], lp: [bool; 2]) -> Option<(Choice, Plan)> {
        let mut v = |s: u8| if ok[s as usize] { Ok(()) } else { Err(Reason::Sha) };
        let n = choose(&order(eff, p, a, [false; 2]), &mut v).ok()?;
        let back = Backstop { trial: 0, jumps: lp.map(|l| if l { 3 } else { 0 }) };
        // the count as stored, with the jumps folded in by `plan` (looping slots add 3)
        let plan = plan(n, eff, p, a, back, count, false);
        Some((resolve(plan.after, &mut v).expect("the fallback verified before"), plan))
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
        let fresh = |c: Choice, a, back| plan(c, [Eff::Good, Eff::Trial], 1, a, back, 5, false).crashes.fresh;
        // a trial's first jump, not its second
        assert!(fresh(n([Eff::Good, Eff::Trial], 1, 0), 0, back));
        assert!(!fresh(n([Eff::Good, Eff::Trial], 1, 1), 1, Backstop { trial: 1, jumps: [0; 2] }));
        // the first jump to the GOOD slot after the trial ran out, and not the ones after it
        let out = n([Eff::Good, Eff::Trial], 1, 3);
        assert!(fresh(out, 3, back));
        assert!(!fresh(out, 3, Backstop { trial: 3, jumps: [1, 0] }));
        assert!(!plan(n([Eff::Good, Eff::Good], 0, 0), [Eff::Good; 2], 0, 0, back, 5, false).crashes.fresh);
        // an unbounded trial (rule 3) starts nothing
        let t = n([Eff::Trial, Eff::Bad], 1, 0);
        assert!(!plan(t, [Eff::Trial, Eff::Bad], 1, 0, back, 5, false).crashes.fresh);
        let c = Crashes { stored: 5, rwdt: true, jumps: 2, fresh: false };
        assert_eq!(c.count(), 6);
        assert_eq!(Crashes { jumps: 9, ..c }.count(), 9, "unrecorded early deaths count through the jumps");
        assert_eq!(Crashes { fresh: true, ..c }.count(), 0);
    }

    #[test]
    fn the_stored_count_is_the_kernels() {
        assert_eq!(stored_count([0, 0]), 0, "power-on");
        assert_eq!(stored_count([0xFFFF_FFFF, 0xFFFF_FFFF]), 0);
        // the cross-check against kcore's encoder is tests/crash_loop.rs
    }
}
