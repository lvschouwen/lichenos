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
#[cfg(any(feature = "c6-dev", feature = "c6-link-bench"))]
mod sdio;
// The link's bus over SDMMC slot 1 (#794): prod's link and the link bench share it.
#[cfg(feature = "c6-link")]
pub mod prodlink;
#[cfg(any(feature = "c6-link", feature = "c6-link-bench"))]
mod wire;
#[cfg(feature = "c6-dev")]
pub use bench::{console_poll, poll};
// The P4 end of the C6 link over SDIO (#794): its own console and poll, the c6-link-bench image only.
#[cfg(feature = "c6-link-bench")]
mod linkbench;
#[cfg(feature = "c6-link-bench")]
pub use linkbench::{console_poll, poll};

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
/// step only comes back through EN. Never waits on the C6 (not a GOOD dependency); the pulse itself is ~100 ms.
pub fn start() {
    match lichen_kcore::c6boot::start(hw::c6::p4_reset_reason()) {
        lichen_kcore::c6boot::Start::Release => hw::c6::release(),
        lichen_kcore::c6boot::Start::Pulse => hw::c6::reset_pulse(),
    }
}
