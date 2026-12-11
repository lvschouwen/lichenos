//! The kernel's bootstate writes (#665, #615 boot contract): only the kernel writes bootstate, through the boot-core
//! writer over the SPI1 driver (platform `flash`; it also takes the booted slot from here, so the P4 update, #640, can
//! never arm it). The decisions are boot-core's, host-tested
//! (`bootstate_write::skipped_bad`, `confirm`); this module is the glue.
//!
//! - `on_boot`, right after BootInfo is validated and before PSRAM, the C6 or any app: burns this trial's attempt bit,
//!   then marks the slot the stage skipped BAD when `Reason::marks_bad` says so (never on FLASH or UNCONFIRMED),
//!   bound to that image's claimed sha8, the attempts carried over (the new seq also resets the LP_STORE backstop).
//!   The stage reads a corruption mark (SHA, HEADER, SEGMENT, ERASED) as UNKNOWN and verifies the slot again (#697):
//!   a good rewrite of the same image boots, a still corrupt one is skipped again and its mark needs no new write.
//! - `confirm_good`, for prod once services have been stable for 10 s (`health`): the booted slot GOOD and preferred,
//!   then the LP_STORE13 backstop cleared, UNKNOWN and a foreign layout included (review-615b C3: otherwise 3 warm
//!   resets make the stage pass the slot over). A SAFE boot, a crash-loop boot (FLAG_CRASH, #681) and a degraded boot
//!   (#682 K1: no apps ran, so it proves nothing) write no GOOD and leave the preferred slot alone, but still clear
//!   the backstop (`bootstate_write::confirm`, `Good::Safe`).
//! - `stable_good`, at `STABLE_MS` healthy (#681 K2): a crash-loop boot that ran its apps (FLAG_CRASH, not SAFE, not
//!   degraded: the slot the policy recovered to) is now made GOOD and preferred (`bootstate_write::stable`), so the
//!   next reset boots it and not the slot that crashed.
//!
//! Bootstate is not written without a BootInfo (load-ram) or when its layout_id is not the v3 layout's.
use crate::global::Global;
use crate::platform::hw::{self, flash::Fail, flash::SpiFlash};
use boot_core::bootinfo::BootInfoError;
use boot_core::bootinfo::{self, BootInfo};
use boot_core::bootstate::State;
use boot_core::bootstate_write::{self as bw, WriteError};
use boot_core::layout;

/// The validated BootInfo, set once by `on_boot` on core 0, read by `confirm_good` on core 0.
static BOOTED: Global<Option<BootInfo>> = Global::new(None);

/// What one write step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to write, and why.
    Nothing(&'static str),
    /// The attempt bit is burned: attempts now used.
    Burned(u32),
    /// A new record is written: its seq.
    Wrote(u32),
    /// The write failed; the driver's cause when it was the flash.
    Failed(WriteError, Option<Fail>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnBoot {
    pub trial: Step,
    pub skipped: Step,
}

// By hand: a derived Debug would print the reason with `str`'s Debug, which pulls in the Unicode escape tables.
impl core::fmt::Display for Step {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Step::Nothing(why) => write!(f, "nothing ({why})"),
            Step::Burned(n) => write!(f, "attempt burned, {n} used"),
            Step::Wrote(seq) => write!(f, "wrote seq {seq}"),
            Step::Failed(e, cause) => write!(f, "FAILED {e:?} {cause:?}"),
        }
    }
}

fn failed(e: WriteError, f: &SpiFlash) -> Step {
    Step::Failed(e, if e == WriteError::Flash { f.last } else { None })
}

/// The trial bit, only for the record the stage read (same seq) naming this slot as a TRIAL of this image.
fn burn(f: &mut SpiFlash, info: &BootInfo) -> Step {
    if info.flags & bootinfo::FLAG_TRIAL == 0 {
        return Step::Nothing("not a trial");
    }
    let cur = match bw::read_current(f) {
        Ok(c) => c,
        Err(e) => return failed(e, f),
    };
    let ours = cur.rec.is_some_and(|r| {
        let s = r.slots[(info.slot & 1) as usize];
        r.seq == info.bootstate_seq && s.state == State::Trial && s.sha8[..] == info.sha256[..8]
    });
    if !ours {
        return Step::Failed(WriteError::Stale, None);
    }
    match bw::burn_attempt(f, info.bootstate_seq) {
        Ok(n) => Step::Burned(n),
        Err(e) => failed(e, f),
    }
}

/// BAD for the slot the stage passed over, when its reason marks BAD (`bootstate_write::skipped_bad`).
fn mark_skipped(f: &mut SpiFlash, info: &BootInfo) -> Step {
    let Some(change) = bw::skipped_bad(info) else {
        return Step::Nothing("no skip that marks BAD");
    };
    match bw::update(f, change) {
        Ok(Some(r)) => Step::Wrote(r.seq),
        Ok(None) => Step::Nothing("already BAD"),
        Err(e) => failed(e, f),
    }
}

/// The slot the stage booted (0 = kernel_a, 1 = kernel_b), None without a validated BootInfo (load-ram).
/// Core 0, after `on_boot`.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn booted_slot() -> Option<u8> {
    // SAFETY: written once by `on_boot` on core 0 at boot; read on core 0 afterwards, no reference is live meanwhile.
    unsafe { BOOTED.get() }.as_ref().map(|i| i.slot)
}

/// Right after BootInfo is validated (a1 exact, magic, major, size, CRC), before PSRAM, the C6 or any app.
pub fn on_boot(info: &BootInfo) -> OnBoot {
    // SAFETY: core 0 at boot, before core 1 runs; no other reference to BOOTED is live.
    unsafe { *BOOTED.get() = Some(*info) };
    // The flash driver never lets the updater arm this slot (#640).
    hw::flash::set_booted(info.slot);
    if info.layout_id != layout::LAYOUT_ID {
        let n = Step::Nothing("not the v3 layout");
        return OnBoot { trial: n, skipped: n };
    }
    let Some(mut f) = SpiFlash::take() else {
        let busy = Step::Failed(WriteError::Flash, Some(Fail::Busy));
        return OnBoot { trial: busy, skipped: busy };
    };
    // The trial bit first: the BAD record after it carries this boot's attempt over.
    let trial = burn(&mut f, info);
    let skipped = mark_skipped(&mut f, info);
    OnBoot { trial, skipped }
}

/// What the boot path did with what kmain found in a1, for prod's log line (check builds have the boot.state row).
#[cfg(not(feature = "check"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot {
    /// a1 is not the BootInfo address (load-ram): nothing written.
    NoBootInfo,
    /// a1 is the address but the block is bad: nothing written.
    Invalid(BootInfoError),
    Ran(OnBoot),
}

#[cfg(not(feature = "check"))]
impl core::fmt::Display for Boot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Boot::NoBootInfo => write!(f, "nothing (no BootInfo: load-ram)"),
            Boot::Invalid(e) => write!(f, "nothing (BootInfo invalid: {e:?})"),
            Boot::Ran(w) => write!(f, "trial: {}; skipped slot: {}", w.trial, w.skipped),
        }
    }
}

/// What kmain found in a1, for the degraded-boot gate and the health policy (kcore `gate::Handoff`, host-tested there).
/// check-b has no gate rows (they need check-a's PSRAM).
#[cfg_attr(feature = "check-b", allow(dead_code))]
pub fn handoff(info: &Option<Result<BootInfo, BootInfoError>>) -> lichen_kcore::gate::Handoff {
    use lichen_kcore::gate::Handoff;
    match info {
        None => Handoff::LoadRam,
        Some(Err(_)) => Handoff::Invalid,
        Some(Ok(i)) => Handoff::Stage {
            safe: i.flags & bootinfo::FLAG_SAFE != 0,
            trial: i.flags & bootinfo::FLAG_TRIAL != 0,
            reset_reason: i.reset_reason[0],
        },
    }
}

#[cfg(not(feature = "check"))]
/// `on_boot` for whatever kmain recognised in a1 (prod's entry, before anything else touches the hardware).
pub fn at_boot(info: Option<Result<BootInfo, BootInfoError>>) -> Boot {
    // A stage boot, a bad BootInfo too (review-681 L5: a stage ran and its RWDT is live), or the health bench image:
    // the crash path stores and resets from here on (#659 phase 2).
    match handoff(&info).boot_facts() {
        Some(f) => crate::health::arm(f),
        None if cfg!(feature = "health-bench") => crate::health::arm(crate::health::BootFacts::default()),
        None => {}
    }
    match info {
        None => Boot::NoBootInfo,
        Some(Err(e)) => Boot::Invalid(e),
        Some(Ok(i)) => Boot::Ran(on_boot(&i)),
    }
}

/// The booted slot GOOD (v3 layout), then the LP_STORE13 backstop cleared; no clear after a failed write. A SAFE,
/// FLAG_CRASH or `degraded` boot (#682: no apps ran) writes no GOOD and only clears the backstop
/// (`bootstate_write::confirm`). prod's `health` calls it after 10 s of healthy uptime (#659 phase 2).
#[cfg_attr(any(feature = "check", feature = "health-bench"), allow(dead_code))]
pub fn confirm_good(degraded: bool) -> bw::Confirm {
    // SAFETY: core 0; `on_boot` wrote it before anything that calls this ran.
    let info = unsafe { *BOOTED.get() };
    let mut f = SpiFlash::take();
    bw::confirm_boot(f.as_mut(), info.as_ref(), degraded, hw::backstop::confirm)
}

/// At stable (#681 K2): GOOD + preferred for a crash-loop boot that ran its apps; None when there is nothing to write.
#[cfg_attr(any(feature = "check", feature = "health-bench"), allow(dead_code))]
pub fn stable_good(degraded: bool) -> Option<bw::Good> {
    // SAFETY: core 0; `on_boot` wrote it before anything that calls this ran.
    let info = unsafe { *BOOTED.get() };
    let mut f = SpiFlash::take();
    bw::stable(f.as_mut(), info.as_ref(), degraded)
}

/// The health bench image (#659 phase 2, feature `health-bench`): `confirm_good` against a RAM copy of bootstate A/B,
/// so the bench runs the writer's reads, erase, program and read-back on the badge without a flash write. The copy
/// starts as the real sectors (one read); without a BootInfo (load-ram) a stand-in for the record's preferred slot is
/// confirmed: the slot that is not GOOD yet, so the copy takes a write. The backstop clear is skipped (reported as done): LP_STORE13 stays the stage's.
#[cfg(feature = "health-bench")]
pub mod dry {
    use super::*;
    use boot_core::bootstate_write::FlashWrite;
    use boot_core::flash::{FlashError, FlashRead};
    use lichen_kcore::nor::Nor;

    const LEN: usize = layout::BOOTSTATE.size as usize;
    /// Zeroed: .bss, no image bytes; `confirm_good` loads it from flash first.
    static RAM: Global<[u8; LEN]> = Global::new([0; LEN]);

    struct Sink<'a>(Nor<'a>);
    impl FlashRead for Sink<'_> {
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
            self.0.read(offset, buf).map_err(|_| FlashError)
        }
    }
    impl FlashWrite for Sink<'_> {
        fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError> {
            self.0.erase_sector(offset).map_err(|_| FlashError)
        }
        fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
            self.0.program(offset, data).map_err(|_| FlashError)
        }
    }

    /// What the dry confirm did, and the record the RAM copy holds afterwards.
    pub struct Dry {
        pub confirm: Option<bw::Confirm>,
        pub before: Option<boot_core::bootstate::Record>,
        pub after: Option<boot_core::bootstate::Record>,
        pub stand_in: bool,
    }

    pub fn confirm_good() -> Dry {
        let mut dry = Dry { confirm: None, before: None, after: None, stand_in: false };
        // SAFETY: core 0, called once from `health::poll`; no other reference to RAM exists.
        let ram = unsafe { RAM.get() };
        {
            let Some(mut f) = SpiFlash::take() else { return dry };
            if f.read(layout::BOOTSTATE.offset, ram).is_err() {
                return dry;
            }
        }
        let Some(nor) = Nor::new(layout::BOOTSTATE.offset, ram) else { return dry };
        let mut sink = Sink(nor);
        dry.before = bw::read_current(&mut sink).ok().and_then(|c| c.rec);
        // SAFETY: core 0; `on_boot` wrote it before anything that calls this ran.
        let info = unsafe { *BOOTED.get() }.unwrap_or_else(|| {
            dry.stand_in = true;
            // The slot that is not GOOD yet, so the RAM copy takes a real erase, program and read-back (confirming
            // an already GOOD slot is a no-op that tests nothing).
            let slot = dry.before.map_or(0, |r| {
                let p = r.preferred & 1;
                if r.slots[p as usize].state == State::Good {
                    p ^ 1
                } else {
                    p
                }
            });
            let mut sha256 = [0u8; 32];
            if let Some(r) = dry.before {
                sha256[..8].copy_from_slice(&r.slots[slot as usize].sha8);
            }
            BootInfo { slot, layout_id: layout::LAYOUT_ID, sha256, ..BootInfo::default() }
        });
        // A degraded bench run (`safe`) confirms as prod would: no GOOD.
        let degraded = crate::health::degraded().is_some();
        dry.confirm = Some(bw::confirm_boot(Some(&mut sink), Some(&info), degraded, || true));
        dry.after = bw::read_current(&mut sink).ok().and_then(|c| c.rec);
        dry
    }
}

/// The BootInfo the stage handed over, for the diagnostic console (#660); None under load-ram.
#[cfg(not(feature = "check"))]
pub fn booted() -> Option<BootInfo> {
    // SAFETY: core 0 after `on_boot`; a copy, no reference kept.
    unsafe { *BOOTED.get() }
}
