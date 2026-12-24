//! The Lichen v3 filesystem service (#630): a capability-scoped FAT12/16/32 volume on a [`BlockDevice`].
//!
//! Apps never see the device. They hold a [`Capability`] (a path prefix plus read/write rights) and every request is
//! checked against it before the filesystem is touched. No hardware here: the SDMMC driver and the kernel wiring
//! implement [`BlockDevice`] and call [`FsService`] (#722 and the integration lane).
#![no_std]
// One `unsafe`: `server::Server::init_at`, which builds the server in a static (the system process's stack is 4 KB).
#![deny(unsafe_code)]

#[cfg(test)]
extern crate std;

mod backend;
pub mod blkclient;
mod block;
mod check;
mod dev;
mod error;
mod fat;
mod fatcheck;
mod freecount;
mod hybrid;
mod lfs;
mod mbr;
mod path;
mod room;
pub mod server;
mod service;

pub use backend::{Backend, MountError};
pub use block::{BlockDevice, BlockError, Stamp, SECTOR};
pub use check::{check_volume, CheckReport};
pub use error::FsError;
pub use fatcheck::{Inspected, Verdict, Watch, SCRATCH};
pub use mbr::{find_fat_partition, Partition};
pub use path::{Prefix, MAX_PATH, NAME_MAX};
pub use service::{
    Capability, DirEntry, FileHandle, FileKind, FsService, OpenMode, Place, ReadDir, Rights, SeekFrom, Stat, COPY_MAX,
    GAP_MAX,
};

pub use fat::{FatBackend, MountToken};
pub use hybrid::{format_hybrid, format_hybrid_in, HybridBackend, HybridFile, HybridToken, SYS_ROOTS};
pub use lfs::{LfsBackend, LfsToken};
pub use mbr::{find_lfs_partition, LFS_TYPE};

/// The FAT service as the kernel mounts it: [`FsService`] over [`FatBackend`] with `N` open files.
pub type FatService<'m, D, const N: usize = 4> = FsService<'m, FatBackend<'m, D, N>, N>;

/// Makes a fresh FAT volume over the whole of `dev` (no partition table), the engine choosing FAT12/16/32 by size.
/// Destroys what was there: the kernel never calls it on its own (tests, and a later explicit format request).
pub fn format<D: BlockDevice>(dev: D) -> Result<(), FsError> {
    fat::format(dev)
}

/// Makes a fresh LittleFS volume over the whole of `dev` (the system partition). Destroys what was there: never called
/// by a mount, only by an explicit provisioning request (#836) and tests.
pub fn format_lfs<D: BlockDevice>(dev: D) -> Result<(), FsError> {
    lfs::format(dev)
}

#[cfg(test)]
mod robust;
#[cfg(test)]
mod tests;
