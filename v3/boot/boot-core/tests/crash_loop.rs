//! The composed crash-loop policy (#681), boot by boot: the stage (boot-core `select` + `crashloop`, the same calls
//! `boot::select` makes) and the kernel (lichen-kcore `crash`: the record, its count, `after_crash`; and the bootstate
//! steps the kernel takes: the trial bit, BAD for a skip, GOOD + the backstop clear at the 10 s confirm, the count
//! cleared at stable). Each slot holds an image with one behaviour; every combination of behaviours, slot states and
//! starting counts runs until a boot reaches stable or the run is long enough to be a loop.
use boot_core::bootinfo::{FLAG_CRASH, FLAG_SAFE, FLAG_TRIAL};
use boot_core::bootstate::{Reason, Record, SlotRecord, State};
use boot_core::crashloop::{self, stored_count, Seen};
use boot_core::select::{self, choose, effective, BACKSTOP_CONFIRMED};
use lichen_kcore::crash::{self as kc, Action, BootFacts, Kind};
use lichen_kcore::gate;
use lichen_kcore::palloc::PSRAM_BYTES;

/// What an image does once booted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Image {
    /// Hangs before the kernel's `ready`: the RWDT resets the chip, nothing is recorded.
    DiesEarly,
    /// A recorded crash before the 10 s confirm.
    CrashEarly,
    /// A recorded crash after the confirm, before stable.
    CrashLate,
    /// Its apps crash it after the confirm; without apps (a SAFE boot, which kcore `gate` degrades) it is healthy.
    AppsCrash,
    /// Healthy to stable.
    Healthy,
}
const IMAGES: [Image; 5] = [Image::DiesEarly, Image::CrashEarly, Image::CrashLate, Image::AppsCrash, Image::Healthy];

/// Reset reasons (ROM rom/rtc.h): a software reset, the RWDT's system reset.
const RST_SW: u32 = 3;
const RST_RWDT: u32 = 9;

fn sha8(slot: usize) -> [u8; 8] {
    [0xA0 + slot as u8; 8]
}

#[derive(Debug, Clone, Copy)]
struct Badge {
    /// Which slots hold an image that verifies (today's table: ota_0 is an IDF image the stage refuses).
    valid: [bool; 2],
    rec: Option<Record>,
    lp13: u32,
    crash: [u32; 2],
    reset_reason: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Boot {
    slot: u8,
    flags: u8,
    count: u32,
}

/// The kernel's new record after a bootstate change (a new seq erases the attempt bitmap).
fn rewrite(rec: &mut Option<Record>, f: impl FnOnce(&mut Record)) {
    let mut r = rec.unwrap_or(Record {
        seq: 0,
        preferred: 0,
        slots: [SlotRecord { state: State::Empty, bad_reason: Reason::None, sha8: [0; 8] }; 2],
        attempts: 0,
    });
    f(&mut r);
    r.seq += 1;
    r.attempts = 0;
    *rec = Some(r);
}

/// One stage pass: what it boots, and the registers it leaves. The composition is boot-core's own (`Seen::read`,
/// `Seen::normal`, `choose`, `finish`: the calls `boot::select` makes, review-681 L3); only the flash is modelled.
fn stage(b: &mut Badge) -> Boot {
    let eff = [0, 1].map(|i| effective(b.rec.as_ref(), i, Some(sha8(i))));
    let seen = Seen::read(eff, [true; 2], b.rec.as_ref(), b.lp13, b.crash, b.reset_reason);
    let valid = b.valid;
    let mut verify = |s: u8| if valid[s as usize] { Ok(()) } else { Err(Reason::Sha) };
    let n = choose(&seen.normal(), &mut verify).expect("a slot verifies: something boots");
    let f = crashloop::finish(n, &seen, &mut verify).expect("the fallback verified before");
    if f.clear_crash {
        b.crash = [0, 0];
    }
    b.lp13 = f.backstop;
    let c = f.choice;
    // the kernel's on_boot: the trial bit, then BAD for a skip whose reason marks BAD
    if c.mode.trial {
        if let Some(r) = b.rec.as_mut() {
            r.attempts += 1;
        }
    }
    if let Some((s, why)) = c.skipped {
        if why.marks_bad() && b.rec.is_some() {
            rewrite(&mut b.rec, |r| {
                r.slots[s as usize].state = State::Bad;
                r.slots[s as usize].bad_reason = why;
            });
        }
    }
    Boot { slot: c.slot, flags: f.flags, count: f.plan.count }
}

/// One kernel run on a stage boot. Returns true when it reached stable.
fn kernel(b: &mut Badge, boot: Boot, image: Image) -> bool {
    let facts = BootFacts { stage: true, trial: boot.flags & FLAG_TRIAL != 0, reset_reason: b.reset_reason };
    if image == Image::DiesEarly {
        b.reset_reason = RST_RWDT;
        return false;
    }
    // ready(): an RWDT reset before this boot is counted
    let mut last = kc::Record::decode(b.crash);
    if facts.counts_rwdt_reset() {
        let r = kc::Record::new(Kind::Hang, 0, 0, kc::CODE_RWDT, 0, last);
        b.crash = r.encode();
        last = Some(r);
    }
    // prod's degraded-boot gate (#682 K1): a SAFE boot starts no apps (PMA and PSRAM are fine in the model)
    let found = gate::Facts { safe: boot.flags & FLAG_SAFE != 0, pma: [true; 2], psram_bytes: Some(PSRAM_BYTES) };
    let degraded = gate::gate(&found).is_some();
    let crash_late = match image {
        Image::CrashEarly => None,
        Image::CrashLate => Some(()),
        Image::AppsCrash if !degraded => Some(()),
        _ => {
            confirm(b, boot, degraded);
            b.crash = [0, 0]; // stable
            return true;
        }
    };
    if crash_late.is_some() {
        confirm(b, boot, degraded);
    }
    let r = kc::Record::new(Kind::Panic, 0, 0, 2, 0, last);
    b.crash = r.encode();
    assert_eq!(facts.after_crash(r.count), Action::Reset, "a stage boot never halts");
    b.reset_reason = RST_SW;
    false
}

/// The 10 s confirm (boot-core `bootstate_write::confirm` via the kernel's `confirm_good`): GOOD unless SAFE, a
/// crash-loop or a degraded boot, then the backstop clear.
fn confirm(b: &mut Badge, boot: Boot, degraded: bool) {
    if !degraded && boot.flags & (FLAG_SAFE | FLAG_CRASH) == 0 {
        let s = boot.slot as usize;
        let already = b.rec.is_some_and(|r| r.slots[s].state == State::Good && r.preferred == boot.slot);
        if !already {
            rewrite(&mut b.rec, |r| {
                r.slots[s] = SlotRecord { state: State::Good, bad_reason: Reason::None, sha8: sha8(s) };
                r.preferred = boot.slot;
            });
        }
    }
    b.lp13 = BACKSTOP_CONFIRMED;
}

fn record(states: [State; 2], preferred: u8) -> Option<Record> {
    let slot = |i: usize| SlotRecord { state: states[i], bad_reason: Reason::None, sha8: sha8(i) };
    Some(Record { seq: 1, preferred, slots: [slot(0), slot(1)], attempts: 0 })
}

fn run(rec: Option<Record>, images: [Image; 2], stored: u8, boots: usize) -> (Vec<Boot>, bool) {
    run_v(rec, images, [true; 2], stored, boots)
}

fn run_v(rec: Option<Record>, images: [Image; 2], valid: [bool; 2], stored: u8, boots: usize) -> (Vec<Boot>, bool) {
    let crash = if stored == 0 {
        [0, 0]
    } else {
        kc::Record { count: stored, ..kc::Record::new(Kind::Panic, 0, 0, 2, 0, None) }.encode()
    };
    let mut b = Badge { valid, rec, lp13: 0, crash, reset_reason: 1 };
    let mut seen = Vec::new();
    for _ in 0..boots {
        let boot = stage(&mut b);
        seen.push(boot);
        if kernel(&mut b, boot, images[boot.slot as usize]) {
            return (seen, true);
        }
    }
    (seen, false)
}

fn slots(v: &[Boot]) -> Vec<(u8, bool)> {
    v.iter().map(|b| (b.slot, b.flags & FLAG_SAFE != 0)).collect()
}

const N: (u8, bool) = (0, false);
const S: (u8, bool) = (0, true);
const N1: (u8, bool) = (1, false);
const S1: (u8, bool) = (1, true);

#[test]
fn a_late_crash_goes_safe_at_3_and_to_the_other_good_slot_at_6() {
    let (v, ok) = run(record([State::Good, State::Good], 0), [Image::CrashLate, Image::Healthy], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N, N, N, S, S, S, N1]);
    assert_eq!(v.iter().map(|b| b.count).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5, 6]);
    assert!(v[3..].iter().all(|b| b.flags & FLAG_CRASH != 0));
}

#[test]
fn crashing_apps_are_stopped_by_safe() {
    let (v, ok) = run(record([State::Good, State::Good], 0), [Image::AppsCrash, Image::Healthy], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N, N, N, S]);
}

#[test]
fn a_crashing_trial_falls_back_by_its_attempts_and_the_good_slot_starts_a_new_run() {
    let (v, ok) = run(record([State::Good, State::Trial], 1), [Image::Healthy, Image::CrashEarly], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N1, N1, N1, N]);
    assert!(v[..3].iter().all(|b| b.flags & FLAG_TRIAL != 0));
    assert_eq!(v[3].count, 0, "the trial's crashes do not land on the GOOD slot");
    // the GOOD slot crashing after it: its own run, SAFE only after its own 3
    let (v, _) = run(record([State::Good, State::Trial], 1), [Image::CrashLate, Image::CrashEarly], 0, 12);
    assert_eq!(slots(&v)[..9], [N1, N1, N1, N, N, N, S, S, S]);
}

#[test]
fn a_trial_that_crashes_after_its_confirm_is_a_good_slot_with_a_fresh_count() {
    let (v, ok) = run(record([State::Good, State::Trial], 1), [Image::Healthy, Image::CrashLate], 7, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N1, N1, N1, S1, S1, S1, N]);
}

#[test]
fn a_kernel_that_dies_before_it_records_is_passed_over_by_its_jumps() {
    let (v, ok) = run(record([State::Good, State::Good], 0), [Image::DiesEarly, Image::Healthy], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N, N, N, N1]);
    // and with no other GOOD slot: SAFE, then the other slot SAFE at 9
    let (v, ok) = run(record([State::Good, State::Bad], 0), [Image::DiesEarly, Image::Healthy], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v).last(), Some(&S1));
}

#[test]
fn both_slots_crashing_never_halts() {
    let (v, ok) = run(record([State::Good, State::Good], 0), [Image::CrashLate, Image::CrashLate], 0, 40);
    assert!(!ok);
    assert_eq!(slots(&v)[..11], [N, N, N, S, S, S, N1, N1, N1, S1, S]);
    assert!(v[9..].iter().all(|b| b.flags & FLAG_SAFE != 0), "the last row holds");
    assert!(v[9..].iter().any(|b| b.slot == 0) && v[9..].iter().any(|b| b.slot == 1), "both slots take turns");
    assert!(v[30..].windows(2).all(|w| w[0].slot != w[1].slot), "still alternating once the count is full");
    assert!(v.iter().all(|b| b.count <= 15));
}

#[test]
fn todays_table_a_crashing_kernel_in_ota_1_goes_safe_and_stays_safe() {
    // ota_0 holds the v2 IDF image (the stage refuses it every boot), no bootstate, layout 0
    let (v, ok) = run_v(None, [Image::Healthy, Image::CrashLate], [false, true], 0, 16);
    assert!(!ok);
    assert!(v.iter().all(|b| b.slot == 1));
    assert_eq!(slots(&v)[..4], [N1, N1, N1, S1]);
    assert!(v[3..].iter().all(|b| b.flags & FLAG_SAFE != 0), "never back to a normal boot with apps");
    // and a kernel whose apps crash it recovers in SAFE
    let (v, ok) = run_v(None, [Image::Healthy, Image::AppsCrash], [false, true], 0, 16);
    assert!(ok);
    assert_eq!(slots(&v), [N1, N1, N1, S1]);
}

#[test]
fn a_dev_write_without_bootstate_follows_the_same_rows() {
    let (v, ok) = run(None, [Image::CrashLate, Image::Healthy], 0, 30);
    assert!(ok);
    assert_eq!(slots(&v), [N, N, N, S, S, S, N1]);
}

/// Every image pair x slot states x preferred x starting count: a stage boot never halts, something always boots,
/// and when any slot's image is healthy at least without apps, a boot reaches stable within 20.
#[test]
fn every_combination_recovers_when_it_can() {
    let states = [State::Good, State::Trial, State::Bad, State::Empty];
    let mut n = 0;
    for i0 in IMAGES {
        for i1 in IMAGES {
            for s0 in states {
                for s1 in states {
                    for p in 0..2u8 {
                        for stored in [0u8, 2, 3, 5, 6, 8, 9, 15] {
                            let recs = [record([s0, s1], p), None];
                            for rec in recs {
                                for valid in [[true, true], [false, true], [true, false]] {
                                    let (v, ok) = run_v(rec, [i0, i1], valid, stored, 20);
                                    let ctx = format!(
                                        "{i0:?}/{i1:?} {s0:?}/{s1:?} p={p} stored={stored} rec={} valid={valid:?}",
                                        rec.is_some()
                                    );
                                    let saveable = [i0, i1]
                                        .iter()
                                        .zip(valid)
                                        .any(|(i, ok)| ok && matches!(i, Image::Healthy | Image::AppsCrash));
                                    assert_eq!(ok, saveable, "{ctx}: {:?}", slots(&v));
                                    n += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(n, 5 * 5 * 4 * 4 * 2 * 8 * 2 * 3);
}

/// boot-core reads the count from the words kcore writes: every record kcore encodes, and every word pair.
#[test]
fn the_stage_reads_the_kernels_count() {
    for kind in [Kind::Stop, Kind::Panic, Kind::Hang] {
        for count in 1..=15u8 {
            for epc in [0, 0x4FF1_2344, u32::MAX] {
                let r = kc::Record { count, epc, ..kc::Record::new(kind, 1, 0x3800_0005, 3, epc, None) };
                assert_eq!(stored_count(r.encode()), count as u32);
            }
        }
    }
    let mut x = 0x1234_5678u32;
    for _ in 0..200_000 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        let w = [x, x.rotate_left(7) ^ 0x9E37_79B9];
        for w in [w, [w[0] & 0x00FF_FFFF | 0xC7 << 24, w[1]]] {
            assert_eq!(stored_count(w), kc::Record::decode(w).map_or(0, |r| r.count as u32), "{w:x?}");
        }
    }
    assert_eq!(crashloop::RWDT_RESETS, kc::RWDT_RESETS);
    assert_eq!(crashloop::SAFE_AT, kc::RESET_BUDGET as u32);
    let _ = select::BACKSTOP_TAG;
}
