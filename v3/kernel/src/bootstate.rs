//! The kernel's bootstate writes (#665, #615 boot contract): only the kernel writes bootstate, through the boot-core
//! writer over the SPI1 driver (platform `flash`, bootstate A/B only). The decisions are boot-core's, host-tested
//! (`bootstate_write::skipped_bad`, `confirm`); this module is the glue.
//!
//! - `on_boot`, right after BootInfo is validated and before PSRAM, the C6 or any app: burns this trial's attempt bit,
//!   then marks the slot the stage skipped BAD when `Reason::marks_bad` says so (never on FLASH or UNCONFIRMED),
//!   bound to that image's claimed sha8, the attempts carried over (the new seq also resets the LP_STORE backstop).
//! - `confirm_good`, for prod once services have been stable for 10 s (#659 phase 2 calls it): the booted slot GOOD
//!   and preferred, then the LP_STORE13 backstop cleared, on every boot that is not SAFE, UNKNOWN and a foreign layout
//!   included (review-615b C3: otherwise 3 warm resets make the stage pass the slot over).
//!
//! Bootstate is not written without a BootInfo (load-ram) or when its layout_id is not the v3 layout's.
use crate::global::Global;
use crate::platform::hw::{self, flash::Fail, flash::SpiFlash};
#[cfg(not(feature = "check"))]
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

/// Right after BootInfo is validated (a1 exact, magic, major, size, CRC), before PSRAM, the C6 or any app.
pub fn on_boot(info: &BootInfo) -> OnBoot {
    // SAFETY: core 0 at boot, before core 1 runs; no other reference to BOOTED is live.
    unsafe { *BOOTED.get() = Some(*info) };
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

#[cfg(not(feature = "check"))]
/// `on_boot` for whatever kmain recognised in a1 (prod's entry, before anything else touches the hardware).
pub fn at_boot(info: Option<Result<BootInfo, BootInfoError>>) -> Boot {
    match info {
        None => Boot::NoBootInfo,
        Some(Err(e)) => Boot::Invalid(e),
        Some(Ok(i)) => Boot::Ran(on_boot(&i)),
    }
}

/// The booted slot GOOD (v3 layout), then the LP_STORE13 backstop cleared; nothing on a SAFE boot, no clear after a
/// failed write (`bootstate_write::confirm`). For prod after 10 s stable with services up (#659 phase 2).
// No caller until #659 phase 2 wires prod.
#[allow(dead_code)]
pub fn confirm_good() -> bw::Confirm {
    // SAFETY: core 0; `on_boot` wrote it before anything that calls this ran.
    let info = unsafe { *BOOTED.get() };
    let mut f = SpiFlash::take();
    bw::confirm(f.as_mut(), info.as_ref(), hw::backstop::confirm)
}
