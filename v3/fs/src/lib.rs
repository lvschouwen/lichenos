//! The Lichen v3 filesystem service (#630): a capability-scoped FAT12/16/32 volume on a [`BlockDevice`].
//!
//! Apps never see the device. They hold a [`Capability`] (a path prefix plus read/write rights) and every request is
//! checked against it before the filesystem is touched. No hardware here: the SDMMC driver and the kernel wiring
//! implement [`BlockDevice`] and call [`FsService`] (#722 and the integration lane).
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod block;
mod dev;
mod error;
mod mbr;
mod path;
mod service;

pub use block::{BlockDevice, BlockError, SECTOR};
pub use error::FsError;
pub use mbr::{find_fat_partition, Partition};
pub use path::{Prefix, MAX_PATH, NAME_MAX};
pub use service::{Capability, DirEntry, FileHandle, FileKind, FsService, OpenMode, ReadDir, Rights, SeekFrom, Stat};

pub use hadris_fat::embedded::MountToken;

#[cfg(test)]
mod tests;
