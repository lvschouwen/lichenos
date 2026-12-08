//! The composed crash-loop policy (#681), boot by boot: the stage (boot-core `select` + `crashloop`, the same calls
//! `boot::select` makes) and the kernel (lichen-kcore `crash`: the record, its count, `after_crash`; the kcore gate;
//! and the bootstate writer the kernel runs: the trial bit, BAD for a skip, `confirm_boot` at the 10 s confirm, the
//! count cleared at stable). The bootstate lives in an in-memory NOR flash that the stage reads and the writer
//! erases and programs, so the model runs boot-core's own writer, not a copy of it (review-681 L4). Each slot holds an
//! image with one behaviour; every combination of behaviours, slot states, starting counts, layouts and a confirm
//! whose GOOD write fails runs until a boot reaches stable or the run is long enough to be a loop.
use boot_core::bootinfo::{BootInfo, FLAG_CRASH, FLAG_SAFE, FLAG_TRIAL, SKIPPED_NONE};
use boot_core::bootstate::{Reason, Record, SlotRecord, State, SECTOR};
use boot_core::bootstate_write::{self as bw, FlashWrite, Good};
use boot_core::crashloop::{self, stored_count, Seen};
use boot_core::flash::{FlashError, FlashRead};
use boot_core::layout::{BOOTSTATE, LAYOUT_ID};
use boot_core::select::{self, choose, effective, Backstop, BACKSTOP_CONFIRMED};
use lichen_kcore::crash::{self as kc, Action, BootFacts, Kind};
use lichen_kcore::gate;
use lichen_kcore::palloc::PSRAM_BYTES;

/// What an image does once booted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Image {
    /// Hangs before the kernel's `ready`, after `arm`: the RWDT resets the chip; the kernel records nothing, the next
    /// stage pass counts the RWDT reset (#696).
    DiesEarly,
    /// Hangs before the kernel's `arm` (#696): nothing of this boot touches the store, not even the previous crash's
    /// this-boot mark; the RWDT resets the chip.
    DiesBeforeArm,
    /// A recorded crash before the 10 s confirm.
    CrashEarly,
    /// A recorded crash after the confirm, before stable.
    CrashLate,
    /// As `CrashLate`, but core 0 never reaches its software reset: the RWDT ends the boot (#696, the `wdt` bench).
    CrashLateRwdt,
    /// Its apps crash it after the confirm; without apps (a SAFE boot, which kcore `gate` degrades) it is healthy.
    AppsCrash,
    /// Its apps crash it before the 10 s confirm; without apps it is healthy (#685 way in b).
    AppsCrashEarly,
    /// Healthy to stable.
    Healthy,
}
const IMAGES: [Image; 8] = [
    Image::DiesEarly,
    Image::DiesBeforeArm,
    Image::CrashEarly,
    Image::CrashLate,
    Image::CrashLateRwdt,
    Image::AppsCrash,
    Image::AppsCrashEarly,
    Image::Healthy,
];

/// Reset reasons (ROM rom/rtc.h): a software reset, the RWDT's system reset.
const RST_SW: u32 = 3;
const RST_RWDT: u32 = 9;

fn sha8(slot: usize) -> [u8; 8] {
    [0xA0 + slot as u8; 8]
}

/// The bootstate partition as NOR flash: an erase sets a sector to 0xFF, a program only clears bits. While `fail` is
/// set every erase and program fails and changes nothing (the model's failing GOOD write).
#[derive(Debug, Clone)]
struct Nor {
    mem: Vec<u8>,
    fail: bool,
}

impl Nor {
    fn blank() -> Self {
        Nor { mem: vec![0xFF; BOOTSTATE.size as usize], fail: false }
    }
    fn range(&self, offset: u32, len: usize) -> Result<core::ops::Range<usize>, FlashError> {
        let o = offset.checked_sub(BOOTSTATE.offset).ok_or(FlashError)? as usize;
        (o + len <= self.mem.len()).then_some(o..o + len).ok_or(FlashError)
    }
}

impl FlashRead for Nor {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        let r = self.range(offset, buf.len())?;
        buf.copy_from_slice(&self.mem[r]);
        Ok(())
    }
}

impl FlashWrite for Nor {
    fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError> {
        let r = self.range(offset & !(SECTOR - 1), SECTOR as usize)?;
        if self.fail {
            return Err(FlashError);
        }
        self.mem[r].fill(0xFF);
        Ok(())
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        let r = self.range(offset, data.len())?;
        if self.fail {
            return Err(FlashError);
        }
        self.mem[r].iter_mut().zip(data).for_each(|(m, d)| *m &= d);
        Ok(())
    }
}

/// How a run is set up beyond the slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Setup {
    /// The flash holds the v3 layout (BootInfo layout_id = LAYOUT_ID): the kernel writes bootstate. Otherwise (today's
    /// table, layout 0) the kernel writes none and the stage reads none.
    v3: bool,
    /// Every confirm's bootstate write fails (a flash error at the 10 s confirm).
    fail_good: bool,
}
const V3: Setup = Setup { v3: true, fail_good: false };

#[derive(Debug, Clone)]
struct Badge {
    /// Which slots hold an image that verifies (today's table: ota_0 is an IDF image the stage refuses).
    valid: [bool; 2],
    setup: Setup,
    flash: Nor,
    lp13: u32,
    crash: [u32; 2],
    reset_reason: u32,
}

impl Badge {
    /// The record the stage reads (none on a foreign layout: the stage reads bootstate only for the v3 layout).
    fn rec(&mut self) -> Option<Record> {
        if self.setup.v3 {
            bw::read_view(&mut self.flash).rec
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Boot {
    slot: u8,
    flags: u8,
    count: u32,
    info: BootInfo,
    /// The stage's RWDT decision: counted (+1), and whether it started a new run.
    rwdt: bool,
    fresh: bool,
}

/// One stage pass: what it boots, the BootInfo it hands over, and the registers it leaves. The composition is
/// boot-core's own (`Seen::read`, `Seen::normal`, `choose`, `finish`: the calls `boot::select` makes, review-681 L3);
/// the BootInfo is filled as `boot::select` fills it.
fn stage(b: &mut Badge) -> Boot {
    let rec = b.rec();
    let eff = [0, 1].map(|i| effective(rec.as_ref(), i, Some(sha8(i))));
    let seen = Seen::read(eff, [true; 2], rec.as_ref(), b.lp13, b.crash, b.reset_reason);
    let valid = b.valid;
    let mut verify = |s: u8| if valid[s as usize] { Ok(()) } else { Err(Reason::Sha) };
    let n = choose(&seen.normal(), &mut verify).expect("a slot verifies: something boots");
    let f = crashloop::finish(n, &seen, &mut verify).expect("the fallback verified before");
    if f.clear_crash {
        b.crash = [0, 0];
    } else if let Some(w) = f.crash_write {
        b.crash = w;
    }
    assert!(!crashloop::marked(b.crash), "the stage clears the mark before every jump (#696)");
    b.lp13 = f.backstop;
    let c = f.choice;
    let (skipped_slot, skip_reason) = c.skipped.map_or((SKIPPED_NONE, 0), |(s, r)| (s, r as u8));
    let mut sha256 = [0u8; 32];
    sha256[..8].copy_from_slice(&sha8(c.slot as usize));
    let info = BootInfo {
        slot: c.slot,
        flags: f.flags,
        attempts: seen.attempts.min(0xFF) as u8,
        skipped_slot,
        skip_reason,
        sha256,
        bootstate_seq: seen.seq,
        layout_id: if b.setup.v3 { LAYOUT_ID } else { 0 },
        skipped_sha8: c.skipped.map_or([0; 8], |(s, _)| sha8(s as usize)),
        reset_reason: [b.reset_reason, b.reset_reason],
        ..BootInfo::default()
    };
    Boot { slot: c.slot, flags: f.flags, count: f.plan.count, info, rwdt: f.plan.crashes.rwdt, fresh: f.clear_crash }
}

/// The kernel's `bootstate::on_boot` (v3 layout only): the trial bit for a TRIAL of the record the stage read (the
/// kernel's own check of seq, state and sha is not modelled: here a TRIAL boot is always of that record), then BAD
/// for a skip whose reason marks BAD. Both through boot-core's writer.
fn on_boot(b: &mut Badge, i: &BootInfo) {
    if i.layout_id != LAYOUT_ID {
        return;
    }
    if i.flags & FLAG_TRIAL != 0 {
        bw::burn_attempt(&mut b.flash, i.bootstate_seq).expect("the trial bit burns");
    }
    if let Some(change) = bw::skipped_bad(i) {
        bw::update(&mut b.flash, change).expect("the BAD record lands");
    }
}

/// One kernel run on a stage boot. Returns true when it reached stable.
fn kernel(b: &mut Badge, boot: Boot, image: Image) -> bool {
    let facts = BootFacts { stage: true, trial: boot.flags & FLAG_TRIAL != 0, reset_reason: b.reset_reason };
    if image == Image::DiesBeforeArm {
        b.reset_reason = RST_RWDT;
        return false;
    }
    // bootstate::at_boot: health::arm (the previous crash's this-boot mark cleared, #693), then on_boot
    if let Some(w) = kc::at_arm(b.crash) {
        b.crash = w;
    }
    on_boot(b, &boot.info);
    if image == Image::DiesEarly {
        b.reset_reason = RST_RWDT;
        return false;
    }
    // ready(): the stage counted an RWDT reset already (#696); the kernel only reports it
    let last = kc::Record::decode(b.crash);
    if facts.counts_rwdt_reset() {
        // review-696 L2: the kernel's line names the stage's decision, read from the record alone
        let want = match (boot.fresh, boot.rwdt) {
            (true, _) => kc::RwdtCase::NewRun,
            (false, true) => kc::RwdtCase::Counted,
            (false, false) => kc::RwdtCase::Tail,
        };
        assert_eq!(kc::rwdt_case(last), want, "{boot:?}");
    }
    // prod's degraded-boot gate (#682 K1): a SAFE boot starts no apps (PMA and PSRAM are fine in the model)
    let handoff = gate::Handoff::Stage { safe: boot.flags & FLAG_SAFE != 0, trial: facts.trial, reset_reason: 0 };
    let found = gate::Facts { boot: handoff, pma: [true; 2], psram_bytes: Some(PSRAM_BYTES) };
    let degraded = gate::gate(&found).is_some();
    let crash_late = match image {
        Image::CrashEarly => false,
        Image::AppsCrashEarly if !degraded => false,
        Image::CrashLate | Image::CrashLateRwdt => true,
        Image::AppsCrash if !degraded => true,
        _ => {
            confirm(b, boot, degraded);
            stable(b, boot, degraded);
            return true;
        }
    };
    if crash_late {
        confirm(b, boot, degraded);
    }
    let (r, w) = kc::on_crash(b.crash, Kind::Panic, 0, 0, 2, 0);
    b.crash = w.expect("this boot's first crash is stored");
    assert_eq!(r.count, kc::next_count(last), "one crash, one count");
    // #693: core 1 then stops (code 3) as a consequence; it neither counts nor lowers the count
    let (_, again) = kc::on_crash(b.crash, Kind::Stop, 1, 1, 3, 0x4FF0_0100);
    assert_eq!(again, None, "the follow-up stop keeps the store");
    assert_eq!(facts.after_crash(r.count), Action::Reset, "a stage boot never halts");
    b.reset_reason = if image == Image::CrashLateRwdt { RST_RWDT } else { RST_SW };
    false
}

/// The 10 s confirm: the kernel's `confirm_good`, which is boot-core's `confirm_boot` over the flash and LP_STORE13.
/// A write that fails leaves the record and the backstop as they were.
fn confirm(b: &mut Badge, boot: Boot, degraded: bool) {
    let before = (b.flash.mem.clone(), b.lp13);
    b.flash.fail = b.setup.fail_good;
    let lp13 = &mut b.lp13;
    let c = bw::confirm_boot(Some(&mut b.flash), Some(&boot.info), degraded, || {
        *lp13 = BACKSTOP_CONFIRMED;
        true
    });
    b.flash.fail = false;
    let wrote = matches!(c.good, Good::Wrote(_));
    if let Good::Failed(_) = c.good {
        assert_eq!((&b.flash.mem, b.lp13), (&before.0, before.1), "a failed GOOD write keeps LP_STORE13");
    }
    assert_eq!(c.backstop_cleared, b.lp13 == BACKSTOP_CONFIRMED && !matches!(c.good, Good::Failed(_)));
    assert!(!wrote || (!degraded && boot.flags & (FLAG_SAFE | FLAG_CRASH) == 0), "GOOD only for a normal boot");
}

/// `STABLE_MS` healthy: the kernel's `stable_good` (boot-core `bootstate_write::stable`: GOOD + preferred for a
/// crash-loop boot that ran its apps, #681 K2), then the crash count cleared, unless that write failed: then the count
/// stays, so the next reset goes straight back to this slot instead of crashing through the old one (review-685 L2).
/// The failing-write knob fails this write too.
fn stable(b: &mut Badge, boot: Boot, degraded: bool) {
    b.flash.fail = b.setup.fail_good;
    let g = bw::stable(Some(&mut b.flash), Some(&boot.info), degraded);
    b.flash.fail = false;
    let recovered = boot.flags & FLAG_CRASH != 0 && boot.flags & FLAG_SAFE == 0 && !degraded && b.setup.v3;
    assert_eq!(g.is_some(), recovered, "{boot:?}");
    if !matches!(g, Some(Good::Failed(_))) {
        b.crash = [0, 0];
    }
}

fn record(states: [State; 2], preferred: u8) -> Option<Record> {
    record_r(states.map(|s| (s, Reason::None)), preferred)
}

/// A record with each slot's BAD reason as well (#697: a corruption mark is re-verified, a runtime one is not).
fn record_r(slots: [(State, Reason); 2], preferred: u8) -> Option<Record> {
    let slot = |i: usize| SlotRecord { state: slots[i].0, bad_reason: slots[i].1, sha8: sha8(i) };
    Some(Record { seq: 1, preferred, slots: [slot(0), slot(1)], attempts: 0 })
}

fn run(rec: Option<Record>, images: [Image; 2], stored: u8, boots: usize) -> (Vec<Boot>, bool) {
    run_v(rec, images, [true; 2], stored, boots)
}

fn run_v(rec: Option<Record>, images: [Image; 2], valid: [bool; 2], stored: u8, boots: usize) -> (Vec<Boot>, bool) {
    run_s(rec, images, valid, stored, boots, V3)
}

fn badge(rec: Option<Record>, valid: [bool; 2], stored: u8, setup: Setup) -> Badge {
    let crash = if stored == 0 {
        [0, 0]
    } else {
        kc::Record { count: stored, ..kc::Record::new(Kind::Panic, 0, 0, 2, 0, None) }.encode()
    };
    let mut flash = Nor::blank();
    if let Some(r) = rec.filter(|_| setup.v3) {
        let (_, bytes) = bw::record_bytes(&r, r.seq.wrapping_sub(1));
        flash.mem[..bytes.len()].copy_from_slice(&bytes);
    }
    Badge { valid, setup, flash, lp13: 0, crash, reset_reason: 1 }
}

fn run_s(
    rec: Option<Record>,
    images: [Image; 2],
    valid: [bool; 2],
    stored: u8,
    boots: usize,
    setup: Setup,
) -> (Vec<Boot>, bool) {
    run_b(&mut badge(rec, valid, stored, setup), images, boots)
}

/// Boots `b` until a boot reaches stable, at most `boots` times.
fn run_b(b: &mut Badge, images: [Image; 2], boots: usize) -> (Vec<Boot>, bool) {
    let mut seen = Vec::new();
    for _ in 0..boots {
        let boot = stage(b);
        seen.push(boot);
        if kernel(b, boot, images[boot.slot as usize]) {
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
    // each RWDT reset is now in the store (#696: the stage counts it), so the count reaches 3 with the jumps and the
    // other slot boots SAFE, as after three recorded early crashes; it was N1 while those resets left no trace
    for image in [Image::DiesEarly, Image::DiesBeforeArm, Image::CrashEarly] {
        let (v, ok) = run(record([State::Good, State::Good], 0), [image, Image::Healthy], 0, 30);
        assert!(ok);
        assert_eq!(slots(&v), [N, N, N, S1], "{image:?}");
    }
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
    const TODAY: Setup = Setup { v3: false, fail_good: false };
    let (v, ok) = run_s(None, [Image::Healthy, Image::CrashLate], [false, true], 0, 16, TODAY);
    assert!(!ok);
    assert!(v.iter().all(|b| b.slot == 1));
    assert_eq!(slots(&v)[..4], [N1, N1, N1, S1]);
    assert!(v[3..].iter().all(|b| b.flags & FLAG_SAFE != 0), "never back to a normal boot with apps");
    // and a kernel whose apps crash it recovers in SAFE
    let (v, ok) = run_s(None, [Image::Healthy, Image::AppsCrash], [false, true], 0, 16, TODAY);
    assert!(ok);
    assert_eq!(slots(&v), [N1, N1, N1, S1]);
}

/// review-681 L4: a GOOD write that fails at the confirm leaves LP_STORE13 as the stage set it (the writer clears the
/// backstop only after the write), so the boot still counts as an unconfirmed jump: a slot that keeps crashing after
/// such a confirm is passed over by its jumps as one that never confirmed, and a healthy one still reaches stable.
#[test]
fn a_failed_good_write_keeps_the_backstop() {
    let fail = Setup { v3: true, fail_good: true };
    // a TRIAL of slot 1: its confirm has a GOOD to write
    let mut b = badge(record([State::Good, State::Trial], 1), [true; 2], 0, fail);
    let boot = stage(&mut b);
    assert_eq!((boot.slot, boot.flags & FLAG_TRIAL), (1, FLAG_TRIAL));
    on_boot(&mut b, &boot.info);
    let set = b.lp13;
    assert_ne!(set, BACKSTOP_CONFIRMED);
    let rec = b.rec();
    confirm(&mut b, boot, false);
    assert_eq!((b.lp13, b.rec()), (set, rec), "neither the record nor LP_STORE13 changed");
    // the same confirm with a working flash: GOOD, then the clear
    b.setup.fail_good = false;
    confirm(&mut b, boot, false);
    assert_eq!(b.lp13, BACKSTOP_CONFIRMED);
    assert_eq!(b.rec().map(|r| (r.slots[1].state, r.preferred)), Some((State::Good, 1)));
    // an already GOOD slot has nothing to write, so a failing flash does not matter: the backstop is cleared
    let mut b = badge(record([State::Good, State::Good], 0), [true; 2], 0, fail);
    let boot = stage(&mut b);
    confirm(&mut b, boot, false);
    assert_eq!(b.lp13, BACKSTOP_CONFIRMED);
    // a TRIAL whose GOOD write fails stays TRIAL: when it crashes after the confirm its attempts run out and the GOOD
    // slot takes over with a fresh count, where a confirmed one would be a GOOD slot going SAFE on its own count
    let (v, ok) =
        run_s(record([State::Good, State::Trial], 1), [Image::Healthy, Image::CrashLate], [true; 2], 0, 30, fail);
    assert!(ok);
    assert_eq!(slots(&v), [N1, N1, N1, N]);
    let (v, _) = run(record([State::Good, State::Trial], 1), [Image::Healthy, Image::CrashLate], 0, 30);
    assert_eq!(slots(&v)[..4], [N1, N1, N1, S1]);
}

/// #685: a looping GOOD slot that is healthy without apps gets the SAFE boot that confirms it, instead of a BAD or
/// EMPTY preferred slot that verifies but dies taking every SAFE boot. (a) every GOOD + preferred write fails;
/// (b) no flash error, the apps crash it before the confirm.
#[test]
fn a_looping_good_slot_gets_its_safe_boot() {
    let fail = Setup { v3: true, fail_good: true };
    for (images, setup) in [
        ([Image::DiesEarly, Image::AppsCrash], fail),
        ([Image::CrashEarly, Image::AppsCrash], fail),
        ([Image::DiesEarly, Image::AppsCrashEarly], V3),
        ([Image::CrashEarly, Image::AppsCrashEarly], V3),
    ] {
        for s0 in [State::Bad, State::Empty] {
            let (v, ok) = run_s(record([s0, State::Good], 0), images, [true; 2], 0, 30, setup);
            assert!(ok, "{images:?} {s0:?} {setup:?}: {:?}", slots(&v));
            assert_eq!(slots(&v), [N1, N1, N1, S1], "{images:?} {s0:?} {setup:?}");
        }
    }
}

/// #681 K2: the slot a crash loop recovered to (count 6: the other slot, FLAG_CRASH, apps running) is made GOOD and
/// preferred at stable, so the next reset boots it and not the slot that crashed.
#[test]
fn stable_after_a_crash_loop_recovery_moves_the_preference() {
    let mut b = badge(record([State::Good, State::Good], 0), [true; 2], 0, V3);
    let images = [Image::CrashLate, Image::Healthy];
    let mut seen = Vec::new();
    loop {
        let boot = stage(&mut b);
        seen.push(boot);
        if kernel(&mut b, boot, images[boot.slot as usize]) {
            break;
        }
        assert!(seen.len() < 20);
    }
    assert_eq!(slots(&seen), [N, N, N, S, S, S, N1]);
    assert_ne!(seen[6].flags & FLAG_CRASH, 0);
    assert_eq!(b.rec().map(|r| (r.preferred, r.slots[1].state)), Some((1, State::Good)));
    // a reset later (any warm reset): slot 1, a normal boot with a fresh count
    b.reset_reason = RST_SW;
    let next = stage(&mut b);
    assert_eq!((next.slot, next.flags & (FLAG_SAFE | FLAG_CRASH), next.count), (1, 0, 0));
}

/// review-685 L1: an inherited LP state with a count that hardly moves (stored 14 or 15 and an RWDT reset: before #696
/// 15 or 16 on every boot while one slot hangs before `ready`; now the stage's RWDT count steps 14/15), even SAFE, and
/// both slots looping. The last row took turns by the
/// count's parity and so stayed on one slot; it now takes turns by the stage's own jumps and the other slot recovers.
#[test]
fn a_frozen_count_does_not_pin_the_last_row() {
    let mut n = 0;
    for stored in [14u8, 15] {
        for hang in [0usize, 1] {
            for jumps in [3u32, 9, 15] {
                for saver in [Image::Healthy, Image::AppsCrash, Image::AppsCrashEarly] {
                    for p in 0..2u8 {
                        let mut images = [saver; 2];
                        images[hang] = Image::DiesEarly;
                        let mut b = badge(record([State::Good, State::Good], p), [true; 2], stored, V3);
                        b.reset_reason = RST_RWDT;
                        b.lp13 = Backstop { trial: 0, jumps: [jumps; 2] }.encode(1);
                        let (v, ok) = run_b(&mut b, images, 8);
                        assert!(ok, "stored {stored} hang {hang} jumps {jumps} {saver:?} p={p}: {:?}", slots(&v));
                        n += 1;
                    }
                }
            }
        }
    }
    assert_eq!(n, 72);
}

/// review-685 L2: a failed GOOD + preferred write at stable keeps the count, so the next reset goes straight to the
/// recovered slot (row 6) instead of three normal and three SAFE crashes on the old preferred one.
#[test]
fn a_failed_write_at_stable_keeps_the_count() {
    let fail = Setup { v3: true, fail_good: true };
    let mut b = badge(record([State::Good, State::Good], 0), [true; 2], 0, fail);
    let images = [Image::CrashLate, Image::Healthy];
    let (v, ok) = run_b(&mut b, images, 20);
    assert!(ok);
    assert_eq!(slots(&v), [N, N, N, S, S, S, N1]);
    assert_eq!(b.rec().map(|r| r.preferred), Some(0), "the write failed");
    assert_eq!(stored_count(b.crash), 6, "the count was kept");
    // the next warm reset: the recovered slot at once, not the old preferred one
    b.reset_reason = RST_SW;
    let next = stage(&mut b);
    assert_eq!((next.slot, next.flags & FLAG_SAFE), (1, 0));
}

/// Every image pair x slot states x preferred x starting count x layout x a failing GOOD write: a stage boot never
/// halts, something always boots, and when any slot's image is healthy at least without apps, a boot reaches stable
/// within 20. No exception remains (#685 closed the looping-slot gap that the failing write exposed).
#[test]
fn every_combination_recovers_when_it_can() {
    // BAD as the writer leaves it: ATTEMPTS (runtime), and SHA (corruption, re-verified: with a valid image that is a
    // healed slot, review-697 L1)
    let states = [
        (State::Good, Reason::None),
        (State::Trial, Reason::None),
        (State::Bad, Reason::Attempts),
        (State::Bad, Reason::Sha),
        (State::Empty, Reason::None),
    ];
    let mut n = 0;
    for i0 in IMAGES {
        for i1 in IMAGES {
            for s0 in states {
                for s1 in states {
                    for p in 0..2u8 {
                        for stored in [0u8, 2, 3, 5, 6, 8, 9, 15] {
                            let setups = [(record_r([s0, s1], p), true), (None, true), (None, false)];
                            for ((rec, v3), fail_good) in setups.into_iter().flat_map(|x| [(x, false), (x, true)]) {
                                for valid in [[true, true], [false, true], [true, false]] {
                                    let setup = Setup { v3, fail_good };
                                    let (v, ok) = run_s(rec, [i0, i1], valid, stored, 20, setup);
                                    let ctx = format!(
                                        "{i0:?}/{i1:?} {s0:?}/{s1:?} p={p} stored={stored} rec={} {setup:?} valid={valid:?}",
                                        rec.is_some()
                                    );
                                    let saveable = [i0, i1].iter().zip(valid).any(|(i, ok)| {
                                        ok && matches!(i, Image::Healthy | Image::AppsCrash | Image::AppsCrashEarly)
                                    });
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
    assert_eq!(n, 8 * 8 * 5 * 5 * 2 * 8 * 3 * 2 * 3);
}

/// Runs the images of `seq` in order on slot 0 (GOOD, no other slot) and returns the count each stage pass used.
fn counts(seq: &[Image]) -> Vec<u32> {
    let mut b = badge(record([State::Good, State::Bad], 0), [true, false], 0, V3);
    let mut v = Vec::new();
    for &image in seq {
        let boot = stage(&mut b);
        assert_eq!(boot.slot, 0);
        kernel(&mut b, boot, image);
        v.push(boot.count);
    }
    v.push(stage(&mut b).count);
    v
}

/// #696: a crash the kernel recorded and the RWDT then ended (core 0 never reached its software reset) counts once;
/// an RWDT reset the boot before recorded nothing for still counts, a hang before `arm` right after a recorded crash
/// included (the stage cleared that crash's mark before the jump).
#[test]
fn a_crash_counts_once_and_an_unrecorded_rwdt_reset_counts() {
    use Image::*;
    // the #692/#693 bench: two crashes, each ended by the RWDT: 1, 2 (was 2, 4)
    assert_eq!(counts(&[CrashLateRwdt, CrashLateRwdt]), [0, 1, 2]);
    assert_eq!(counts(&[CrashLateRwdt, CrashLateRwdt, CrashLateRwdt]), [0, 1, 2, 3], "SAFE after the third");
    // a crash and a software reset, then a hang before arm and the RWDT: 2
    assert_eq!(counts(&[CrashLate, DiesBeforeArm]), [0, 1, 2]);
    // the same after an RWDT-ended crash, whose mark the stage found and cleared
    assert_eq!(counts(&[CrashLateRwdt, DiesBeforeArm, DiesBeforeArm]), [0, 1, 2, 3]);
    // a wedge after arm (review-659-2d M1), alone and after a crash
    assert_eq!(counts(&[DiesEarly, DiesEarly]), [0, 1, 2]);
    assert_eq!(counts(&[CrashEarly, DiesEarly, CrashLateRwdt, DiesBeforeArm]), [0, 1, 2, 3, 4]);
}

/// #696 + #676 review-L1: every write the stage makes changes one word, so a reset between its two register writes
/// (LP_STORE14 first) leaves the old record or the new one, never a torn store the kernel or the stage reads as none.
#[test]
fn the_stages_store_write_is_never_torn() {
    let mut n = 0;
    for kind in [Kind::Stop, Kind::Panic, Kind::Hang] {
        for count in 0..=15u8 {
            for this_boot in [false, true] {
                for rwdt in [false, true] {
                    let w = if count == 0 {
                        [0, 0]
                    } else {
                        let r = kc::Record::new(kind, 1, 0x3800_0005, 3, 0x4FF1_2344, None);
                        kc::Record { count, this_boot, ..r }.encode()
                    };
                    let counted = rwdt && !crashloop::marked(w);
                    let Some(next) = crashloop::store_next(w, counted) else {
                        assert!(!counted && !crashloop::marked(w));
                        continue;
                    };
                    let torn = [w[0], next[1]];
                    assert!(torn == w || torn == next, "{kind:?} {count} {this_boot} {rwdt}: {torn:x?}");
                    let r = kc::Record::decode(next).expect("the stage writes a record kcore reads");
                    assert!(!r.this_boot);
                    if counted {
                        assert_eq!((r.kind, r.core, r.code), (Kind::Hang, 0, kc::CODE_RWDT as u8));
                        let prev = kc::Record::decode(w);
                        assert_eq!(r.count, kc::next_count(prev), "the kernel's count rule");
                    } else {
                        assert_eq!(Some(r), kc::Record::decode(w).map(|p| kc::Record { this_boot: false, ..p }));
                    }
                    n += 1;
                }
            }
        }
    }
    assert!(n > 0);
}

/// boot-core reads the count from the words kcore writes: every record kcore encodes, and every word pair.
#[test]
fn the_stage_reads_the_kernels_count() {
    for kind in [Kind::Stop, Kind::Panic, Kind::Hang] {
        for count in 1..=15u8 {
            for epc in [0, 0x4FF1_2344, u32::MAX] {
                for this_boot in [false, true] {
                    let r = kc::Record { count, epc, this_boot, ..kc::Record::new(kind, 1, 0x3800_0005, 3, epc, None) };
                    assert_eq!(stored_count(r.encode()), count as u32, "the this-boot mark is the kernel's (#693)");
                }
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
    for w in [[0u32, 0], [0xFFFF_FFFF, 0xFFFF_FFFF]] {
        assert!(!crashloop::marked(w));
    }
    assert_eq!(crashloop::SAFE_AT, kc::RESET_BUDGET as u32);
    let _ = select::BACKSTOP_TAG;
}
