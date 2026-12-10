//! Proof that the never-writes harness fails closed: backends that write where they must not are caught.
//! `Wrap<B, MODE>` delegates to a real backend and adds one stray sector write, in the mount (`MOUNT_WRITES`) or in the
//! read path (`READ_WRITES`: readdir and read). The mount mutant must fail every never-writes case; the read mutant
//! every case that gets as far as reading (blank and foreign media never mount, so they cannot reach it).

use super::disk::Disk;
use super::fat::Fat;
use super::suite::{Kind, Result1};
use crate::{
    Backend, BlockDevice, DirEntry, FatBackend, FsError, MountError, MountToken, OpenMode, ReadDir, SeekFrom, Stat,
    SECTOR,
};
use std::collections::BTreeMap;
use std::vec::Vec;

const MOUNT_WRITES: u8 = 0;
const READ_WRITES: u8 = 1;

pub struct Wrap<B, const MODE: u8> {
    inner: B,
    dev: Disk,
}

/// One stray write: sector 1 with a flipped byte, whatever the medium (an implicit "fixup").
fn stray(dev: &mut Disk) {
    let mut s = [0u8; SECTOR];
    let _ = dev.read_sectors(1, &mut s);
    s[0] ^= 0xA5;
    let _ = dev.write_sectors(1, &s);
}

impl<'m, const MODE: u8> Backend<'m, 4> for Wrap<FatBackend<'m, Disk, 4>, MODE> {
    type Dev = Disk;
    type Token = MountToken;
    type File = <FatBackend<'m, Disk, 4> as Backend<'m, 4>>::File;

    fn mount(mut dev: Disk, token: &'m mut MountToken) -> Result<Self, MountError> {
        if MODE == MOUNT_WRITES {
            stray(&mut dev);
        }
        let inner = FatBackend::<Disk, 4>::mount(dev.clone(), token)?;
        Ok(Self { inner, dev })
    }
    fn unmount(self) -> Result<Disk, FsError> {
        self.inner.unmount()
    }
    fn sync(&mut self) -> Result<(), FsError> {
        self.inner.sync()
    }
    fn free_space(&mut self) -> Result<u64, FsError> {
        self.inner.free_space()
    }
    fn stat(&mut self, path: &str) -> Result<Stat, FsError> {
        self.inner.stat(path)
    }
    fn readdir(&mut self, path: &str, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError> {
        if MODE == READ_WRITES {
            stray(&mut self.dev);
        }
        self.inner.readdir(path, cursor, out)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        self.inner.mkdir(path)
    }
    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        self.inner.remove(path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        self.inner.rename(from, to)
    }
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Self::File, FsError> {
        self.inner.open(path, mode)
    }
    fn read(&mut self, file: &Self::File, buf: &mut [u8]) -> Result<usize, FsError> {
        if MODE == READ_WRITES {
            stray(&mut self.dev);
        }
        self.inner.read(file, buf)
    }
    fn write(&mut self, file: &Self::File, data: &[u8]) -> Result<usize, FsError> {
        self.inner.write(file, data)
    }
    fn seek(&mut self, file: &Self::File, to: SeekFrom) -> Result<u64, FsError> {
        self.inner.seek(file, to)
    }
    fn truncate(&mut self, file: &Self::File, len: u64) -> Result<(), FsError> {
        self.inner.truncate(file, len)
    }
    fn close(&mut self, file: Self::File) -> Result<(), FsError> {
        self.inner.close(file)
    }
}

struct MountWrites;
struct ReadWrites;

impl Kind for MountWrites {
    type Tok = MountToken;
    type B<'m> = Wrap<FatBackend<'m, Disk, 4>, MOUNT_WRITES>;
    fn format(disk: Disk) -> Result<(), FsError> {
        Fat::format(disk)
    }
}
impl Kind for ReadWrites {
    type Tok = MountToken;
    type B<'m> = Wrap<FatBackend<'m, Disk, 4>, READ_WRITES>;
    fn format(disk: Disk) -> Result<(), FsError> {
        Fat::format(disk)
    }
}

fn verdicts<K: Kind>() -> BTreeMap<std::string::String, bool> {
    let mut out: Vec<Result1> = Vec::new();
    super::never_writes::run::<K>(&mut out);
    out.into_iter().map(|(n, r)| (n, r.is_err())).collect()
}

#[test]
fn a_mount_that_writes_fails_every_never_writes_case() {
    let v = verdicts::<MountWrites>();
    assert!(v.len() >= 5);
    let passing: Vec<_> = v.iter().filter(|(_, failed)| !**failed).map(|(n, _)| n).collect();
    assert!(passing.is_empty(), "the harness let a writing mount pass: {passing:?}");
}

#[test]
fn a_read_path_that_writes_fails_every_case_that_reaches_it() {
    let v = verdicts::<ReadWrites>();
    for case in ["clean-volume-read-only-ops", "damaged-metadata", "torn-media"] {
        assert_eq!(v.get(&std::format!("never-writes/{case}")), Some(&true), "{case} must catch a writing read path");
    }
    // Blank and foreign media never mount, so the read path is unreachable there.
    for case in ["blank", "foreign"] {
        assert_eq!(v.get(&std::format!("never-writes/{case}")), Some(&false), "{case}");
    }
}
