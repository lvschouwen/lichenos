//! The production C6 manager (#734; C6-local A/B since the owner's decision of 2026-12-11): whether the C6 runs the
//! image the booted P4 slot pairs with, from the C6 slot of the same number, and what to do when it does not. Pure and
//! non-blocking: `Manager` is a step machine the kernel drives with `next(Event) -> Action`; each action but `Idle` and
//! `Hold` is answered by exactly one event, carried out over as many serve passes as it needs (the ROM work is
//! `c6rom::Session`s). `Edges` is a thin executor of the actions (`drive` runs them to rest, for tests).
//!
//! # Pairing
//! P4 slot i pairs with C6 slot i. The P4 slot carries a C6 manifest (boot-core `c6man`: fw_id, link major, the stage's
//! and the kernel's length, CRC and MD5), from which the kernel builds the `Target`. No C6 image sits on the P4: full
//! images come from SD or a USB upload (#640), written into the inactive C6 slot before the P4 slot is activated.
//!
//! # Boot check, cheapest first (no ROM entry on a normal boot)
//! 1. A link HELLO with the target's fw_id and major (or the recovery image's fw_id): running.
//! 2. Without a HELLO, the UART ID line: the target (or recovery) fw_id from the target's slot, not from a watchdog
//!    reset: running. A TRIAL selector makes the GOOD record due.
//! 3. Otherwise the ROM: the selector, the MD5 of the stage and of the target's slot. All right: the right image, hung
//!    or crash-looping: released and reported, never rewritten. Otherwise an install session.
//!
//! # Install session (what the manager may write at boot, decision 2026-12-11)
//! - The selector to the target's slot when the slot holds the target (or recovery) image: the flip of a rollback.
//! - Otherwise the recovery image (`Rescue`, the radio-less bundle in the P4's `c6rec`) into the target's slot only,
//!   never the other slot (it may hold the rollback pair's only image), then the selector; the console says the C6 runs
//!   on c6rec, and the full image comes back through #640.
//! - The stage only when its MD5 differs (from the recovery bundle).
//! - Then, at rest on c6rec, the repair from flash or card, once per boot (#938, `machine::auto`): the working pair's own
//!   bundle, matched against the manifest before any erase, through the same `install` the `c6up` words use.
//!
//! Order: stage, kernel, selector last (the sector not in use, so a cut write leaves the old selection). A cut stage
//! or kernel write is caught by the C6 stage's own SHA-256 check (it parks) and by the install record here.
//!
//! The install record (`record`, two sectors in P4 sysdata, CRC) is written and read back before the session's first
//! erase and cleared once everything verified; it counts sessions per fw_id across boots and carries `good_pending`.
//!
//! # Release rule
//! The C6 runs its own flash (`Action::Release`) only when nothing was written this boot and no install record is set,
//! or when stage, slot and selector all verified this boot.
//!
//! # Trial and GOOD (decision 2026-12-11)
//! A selector the manager writes while the P4 boots on trial is TRIAL. The C6's identity, protocol and health are
//! checked before the P4 writes its own bootstate GOOD; then `pair_good` writes the selector's GOOD record in the same
//! boot (a ROM entry). A cut between the two leaves TRIAL (and `good_pending` in the record), and the next boot's
//! `pair_good` finishes it.
//!
//! # Bounds
//! Per P4 boot one session of at most `TRIES_PER_BOOT` tries (`FAST_BAUD`, then `ROM_BAUD` from a fresh ROM entry); at
//! most `SESSIONS_PER_FW` sessions per fw_id and `SESSIONS_TOTAL` across fw_ids, counted across boots since the C6 last
//! verified. Then the C6 is held in its ROM loader (dark, no TX) and reported. A runtime C6 reset gets a re-handshake (a
//! HELLO), never a ROM entry or a write, at most once per `REHANDSHAKE_GAP_MS`.
pub mod feed;
mod machine;
mod plan;
pub mod record;

pub use machine::{
    card_path, drive, exec, Action, Diag, Edges, Event, Ident, Manager, Recovery, RepairSource, Sel, State, Up, Via,
    CARD_PATH_LEN, UPDATE_BUNDLE,
};
pub use plan::{matches, PlanError, Rescue, Target, NO_MANIFEST, SLOT_AT, SLOT_LEN, STAGE_LEN};
pub use record::{Install, Record};

/// Install tries per P4 boot (plan decision e).
pub const TRIES_PER_BOOT: u8 = 2;
/// Install sessions per fw_id across boots before the C6 is held (plan decision e).
pub const SESSIONS_PER_FW: u8 = 3;
/// Install sessions across fw_ids since the C6 last verified (rev-734 L2): a P4 flipping between two slots whose
/// pairs keep failing would reset the per-fw_id count on every flip. Two fw_ids' worth.
pub const SESSIONS_TOTAL: u8 = 2 * SESSIONS_PER_FW;
/// The first try's rate: the ROM's own CHANGE_BAUDRATE at 921600, proven by the #720 write drill.
pub const FAST_BAUD: u32 = 921_600;
/// The ROM loader's rate after reset; the second try stays at it.
pub const ROM_BAUD: u32 = 115_200;
/// The least time between two runtime re-handshakes. A C6 reboot takes about 1.2 s (#636), so a C6 that resets
/// faster than this is resetting in a loop and the P4 should not chase it.
pub const REHANDSHAKE_GAP_MS: u64 = 5_000;

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_auto;
#[cfg(test)]
mod tests_cut;
#[cfg(test)]
mod tests_install;
#[cfg(test)]
mod tests_source;
#[cfg(test)]
mod tests_update;
