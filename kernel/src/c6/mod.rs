//! The C6 coprocessor's side of the kernel (#720): its strap (GPIO13) and EN (GPIO12) lines, UART1 and SDIO slot 1,
//! all owned by core 0. Kernel-internal: no syscall, capability or app path reaches any of it.
//!
//! - **prod:** `boot_release` lets the C6 boot its own flash at power-on (moved here from the display service), and
//!   `prodlink` then talks to it over SDIO (#794): the backlight channel so far.
//! - **`c6-dev`** (a dev kernel image, `kernel-c6-dev.bin`, never the prod image; check.sh keeps its symbols and texts
//!   out of every other image): the C0 commands on the local console (`c6 info|write c6img|status|sdio`, grammar in
//!   `lichen_kcore::c6bench`), driven from core 0's serve loop with a time budget per pass (`bench`). Prod gets no
//!   C6-write command (owner Q1, 2026-12-06).
//!
//! A dev-image limit (rev-720 L4): the hold of a dirty C6 (a write that did not verify) lasts until the P4 resets.
//! After a P4 reset (reboot, RWDT, power) the state starts as running and `boot_release` lets the C6 boot its
//! half-written flash: the screen may stay dark. It is recoverable, because the C6's ROM loader is mask ROM: boot the
//! c6-dev image and run `c6 write c6img` again.
use crate::kcheck;
use crate::platform::hw;
use lichen_kcore::check::Verdict::{Fail, Pass};

/// The C6 manifest this kernel's slot carries (#734): 64 bytes inside the kernel image, so the stage's SHA-256 covers
/// it, or empty for a build made without one.
#[cfg_attr(not(feature = "c6-mgr"), allow(dead_code))]
pub const MANIFEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/c6-manifest.bin"));

#[cfg(feature = "c6-dev")]
mod bench;
#[cfg(feature = "c6-dev")]
mod jobs;
#[cfg(any(feature = "c6-dev", feature = "c6-mgr"))]
mod link;
// The C6 manager (#734, prod): cold code behind one entry (`mgr_poll`), polled from core 0's serve loop.
#[cfg(feature = "c6-mgr")]
mod mgr;
// The full-image install (#734): the dev console's words and the storage jobs' window report reach it here.
#[cfg(feature = "c6-mgr")]
pub(crate) use mgr::cold::window_failed;
// The full-image install's kernel-internal start and result, for the updater (#640): the same install the words start.
#[cfg(feature = "dev-c6up")]
pub(crate) use mgr::cold::word as install_word;
#[cfg(feature = "c6-mgr")]
#[allow(unused_imports)] // the updater (#640) is the prod caller
pub(crate) use mgr::cold::{
    may_install_other as install_may_other, result as install_result, running as install_running, sent as install_sent,
    start as install_start, InstallSource,
};
#[cfg(any(feature = "c6-dev", feature = "c6-link-bench"))]
mod sdio;
// The link's bus over SDMMC slot 1 (#794): prod's link and the link bench share it.
#[cfg(feature = "c6-link")]
pub mod prodlink;
// Cold code by path (#770: the Wi-Fi station's P4 side), reached from prodlink only.
#[cfg(feature = "c6-link")]
pub mod cold;
#[cfg(feature = "dev-bt")]
mod critsec;
#[cfg(any(feature = "c6-link", feature = "c6-link-bench"))]
mod wire;
#[cfg(feature = "c6-dev")]
pub use bench::{console_poll, poll};
// The P4 end of the C6 link over SDIO (#794): its own console and poll, the c6-link-bench image only.
#[cfg(feature = "c6-link-bench")]
mod linkbench;
#[cfg(feature = "c6-link-bench")]
pub use linkbench::{console_poll, poll};

/// A C6 image install runs (the boot's card repair too), for the status LED (#949): resident, set by the cold step.
#[cfg(feature = "c6-mgr")]
static WRITING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "c6-mgr")]
pub(crate) fn writing() -> bool {
    WRITING.load(core::sync::atomic::Ordering::Relaxed)
}

/// Why the C6 does not run its full image (#984), set by the cold step: 0 it does, else `c6mgr::Recovery`.
#[cfg(feature = "c6-mgr")]
static RECOVERY: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// What the system service says of the C6: the link's state, but on the recovery image the link alone says too much.
#[cfg(feature = "c6-link")]
pub(crate) fn status() -> lichen_abi::svc::system::C6<'static> {
    use lichen_abi::svc::system as sys;
    #[cfg(feature = "c6-mgr")]
    {
        use lichen_kcore::c6mgr::Recovery;
        let r = RECOVERY.load(core::sync::atomic::Ordering::Relaxed);
        if r == Recovery::Repairing as u8 {
            return sys::C6 { state: sys::LinkState::Booting, fw: "", resets: 0 };
        }
        if r != 0 {
            let fw = match r {
                r if r == Recovery::Held as u8 => sys::C6_RECOVERY_HELD,
                r if r == Recovery::Spent as u8 => sys::C6_RECOVERY_SPENT,
                _ => sys::C6_RECOVERY,
            };
            return sys::C6 { state: sys::LinkState::Fault, fw, resets: 0 };
        }
    }
    sys::C6 { state: prodlink::state(), fw: "", resets: 0 }
}

// The manager's one cold entry. Defined here, not in `mgr`: the link script sends all of `c6::mgr` to KCOLD, and the
// trampoline must stay resident.
#[cfg(feature = "c6-mgr")]
crate::kcold_fn!(10, __kcold_entry_10, mgr_cold() -> () { mgr::step() });

/// The C6 manager's serve pass (#734). Nothing happens before the cold code is installed (load-ram boots never
/// manage the C6).
#[cfg(feature = "c6-mgr")]
#[inline(never)]
pub fn mgr_poll() {
    let _ = mgr_cold();
}

/// The C6 manager's GOOD gate verdict (`lichen_kcore::c6gate::Gate::code`), published by the cold manager, read by
/// `good_gate`. 0 (Wait) until it comes to rest.
#[cfg(feature = "c6-mgr")]
static GATE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// May the P4 write GOOD, as far as the C6 goes (#734, decision (A)): a trial boot of a slot with a C6 manifest waits
/// for the manager's verdict, bounded by `c6gate::GATE_MS`; any other boot, and any image without the manager, never
/// waits for the C6. Resident and small: health's GOOD path calls it every pass while a GOOD is due.
#[cfg_attr(feature = "health-bench", allow(dead_code))] // its GOOD is a dry run without the gate
pub fn good_gate(now_ms: u64) -> lichen_kcore::c6gate::Gate {
    #[cfg(feature = "c6-mgr")]
    {
        use lichen_kcore::c6gate::{decide, Gate};
        let trial = crate::bootstate::booted().is_some_and(|i| i.flags & boot_core::bootinfo::FLAG_TRIAL != 0);
        let mgr = Gate::from_code(GATE.load(core::sync::atomic::Ordering::Relaxed));
        decide(trial, !MANIFEST.is_empty(), mgr, now_ms)
    }
    #[cfg(not(feature = "c6-mgr"))]
    {
        let _ = now_ms;
        lichen_kcore::c6gate::Gate::Open
    }
}

/// The C6 boots its own flash image, which lights the backlight (GPIO15, 30 %) as its first action, before any P4
/// traffic (display-spec 1c; owner decision (a), 2026-12-03). Its radio services idle until the P4 configures them,
/// which this kernel never does. The same release and rows as the check images.
pub fn boot_release() {
    start();
    let (strap, en) = (hw::c6::strap_level(), hw::c6::en_level());
    kcheck!("c6.strap", if strap { Pass } else { Fail }, "gpio13 level={}", strap as u8);
    kcheck!("c6.en", if en { Pass } else { Fail }, "gpio12 level={}", en as u8);
}

/// Release after a power-on, pulse after any other P4 reset (#818): a C6 left in ROM download mode or stuck by a bench
/// step only comes back through EN. Never waits on the C6 (only a trial pair's GOOD does, through the manager's verdict,
/// `good_gate`); the pulse itself is ~100 ms.
pub fn start() {
    match lichen_kcore::c6boot::start(hw::c6::p4_reset_reason()) {
        lichen_kcore::c6boot::Start::Release => hw::c6::release(),
        lichen_kcore::c6boot::Start::Pulse => hw::c6::reset_pulse(),
    }
}
