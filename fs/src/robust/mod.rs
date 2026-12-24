//! Robustness suite (#835, epic #832): a fault-injecting block device and a backend-agnostic property suite over the
//! [`crate::Backend`] seam, run on FAT now; a LittleFS backend adds one `Kind` impl and an expected-fail table.
//!
//! - `disk`: the fault device (power cut after write N or in the middle of a run, torn sector, read errors, bit flips, reset, runaway guard).
//! - `suite`: the volume facade, the scenarios and the properties.
//! - `fat`: the FAT run and its recorded baseline of expected failures.
//! - `concurrent`: interleaved clients through the real fs server.
//!
//! Sweeps are sampled to keep the gate fast; `LICHEN_FS_FULL_SWEEP=1` sweeps every write and read of every operation.

mod concurrent;
pub(crate) mod disk;
mod fat;
mod hybrid;
mod lfs;
mod lfs_agree;
mod lfs_backend;
mod lfs_big;
mod lfs_count;
mod lfs_mount;
mod lfs_oracle;
mod lfs_runs;
mod lfs_search;
mod lfs_waiting;
mod mount;
mod mutants;
mod never_writes;
mod suite;
