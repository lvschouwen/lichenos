//! The production C6 manager (#734, N1 of the C6 plan on #642): which C6 image is wanted, whether the C6 runs it, and
//! how it is installed and recovered through the C6's ROM loader. Pure and non-blocking: `Manager` is a step machine
//! the kernel drives with `next(Event) -> Action`. Each action but `Idle` and `Hold` is answered by exactly one event;
//! the kernel carries an action out over as many serve passes as it needs (the ROM jobs are `c6rom::Session`s). The
//! hardware edges are `Edges`, a thin executor of the actions (`drive` runs them to rest, for tests and a blocking
//! caller).
//!
//! # Pairing (plan decision a)
//! Each P4 kernel slot carries its own C6 bundle, so the wanted image is the booted slot's `Plan`: its `fw_id` (the
//! link HELLO build_id), its `link_major` and its parts. A P4 rollback brings its own pair, with no SD or network.
//!
//! # Commit order (plan decision c)
//! The bundle's first C6 flash sector (offset 0, `COMMIT_LEN`) is its own part, the commit part. An install erases it
//! first, writes and MD5s every other part it writes, and writes and MD5s the commit part last. A C6 whose install was
//! cut never boots: the ROM finds no bootloader at 0. This holds without the P4 holding EN, which matters because the
//! C6's EN pull-up boots it at power-on before any P4 code runs.
//!
//! The install record (`record`, two sectors in P4 sysdata, CRC) is written and read back before the session's first
//! ROM action, so before the first erase; it is cleared once every part verified. It also counts the sessions per
//! fw_id across boots.
//!
//! # Release rule
//! The C6 runs its own flash (`Action::Release`) only when (1) nothing was erased this boot and no install record is
//! set, or (2) every part's ROM MD5 matched (or verified after its write) this boot. A set record skips the cheap
//! checks: it goes straight to the ROM MD5s.
//!
//! # Boot check, cheapest first (plan decision d)
//! 1. A link HELLO with the plan's fw_id and link_major: done, no ROM entry.
//! 2. Without a HELLO, the C6's one-line UART ID: the plan's fw_id is done.
//! 3. Otherwise the ROM MD5 of every part. Any mismatch installs the mismatched parts plus the commit part. All parts
//!    matching means the right image is hung: it is released and reported, never reflashed.
//!
//! # Bounds (plan decision e)
//! Per P4 boot one install session of at most `TRIES_PER_BOOT` tries (`FAST_BAUD`, then `ROM_BAUD` from a fresh ROM
//! entry); at most `SESSIONS_PER_FW` sessions per fw_id and `SESSIONS_TOTAL` across fw_ids, both counted across boots
//! since the C6 last verified. Then the C6 is held in its ROM loader (dark, no TX) and reported. A different fw_id
//! restarts only the per-fw_id count, and only while the total is below its bound; `Manager::install` (the
//! `c6 install` command) and a verified install reset both. A runtime C6 reset gets a re-handshake (a HELLO), never a
//! ROM entry or reflash, at most once per `REHANDSHAKE_GAP_MS`.
mod machine;
mod plan;
pub mod record;

pub use machine::{drive, exec, Action, Diag, Edges, Event, Manager, State, Via};
pub use plan::{Plan, PlanError, COMMIT_LEN, MAX_PARTS};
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
mod tests_cut;
