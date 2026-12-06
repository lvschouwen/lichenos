//! Kernel health policy (#659 phase 2), hardware-free: the crash record that survives a system reset, the reset
//! budget, and the watch core 0 runs over both cores' heartbeats (RWDT feed, hang, confirm, stable).
//!
//! The record lives in two LP_SYSTEM store words (LP_STORE12 and LP_STORE14: the ROM and IDF use 0..11 and 15, the
//! stage 13), which survive SW, panic and RWDT system resets and read 0 after a power-on. The kernel's panic record on
//! the console has cause, epc, tval and core; the stored one keeps what fits two words (no tval): its kind, core,
//! cause, stop code, epc and the count of crash resets in a row.
//!
//! Crash loops (#681, owner decision 2026-11-28: recover without USB): the stage already counts a crashed boot before
//! GOOD (the trial bit, the LP_STORE13 backstop). What it cannot see on its own is a kernel that crashes after its 10 s
//! confirm, every boot. So the count here is not cleared by the confirm, only by `STABLE_MS` of healthy uptime (or a
//! power-on), and the stage reads it (boot-core `crashloop`: SAFE from 3, the other slot from 6). On a stage boot every
//! crash therefore resets; nothing halts. The stage also clears these two words before the jump that starts a new run
//! (a trial's first jump, the fallback after a trial ran out), so a trial's crashes never land on the slot after it.
//! Without a stage (load-ram, the health bench) the old budget stands: `RESET_BUDGET` resets, then a halt.
//!
//! One crash, one count (#693): the record carries a this-boot mark (bit 0 of the epc word, always 0 in an epc). The
//! crash that records sets it; any later record before the next boot's `arm` finds it and keeps the store as it is.
//! So a core stopped as a consequence of the other's crash (bench: core 1's code-3 stop, written after core 0's panic
//! and its system reset) neither counts again nor lowers the count. The mark lives in the store, not in RAM, because
//! the RAM once-flag did not stop that second record. The stage clears it before every jump (#696, boot-core
//! `crashloop::store_next`), so a mark the stage finds is the boot before's: an RWDT reset after a recorded crash is
//! that crash's tail and the stage adds nothing, while an RWDT reset without one (a wedge, a hang before `arm`) is
//! counted by the stage in the store. `arm` clears it too, for the boots without a stage (the health bench).
//! The mark is outside the check, so clearing it is one word (LP_STORE14) and a reset mid-write tears nothing (#676
//! review-L1: it used to restart the count at 1).
use crate::trap::Cause;

/// The RWDT's timeout once the kernel owns it (#616 design: prod 5 s).
pub const RWDT_MS: u32 = 5_000;
/// Core 0 feeds at most this often, and only when both heartbeats advanced since the last feed.
pub const FEED_MS: u64 = 250;
/// A feed this late breaks the healthy run (the confirm and stable timers start again at the next feed).
pub const GAP_MS: u64 = 1_000;
/// A heartbeat silent this long is a hang: core 0 records it and resets before the RWDT would (which still backs it).
pub const HANG_MS: u64 = 3_000;
/// Healthy uptime before `bootstate::confirm_good` (#615 boot contract).
pub const CONFIRM_MS: u64 = 10_000;
/// Healthy uptime after which a crash no longer counts toward the budget: the count clears.
pub const STABLE_MS: u64 = 600_000;
/// Crash resets in a row before a boot without a stage halts instead; on a stage boot, the count from which the stage
/// boots SAFE (boot-core `crashloop::SAFE_AT`, the same value: tests/crash_loop.rs).
pub const RESET_BUDGET: u8 = 3;

const TAG: u32 = 0xC7;
const COUNT_MAX: u8 = 15;
const CODE_MAX: u8 = 15;

/// What ended the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `platform::exit` with a stop code (a kernel fault is code 3, mcause/epc from the trap).
    Stop,
    /// The Rust panic handler.
    Panic,
    /// A heartbeat stopped (`Watch`); `core` is the silent one.
    Hang,
}

impl Kind {
    const fn bits(self) -> u32 {
        match self {
            Kind::Stop => 0,
            Kind::Panic => 1,
            Kind::Hang => 2,
        }
    }
    const fn from_bits(b: u32) -> Option<Kind> {
        match b {
            0 => Some(Kind::Stop),
            1 => Some(Kind::Panic),
            2 => Some(Kind::Hang),
            _ => None,
        }
    }
}

/// The stored crash record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub kind: Kind,
    pub core: u8,
    /// mcause, decoded (CLIC layout): the interrupt flag and the code, saturated at 255.
    pub interrupt: bool,
    pub cause: u8,
    /// The stop code, saturated at 15.
    pub code: u8,
    pub epc: u32,
    /// Crash resets in a row, this one included (1..=15, saturating).
    pub count: u8,
    /// Recorded by the current boot (`on_crash`); the stage clears it before the next jump (#696), and `arm`
    /// (`at_arm`) on a boot without a stage.
    pub this_boot: bool,
}

/// Over word 0's high bits and word 1 without its this-boot mark (boot-core `crashloop::check` mirrors it).
fn check(w0_high: u32, w1: u32) -> u32 {
    let epc = w1 & !1;
    let x = w0_high ^ epc ^ (epc >> 16) ^ 0x5A5A;
    (x ^ (x >> 4) ^ (x >> 8) ^ (x >> 12)) & 0xF
}

impl Record {
    /// The record for a crash now: `prev` is what the store held at this boot (its count carries on).
    pub fn new(kind: Kind, core: usize, mcause: u32, code: u32, epc: u32, prev: Option<Record>) -> Record {
        let c: Cause = crate::trap::decode(mcause);
        Record {
            kind,
            core: (core & 1) as u8,
            interrupt: c.interrupt,
            cause: c.code.min(255) as u8,
            code: code.min(CODE_MAX as u32) as u8,
            epc: epc & !1,
            count: next_count(prev),
            this_boot: false,
        }
    }

    /// The two store words: [LP_STORE12, LP_STORE14].
    /// word 0: tag 31..24, count 23..20, kind 19..18, core 17, interrupt 16, cause 15..8, code 7..4, check 3..0.
    /// word 1: epc 31..1, this boot 0 (an epc is at least 2-byte aligned). The check covers word 1 but the mark.
    pub fn encode(&self) -> [u32; 2] {
        let high = TAG << 24
            | (self.count.min(COUNT_MAX) as u32) << 20
            | self.kind.bits() << 18
            | ((self.core & 1) as u32) << 17
            | (self.interrupt as u32) << 16
            | (self.cause as u32) << 8
            | (self.code.min(CODE_MAX) as u32) << 4;
        let w1 = self.epc & !1 | self.this_boot as u32;
        [high | check(high, w1), w1]
    }

    /// None for anything the kernel did not write: a power-on 0, a foreign tag, a bad check, a zero count.
    pub fn decode(w: [u32; 2]) -> Option<Record> {
        let high = w[0] & !0xF;
        if w[0] >> 24 != TAG || w[0] & 0xF != check(high, w[1]) {
            return None;
        }
        let count = ((w[0] >> 20) & 0xF) as u8;
        if count == 0 {
            return None;
        }
        Some(Record {
            kind: Kind::from_bits((w[0] >> 18) & 3)?,
            core: ((w[0] >> 17) & 1) as u8,
            interrupt: (w[0] >> 16) & 1 != 0,
            cause: (w[0] >> 8) as u8,
            code: ((w[0] >> 4) & 0xF) as u8,
            epc: w[1] & !1,
            count,
            this_boot: w[1] & 1 != 0,
        })
    }
}

/// A crash now, against the store words `stored`: the record to log, and the words to write, or None to keep the
/// store because this boot's crash is already in it (#693: only that first record counts; a later one, the other core
/// stopping after it, would count the same crash twice or, from 15, write the lower 14 over it).
pub fn on_crash(
    stored: [u32; 2],
    kind: Kind,
    core: usize,
    mcause: u32,
    code: u32,
    epc: u32,
) -> (Record, Option<[u32; 2]>) {
    let prev = Record::decode(stored);
    let r = Record::new(kind, core, mcause, code, epc, prev);
    match prev {
        Some(p) if p.this_boot => (Record { count: p.count, this_boot: true, ..r }, None),
        _ => {
            let r = Record { this_boot: true, ..r };
            (r, Some(r.encode()))
        }
    }
}

/// An armed boot's start (core 0, before core 1 runs): the words that clear the previous boot's this-boot mark, so
/// this boot's own first crash counts; None when there is nothing to change (a stage boot: the stage cleared it).
/// Only word 1 changes.
pub fn at_arm(stored: [u32; 2]) -> Option<[u32; 2]> {
    Record::decode(stored).filter(|r| r.this_boot).map(|r| Record { this_boot: false, ..r }.encode())
}

/// The count a new crash gets: one more than the stored run, 1 without one. Once full (15) it steps back to 14 and up
/// again, so the count stays in the stage's last crash-loop row (boot-core `crashloop`, which takes turns by its own
/// LP_STORE13 jumps since review-685 L1).
pub fn next_count(prev: Option<Record>) -> u8 {
    prev.map_or(1, |r| if r.count >= COUNT_MAX { COUNT_MAX - 1 } else { r.count + 1 })
}

/// When the `crash-test-late` bench image (#681) panics, from the confirm at `now`: while the stored count is below
/// `LATE_FROM_COUNT` it crashes early (`early_ms` on, before stable, so the count grows): `Some(time)`. From there it
/// is late: `None` here, and the panic is armed by the watch's own stable step (`crash_test_late_after_stable`), so
/// `stable()` has cleared the count first and the next crash starts a new run at 1 even when a late feed restarted
/// the healthy run (681late L1: a fixed confirm + 600 s fell before a moved stable).
/// From a stored count below `LATE_FROM_COUNT` the count stays below the SAFE row (3). A boot that starts at 2 or
/// more (an inherited count, 3 and up included: that boot is SAFE already) is late at once, so its count only goes
/// back to 1 (681late L2).
pub const LATE_FROM_COUNT: u8 = 2;
pub const LATE_SLACK_MS: u64 = 10_000;
pub fn crash_test_late_at(count: u8, now: u64, early_ms: u64) -> Option<u64> {
    (count < LATE_FROM_COUNT).then_some(now + early_ms)
}

/// The late panic's time, from the watch's stable step at `now`.
pub fn crash_test_late_after_stable(now: u64) -> u64 {
    now + LATE_SLACK_MS
}

/// May this crash reset the badge, or has the run of crash resets used the budget up (halt)?
pub fn may_reset(count: u8) -> bool {
    count <= RESET_BUDGET
}

/// Stop code of the Hang record the stage writes for an RWDT reset the store has not counted (#696; boot-core
/// `crashloop::store_next`).
pub const CODE_RWDT: u32 = 7;

impl Record {
    /// The stage's record of an RWDT reset (`CODE_RWDT`): it keeps the previous record's epc word (one-word write), so
    /// its core and epc say nothing about this hang (review-696 L1). The kernel's own hang records use code 6.
    pub fn by_stage(&self) -> bool {
        self.kind == Kind::Hang && self.code == CODE_RWDT as u8
    }

    /// The kind as the status screen names it (gfx `status`): "rwdt" for the stage's record, whose core and epc the
    /// screen then leaves out (review-696-d2 L1).
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            _ if self.by_stage() => "rwdt",
            Kind::Stop => "stop",
            Kind::Panic => "panic",
            Kind::Hang => "hang",
        }
    }
}

/// What the stage made of the RWDT reset before this boot, from the record it left (review-696 L2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RwdtCase {
    /// No record left: the stage started a new run (it cleared the store).
    NewRun,
    /// The stage's hang record: the boot before recorded nothing, the reset counted one.
    Counted,
    /// A kernel record: the boot before recorded its crash (its mark), the reset was that crash's tail, +0.
    Tail,
}

/// The case for the record found at `ready`. A mark is only ever set by a kernel record (never `by_stage`), and a
/// counted reset always leaves the stage's record, so the record alone tells them apart.
pub fn rwdt_case(last: Option<Record>) -> RwdtCase {
    match last {
        None => RwdtCase::NewRun,
        Some(r) if r.by_stage() => RwdtCase::Counted,
        Some(_) => RwdtCase::Tail,
    }
}

/// ROM reset reasons (esp_rom esp32p4 rom/rtc.h) that are the RWDT's: HP_SYS_LP_WDT_RESET (stage 0 RESET_SYSTEM, the
/// kernel's setting), HP_CORE_LP_WDT_RESET and CHIP_LP_WDT_RESET.
pub const RWDT_RESETS: [u32; 3] = [9, 13, 16];

/// After a crash record: reset the badge, or halt (RWDT off, park).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Reset,
    Halt,
}

/// What the boot handed the kernel, as the health policy needs it. The default is the load-ram dev path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BootFacts {
    /// A stage boot: the BootInfo was accepted.
    pub stage: bool,
    /// The stage booted a TRIAL (BootInfo FLAG_TRIAL).
    pub trial: bool,
    /// Core 0's raw ROM reset reason from the BootInfo (0 without one).
    pub reset_reason: u32,
}

impl BootFacts {
    /// `bootstate::confirm_good` only on a stage boot: without a BootInfo it writes nothing but would still clear the
    /// stage's LP_STORE13 backstop (review-659-2d M3), which a load-ram run must leave alone.
    pub fn confirms(&self) -> bool {
        self.stage
    }

    /// Reset or halt for a crash whose run count is `count`. A stage boot always resets (#681): the stage reads the
    /// count and boots SAFE, then the other slot, so a halt here would only stop that recovery. A TRIAL boot is a
    /// stage boot (review-659-2d M2). Without a stage, the budget: `RESET_BUDGET` resets, then a halt.
    pub fn after_crash(&self, count: u8) -> Action {
        if self.stage || self.trial || may_reset(count) {
            Action::Reset
        } else {
            Action::Halt
        }
    }

    /// A stage boot caused by the RWDT. The stage has counted it as a hang unless the boot before recorded its crash
    /// (review-659-2d M1, #696): the kernel only reports it.
    pub fn counts_rwdt_reset(&self) -> bool {
        self.stage && RWDT_RESETS.contains(&self.reset_reason)
    }
}

/// What one `Watch::step` asks core 0 to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Step {
    /// Feed the RWDT now.
    pub feed: bool,
    /// Healthy for `CONFIRM_MS`: confirm the boot (once).
    pub confirm: bool,
    /// Healthy for `STABLE_MS`: clear the crash count (once).
    pub stable: bool,
    /// This core's heartbeat has been silent for `HANG_MS` (reported once).
    pub hang: Option<usize>,
}

/// Core 0's watch over both cores' heartbeats (free-running counters, compared for change only, so they may wrap).
/// Times are milliseconds on one monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct Watch {
    last_feed: u64,
    at_feed: [u32; 2],
    last: [u32; 2],
    seen: [u64; 2],
    /// Start of the current healthy run; None after a late feed until the next one.
    run: Option<u64>,
    confirmed: bool,
    stable: bool,
    hung: bool,
    /// The cores whose heartbeat counts (`gate::beating`): a degraded boot's core 1 has no tick and never beats.
    watched: [bool; 2],
}

impl Watch {
    /// The watch from `now` with the heartbeats as they are: both count as just seen.
    pub fn new(now: u64, beats: [u32; 2]) -> Watch {
        Watch::cores(now, beats, [true; 2])
    }

    /// As `new`, watching only the cores in `watched` (#682: a degraded boot starts no apps, so core 1 never beats).
    pub fn cores(now: u64, beats: [u32; 2], watched: [bool; 2]) -> Watch {
        Watch {
            last_feed: now,
            at_feed: beats,
            last: beats,
            seen: [now; 2],
            run: Some(now),
            confirmed: false,
            stable: false,
            hung: false,
            watched,
        }
    }

    pub fn step(&mut self, now: u64, beats: [u32; 2]) -> Step {
        let mut s = Step::default();
        for (i, &b) in beats.iter().enumerate() {
            if b != self.last[i] {
                self.last[i] = b;
                self.seen[i] = now;
            }
        }
        if let Some(h) = (0..2).find(|&i| self.watched[i] && now.saturating_sub(self.seen[i]) >= HANG_MS) {
            self.run = None;
            if !self.hung {
                self.hung = true;
                s.hang = Some(h);
            }
            return s;
        }
        let since = now.saturating_sub(self.last_feed);
        if since >= FEED_MS && (0..2).all(|i| !self.watched[i] || beats[i] != self.at_feed[i]) {
            if since >= GAP_MS {
                self.run = None;
            }
            s.feed = true;
            self.last_feed = now;
            self.at_feed = beats;
            self.run.get_or_insert(now);
        } else if since >= GAP_MS {
            self.run = None;
        }
        if let Some(start) = self.run {
            let up = now.saturating_sub(start);
            if !self.confirmed && up >= CONFIRM_MS {
                self.confirmed = true;
                s.confirm = true;
            }
            if !self.stable && up >= STABLE_MS {
                self.stable = true;
                s.stable = true;
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;

    fn rec(kind: Kind, count: u8) -> Record {
        Record { kind, core: 1, interrupt: false, cause: 5, code: 3, epc: 0x4FF1_2344, count, this_boot: false }
    }

    #[test]
    fn a_record_round_trips() {
        for kind in [Kind::Stop, Kind::Panic, Kind::Hang] {
            for count in 1..=15 {
                for this_boot in [false, true] {
                    let r = Record { this_boot, ..rec(kind, count) };
                    assert_eq!(Record::decode(r.encode()), Some(r));
                }
            }
        }
    }

    #[test]
    fn power_on_and_foreign_values_are_no_record() {
        assert_eq!(Record::decode([0, 0]), None, "power-on");
        assert_eq!(Record::decode([0xFFFF_FFFF, 0xFFFF_FFFF]), None);
        let mut w = rec(Kind::Panic, 2).encode();
        w[1] ^= 4; // epc changed: the check no longer matches
        assert_eq!(Record::decode(w), None);
        let w = rec(Kind::Panic, 2).encode();
        assert_eq!(Record::decode([w[0] & 0x00FF_FFFF | 0x4C << 24, w[1]]), None, "the stage's backstop tag");
    }

    #[test]
    fn new_decodes_mcause_and_carries_the_count() {
        // CLIC mcause of a load fault from M: mpp 3 and mpie set above the code
        let r = Record::new(Kind::Stop, 0, 0x3800_0005, 3, 0x4FF1_0000, None);
        assert_eq!((r.interrupt, r.cause, r.code, r.count, r.core), (false, 5, 3, 1, 0));
        let r2 = Record::new(Kind::Panic, 1, 0x8000_0007, 99, 0, Some(r));
        assert_eq!((r2.interrupt, r2.cause, r2.code, r2.count, r2.core), (true, 7, 15, 2, 1));
        assert_eq!(Record::new(Kind::Stop, 0, 0xFFF, 0, 0, None).cause, 255, "saturates");
    }

    /// What the store holds after `on_crash` (written or kept).
    fn crash(store: &mut [u32; 2], kind: Kind, core: usize, code: u32) -> Record {
        let (r, w) = on_crash(*store, kind, core, 0x3800_0001, code, 0x4FF0_1236);
        if let Some(w) = w {
            *store = w;
        }
        assert_eq!(Record::decode(*store).map(|s| s.count), Some(r.count), "the logged count is the stored one");
        r
    }

    /// The next boot: `arm` clears the mark.
    fn boot(store: &mut [u32; 2]) {
        if let Some(w) = at_arm(*store) {
            *store = w;
        }
    }

    #[test]
    fn a_panic_and_the_other_cores_stop_count_once() {
        // #693 bench: core 0 panics, core 1 then stops with code 3; the store went 0, 2, 4, ...
        let mut store = [0, 0];
        for n in 1..=5u8 {
            boot(&mut store);
            assert_eq!(crash(&mut store, Kind::Panic, 0, 2).count, n);
            let before = store;
            assert_eq!(crash(&mut store, Kind::Stop, 1, 3).count, n, "the follow-up stop keeps the count");
            assert_eq!(store, before, "and the record");
            let r = Record::decode(store).unwrap();
            assert_eq!((r.kind, r.core, r.this_boot), (Kind::Panic, 0, true), "the first crash's record");
        }
    }

    #[test]
    fn a_lower_count_arriving_last_never_lowers_the_store() {
        // #693 bench: core 0 stored 15, core 1 then 14 (the full count's step back), and the store stuck at 14
        let mut store = rec(Kind::Panic, 14).encode();
        boot(&mut store);
        assert_eq!(crash(&mut store, Kind::Stop, 0, 5).count, 15);
        crash(&mut store, Kind::Stop, 1, 3);
        assert_eq!(Record::decode(store).unwrap().count, 15, "not 14");
        // the full count still takes turns 15, 14, 15 across boots (one crash each)
        let mut counts = std::vec::Vec::new();
        for _ in 0..3 {
            boot(&mut store);
            counts.push(crash(&mut store, Kind::Panic, 0, 2).count);
            crash(&mut store, Kind::Stop, 1, 3);
        }
        assert_eq!(counts, [14, 15, 14]);
    }

    #[test]
    fn the_mark_is_outside_the_check() {
        // #676 review-L1: clearing the mark is one word, so a reset between the two writes leaves a valid record
        let marked = Record { this_boot: true, ..rec(Kind::Panic, 5) };
        let w = marked.encode();
        assert_eq!(w[0], rec(Kind::Panic, 5).encode()[0], "word 0 does not depend on the mark");
        assert_eq!(Record::decode([w[0], w[1] & !1]), Some(rec(Kind::Panic, 5)), "the torn store is the cleared one");
    }

    #[test]
    fn arm_clears_only_the_mark() {
        assert_eq!(at_arm([0, 0]), None, "power-on");
        let unmarked = rec(Kind::Hang, 4).encode();
        assert_eq!(at_arm(unmarked), None);
        let marked = Record { this_boot: true, ..rec(Kind::Hang, 4) }.encode();
        assert_eq!(at_arm(marked), Some(unmarked));
        // an epc is never odd; a stray bit 0 is not kept in it
        assert_eq!(Record::new(Kind::Stop, 0, 0, 3, 0x4FF0_0003, None).epc, 0x4FF0_0002);
    }

    #[test]
    fn the_budget_resets_three_times_then_halts() {
        let mut prev = None;
        let mut resets = 0;
        for _ in 0..10 {
            let r = Record::new(Kind::Panic, 0, 0, 2, 0, prev);
            if !may_reset(r.count) {
                break;
            }
            resets += 1;
            prev = Record::decode(r.encode());
        }
        assert_eq!(resets, RESET_BUDGET);
        assert_eq!(next_count(Some(rec(Kind::Stop, 14))), 15);
        assert_eq!(next_count(Some(rec(Kind::Stop, 15))), 14, "full: steps between 14 and 15 (#681)");
    }

    #[test]
    fn a_load_ram_boot_never_confirms() {
        // review-659-2d M3: confirming without a BootInfo cleared the stage's LP_STORE13 backstop
        assert!(!BootFacts::default().confirms());
        assert!(BootFacts { stage: true, ..BootFacts::default() }.confirms());
    }

    #[test]
    fn a_trial_boot_resets_past_the_budget() {
        // review-659-2d M2: halting a trial would keep the stage from falling back to the GOOD slot
        let trial = BootFacts { stage: true, trial: true, reset_reason: 3 };
        assert_eq!(trial.after_crash(RESET_BUDGET + 1), Action::Reset);
        assert_eq!(trial.after_crash(15), Action::Reset);
        // #681: a stage boot never halts, the stage's crash-loop policy takes over; without a stage the budget stands
        let good = BootFacts { trial: false, ..trial };
        for c in 1..=15 {
            assert_eq!(good.after_crash(c), Action::Reset, "{c}");
        }
        let bench = BootFacts::default();
        assert_eq!(bench.after_crash(RESET_BUDGET), Action::Reset);
        assert_eq!(bench.after_crash(RESET_BUDGET + 1), Action::Halt);
    }

    #[test]
    fn an_rwdt_reset_is_reported_on_a_stage_boot_only() {
        // review-659-2d M1: the RWDT resets the badge without a record; the stage counts it (#696)
        let stage = |r| BootFacts { stage: true, trial: false, reset_reason: r };
        for r in RWDT_RESETS {
            assert!(stage(r).counts_rwdt_reset(), "{r}");
            assert!(!BootFacts { reset_reason: r, ..BootFacts::default() }.counts_rwdt_reset(), "load-ram {r}");
        }
        for r in [0, 1, 3, 7, 18] {
            assert!(!stage(r).counts_rwdt_reset(), "{r}");
        }
        // RWDT boots in a row keep counting and keep resetting (#681: the stage acts on the count)
        let mut prev = None;
        let mut counts = std::vec::Vec::new();
        for _ in 0..4 {
            let r = Record::new(Kind::Hang, 0, 0, CODE_RWDT, 0, prev);
            assert_eq!(stage(9).after_crash(r.count), Action::Reset);
            counts.push(r.count);
            prev = Some(r);
        }
        assert_eq!(counts, [1, 2, 3, 4]);
    }

    #[test]
    fn the_rwdt_case_is_read_from_the_record() {
        // review-696 L1/L2: the stage's hang record (code 7) against the kernel's records (its hang is code 6)
        let stage = Record { core: 0, code: CODE_RWDT as u8, ..rec(Kind::Hang, 3) };
        assert!(stage.by_stage());
        assert_eq!(rwdt_case(Some(stage)), RwdtCase::Counted);
        for (kind, code) in [(Kind::Hang, 6u8), (Kind::Panic, 2), (Kind::Stop, 3), (Kind::Stop, 7)] {
            let r = Record { code, ..rec(kind, 3) };
            assert!(!r.by_stage(), "{kind:?} {code}");
            assert_eq!(rwdt_case(Some(r)), RwdtCase::Tail);
        }
        assert_eq!(rwdt_case(None), RwdtCase::NewRun);
        // the status screen's name (gfx tests/status.rs pins the "rwdt" line)
        assert_eq!(stage.kind_name(), "rwdt");
        let names = [Kind::Stop, Kind::Panic, Kind::Hang].map(|k| Record { code: 6, ..rec(k, 1) }.kind_name());
        assert_eq!(names, ["stop", "panic", "hang"]);
    }

    fn beats_at(t: u64) -> [u32; 2] {
        [t as u32, (t / 2) as u32]
    }

    #[test]
    fn crash_test_late_is_early_below_two_and_after_stable_from_two() {
        for count in 0..=15u8 {
            let at = crash_test_late_at(count, CONFIRM_MS, 5_000);
            assert_eq!(at, (count < LATE_FROM_COUNT).then_some(CONFIRM_MS + 5_000), "count {count}");
        }
        // 681late L1: the late panic follows the watch's stable step, also when a late feed moved it
        for gap in [false, true] {
            let mut w = Watch::new(0, [0, 0]);
            let mut late_at = None;
            for t in 1..=STABLE_MS + 120_000 {
                // both beats pause 100 s..102 s: the healthy run restarts at 102 s, stable moves with it
                let b = if gap && (100_000..102_000).contains(&t) { beats_at(100_000) } else { beats_at(t) };
                if w.step(t, b).stable {
                    assert_eq!(t, if gap { 102_000 + STABLE_MS } else { STABLE_MS });
                    late_at = Some(crash_test_late_after_stable(t));
                }
            }
            assert!(late_at.is_some_and(|at| at > STABLE_MS + if gap { 102_000 } else { 0 }), "gap {gap}");
        }
    }

    #[test]
    fn crash_test_late_never_raises_a_count() {
        // 681late L2: from below 2 the count stays below SAFE; from any inherited count (3 and up too) a late crash
        // after stable's clear starts again at 1
        for start in 0..=15u8 {
            let mut store = if start == 0 { [0, 0] } else { rec(Kind::Panic, start).encode() };
            for _ in 0..6 {
                boot(&mut store);
                let count = Record::decode(store).map_or(0, |r| r.count);
                if crash_test_late_at(count, CONFIRM_MS, 5_000).is_none() {
                    store = [0, 0]; // stable() before the late panic
                }
                let r = crash(&mut store, Kind::Panic, 0, 2);
                assert!(r.count <= start.max(LATE_FROM_COUNT), "start {start}: {}", r.count);
                if start < LATE_FROM_COUNT {
                    assert!(r.count < RESET_BUDGET, "start {start}");
                }
            }
        }
    }

    #[test]
    fn feeds_only_while_both_beat_and_confirms_once_after_ten_seconds() {
        let mut w = Watch::new(0, [0, 0]);
        let (mut feeds, mut confirms, mut first_confirm) = (0, 0, None);
        for t in 1..=20_000u64 {
            let s = w.step(t, beats_at(t));
            assert_eq!(s.hang, None);
            feeds += s.feed as u32;
            if s.confirm {
                confirms += 1;
                first_confirm.get_or_insert(t);
            }
        }
        assert_eq!(feeds, 80, "every 250 ms");
        assert_eq!((confirms, first_confirm), (1, Some(CONFIRM_MS)));
    }

    #[test]
    fn a_stalled_core_stops_the_feed_then_is_a_hang() {
        let mut w = Watch::new(0, [0, 0]);
        let mut last_feed = 0;
        let mut hang = None;
        for t in 1..=5_000u64 {
            // core 1 stops at 1 s; core 0 keeps beating
            let s = w.step(t, [t as u32, t.min(1_000) as u32]);
            if s.feed {
                last_feed = t;
            }
            if let Some(h) = s.hang {
                assert!(hang.is_none(), "reported once");
                hang = Some((h, t));
            }
            assert!(!s.confirm);
        }
        assert_eq!(last_feed, 1_000, "no feed once core 1 is silent");
        assert_eq!(hang, Some((1, 1_000 + HANG_MS)));
    }

    #[test]
    fn a_degraded_boot_watches_core_0_only() {
        // #682: no apps, so core 1 never beats; the boot still feeds, confirms and reaches stable, never a hang
        let mut w = Watch::cores(0, [0, 0], crate::gate::beating(Some(crate::gate::Degraded::Safe)));
        let (mut feeds, mut confirm, mut stable) = (0, None, None);
        for t in (5..=STABLE_MS + 10).step_by(5) {
            let s = w.step(t, [t as u32, 0]);
            assert_eq!(s.hang, None, "{t}");
            feeds += s.feed as u32;
            if s.confirm {
                confirm = Some(t);
            }
            if s.stable {
                stable = Some(t);
            }
        }
        assert!(feeds > 0);
        assert_eq!((confirm, stable), (Some(CONFIRM_MS), Some(STABLE_MS)));
        // core 0 silent is still a hang
        let mut w = Watch::cores(0, [0, 0], [true, false]);
        let hang = (1..=5_000u64).find_map(|t| w.step(t, [t.min(1_000) as u32, 0]).hang.map(|h| (h, t)));
        assert_eq!(hang, Some((0, 1_000 + HANG_MS)));
    }

    #[test]
    fn a_late_feed_restarts_the_confirm_timer() {
        let mut w = Watch::new(0, [0, 0]);
        let mut confirm = None;
        for t in 1..=30_000u64 {
            // both beats pause 6 s..8 s (2 s: late feed, no hang)
            let b = if (6_000..8_000).contains(&t) { beats_at(6_000) } else { beats_at(t) };
            let s = w.step(t, b);
            assert_eq!(s.hang, None);
            if s.confirm {
                confirm = Some(t);
            }
        }
        assert_eq!(confirm, Some(8_000 + CONFIRM_MS), "the run restarts at the first feed after the gap");
    }

    #[test]
    fn stable_after_ten_minutes_once() {
        let mut w = Watch::new(0, [0, 0]);
        let mut stable = std::vec::Vec::new();
        for t in (10..=700_000u64).step_by(10) {
            if w.step(t, beats_at(t)).stable {
                stable.push(t);
            }
        }
        assert_eq!(stable, [STABLE_MS]);
    }

    proptest! {
        #[test]
        fn decode_never_panics_and_round_trips_what_it_accepts(a in any::<u32>(), b in any::<u32>()) {
            if let Some(r) = Record::decode([a, b]) {
                prop_assert_eq!(r.encode(), [a, b]);
            }
        }

        #[test]
        fn no_feed_without_both_beats(steps in proptest::collection::vec((1u64..400, any::<bool>(), any::<bool>()), 1..200)) {
            let mut w = Watch::new(0, [0, 0]);
            let (mut t, mut b) = (0u64, [0u32, 0u32]);
            let mut at_feed = b;
            for (dt, a0, a1) in steps {
                t += dt;
                b[0] = b[0].wrapping_add(a0 as u32);
                b[1] = b[1].wrapping_add(a1 as u32);
                if w.step(t, b).feed {
                    prop_assert!(b[0] != at_feed[0] && b[1] != at_feed[1]);
                    at_feed = b;
                }
            }
        }
    }
}
