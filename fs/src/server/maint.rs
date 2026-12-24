//! Maintenance of the volume (#836): explicit provisioning, the read-only check, and data ingress (a staged file put
//! into the volume). Only for a kernel-attested system peer (the fs protocol's PROVISION and CHECK) or for the kernel's
//! own storage job (`blk` JOB); never the side effect of a mount or of a failed request.
//!
//! - **Provision** destroys the card, so the caller names the state it expects to destroy (`blank`, `foreign`,
//!   `corrupt` or `ok`): a card that is something else answers EBUSY and is not touched. A card too small for the layout
//!   or write protected is refused before a byte is written, and a device that failed during the mount is never
//!   formatted.
//! - **Put** never leaves a half file under the final name: the data goes to `<path>.new`, is flushed, renamed over the
//!   old file (atomic on the LittleFS volume; FAT removes the old file first), and read back.
use super::{errno, CardState, Medium, Peer, Policy, Server, VolumeState};
use crate::path::MAX_PATH;
use crate::{Backend, Capability, CheckReport, FsError, FsService, OpenMode, Rights, SeekFrom};
use lichen_abi::err;
use lichen_abi::svc::fs::{Checked, Reply, Request, Volume};

impl From<Volume> for VolumeState {
    fn from(v: Volume) -> Self {
        match v {
            Volume::Blank => Self::Blank,
            Volume::Foreign => Self::Foreign,
            Volume::Corrupt => Self::Corrupt,
            Volume::Ok => Self::Ok,
            Volume::Failed => Self::Failed,
        }
    }
}

impl VolumeState {
    /// The wire's name for it; None for a state with no card to describe.
    pub const fn wire(self) -> Option<Volume> {
        match self {
            Self::Blank => Some(Volume::Blank),
            Self::Foreign => Some(Volume::Foreign),
            Self::Corrupt => Some(Volume::Corrupt),
            Self::Ok => Some(Volume::Ok),
            Self::Failed => Some(Volume::Failed),
            Self::NoCard | Self::Unmounted => None,
        }
    }
}

/// How a card is split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardLayout {
    /// Sectors of the LittleFS system partition.
    pub sys_sectors: u64,
    /// Cards with fewer sectors than this are refused.
    pub min_sectors: u64,
}

/// The card's layout (owner 2026-12-10, #836): a 1 GiB system partition after the 1 MiB gap, FAT bulk on the rest, which
/// must be 1 GiB at least.
pub const CARD_LAYOUT: CardLayout = CardLayout { sys_sectors: 1 << 21, min_sectors: 2048 + (2 << 21) };

/// Where a put's data comes from: `(offset, buf)`, answering the bytes written into `buf`.
pub type Source<'a> = dyn FnMut(u64, &mut [u8]) -> Result<usize, isize> + 'a;

/// Where a load's data goes: `(offset, bytes)`.
pub type Sink<'a> = dyn FnMut(u32, &[u8]) -> Result<(), isize> + 'a;

/// What a put or a sum found in the file: its length and CRC-32 (IEEE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSum {
    pub len: u64,
    pub crc: u32,
}

/// CRC-32 (IEEE 802.3), bit by bit: no table in a 128 KiB text window, and the card is slower than this.
pub fn crc32(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Bytes read per step of a sum or a load: what one message to the kernel carries.
const CHUNK: usize = 224;
/// Bytes a put gathers before it writes them (#830): FAT writes what it is given at once, so this is a run of eight sectors, where
/// the source's own pieces of a few hundred bytes wrote each sector three times.
const GATHER: usize = 4096;
/// The suffix of a put in progress; a leftover one after a power cut is overwritten by the next put.
const PART: &str = ".new";

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    /// PROVISION and CHECK on the wire: a kernel-attested system peer, whatever the policy would give it.
    pub(super) fn maintain<'s>(&mut self, c: &Peer, req: Request<'_>) -> Result<Reply<'s>, isize> {
        // only a connection that holds the whole card may walk or destroy it: a role with less is refused (#838)
        if !self.policy.maintains(c) {
            return Err(err::EACCES);
        }
        match req {
            Request::Provision { expect, generation } => {
                self.provision_seen(expect.into(), generation, &CARD_LAYOUT).map(|()| Reply::Provisioned)
            }
            Request::Generation => Ok(Reply::Generation { generation: self.current_card().map(|c| c.generation)? }),
            Request::Check { deep } => {
                let (state, report) = self.check(deep)?;
                let r = report.unwrap_or_default();
                Ok(Reply::Checked(Checked {
                    state: state.wire().ok_or(err::ENODEV)?,
                    dirs: r.dirs,
                    files: r.files,
                    bytes: r.bytes,
                    errors: r.errors,
                }))
            }
            _ => Err(err::ENOTSUP),
        }
    }

    /// The card the mount is on, or none: a mount of an earlier card generation is dropped first.
    pub(super) fn current_card(&mut self) -> Result<CardState, isize> {
        let card = self.medium.card();
        if self.vol.is_some() && (!card.present || card.generation != self.mounted_gen) {
            self.drop_mount();
        }
        if !card.present {
            return Err(err::ENODEV);
        }
        Ok(card)
    }

    /// PROVISION of the card a person looked at: the one of `generation`, and only while nothing else uses it.
    pub(super) fn provision_seen(
        &mut self,
        expect: VolumeState,
        generation: u32,
        layout: &CardLayout,
    ) -> Result<(), isize> {
        // another card of the same size and state is not the one that was shown
        if self.current_card()?.generation != generation {
            return Err(err::EBUSY);
        }
        // asked before the first write: an install between two writes would be left half done
        if let Err(e) = self.medium.erase_claim(true) {
            // a claim whose answer was lost may still have been taken
            if e != err::EBUSY {
                self.give_card_back();
            }
            return Err(e);
        }
        let done = self.provision(expect, layout);
        self.give_card_back();
        done
    }

    /// Ends the claim, with a second try: a card left claimed refuses installs until the next format or until fs ends.
    fn give_card_back(&mut self) {
        if self.medium.erase_claim(false).is_err() {
            let _ = self.medium.erase_claim(false);
        }
    }

    /// Formats the card with `layout`, when its volume is `expect` (see the module docs), and mounts it.
    #[inline(never)]
    pub fn provision(&mut self, expect: VolumeState, layout: &CardLayout) -> Result<(), isize> {
        let card = self.current_card()?;
        if card.write_protected {
            return Err(err::EROFS);
        }
        if card.sectors < layout.min_sectors {
            return Err(err::ENOSPC);
        }
        let named =
            matches!(expect, VolumeState::Blank | VolumeState::Foreign | VolumeState::Corrupt | VolumeState::Ok);
        // the card is read again now: what the person saw may be minutes old, and a card that fails at this read
        // (`Failed`) or holds something else by now is not erased
        self.drop_mount();
        self.refused = None;
        if !named || self.probe() != expect {
            return Err(err::EBUSY);
        }
        self.drop_mount();
        let (dev, token) = self.medium.attach().ok_or(err::ENODEV)?;
        let done = B::provision(dev, layout.sys_sectors, token);
        // whatever happened, the card is not what it was: look again
        self.refused = None;
        done.map_err(errno)?;
        match self.probe() {
            VolumeState::Ok => Ok(()),
            _ => Err(err::EIO),
        }
    }

    /// The volume's state and, when it mounts, what a read-only walk of it found (`deep` reads every file through).
    #[inline(never)]
    pub fn check(&mut self, deep: bool) -> Result<(VolumeState, Option<CheckReport>), isize> {
        self.current_card()?;
        self.medium.look_again();
        let state = self.probe();
        let report = self.vol.as_mut().map(|v| v.check(deep));
        Ok((state, report))
    }

    /// Runs `f` on the mounted volume with a whole-volume capability of its own, revoked afterwards.
    fn with_root<T>(
        &mut self,
        f: impl FnOnce(&mut FsService<'m, B, FILES>, &Capability) -> Result<T, isize>,
    ) -> Result<T, isize> {
        self.current_card()?;
        let v = self.volume()?;
        let cap = v.grant("/", Rights::READ_WRITE).map_err(errno)?;
        let r = f(v, &cap);
        // a close the revoke could not finish is retried by the engine's next sync
        let _ = v.revoke(cap);
        r
    }

    /// Puts `len` bytes, read from `source(offset, buf)`, into the file `path` of the volume (parents are made), and
    /// returns what the file reads back as.
    pub fn put(&mut self, path: &str, len: u64, source: &mut Source<'_>) -> Result<FileSum, isize> {
        self.with_root(|v, cap| put_file(v, cap, path, len, source))
    }

    /// Appends `len` bytes, read from `source(offset, buf)`, to the file `path` (made, with its parents, if missing) and
    /// returns what the whole file reads back as (#734: a file larger than the kernel's staging memory, in pieces).
    /// Not atomic like `put`: a cut leaves a short file, which its reader's own check refuses.
    pub fn append(&mut self, path: &str, len: u64, source: &mut Source<'_>) -> Result<FileSum, isize> {
        self.with_root(|v, cap| {
            make_parents(v, cap, path)?;
            stream_mode(v, cap, path, OpenMode::Append, len, source)?;
            v.flush().map_err(errno)?;
            sum_file(v, cap, path)
        })
    }

    /// Reads the file at `path` into `sink(offset, bytes)`, piece by piece (an app image the kernel asked for).
    pub fn load(&mut self, path: &str, sink: &mut Sink<'_>) -> Result<FileSum, isize> {
        self.with_root(|v, cap| read_file(v, cap, path, 0, u32::MAX, sink))
    }

    /// At most `max` bytes of the file at `path` from byte `at` on into `sink`, at offsets from 0 (#734: one window of
    /// a file larger than the kernel's staging memory). Past the end: nothing, and a length of 0.
    pub fn load_window(&mut self, path: &str, at: u64, max: u32, sink: &mut Sink<'_>) -> Result<FileSum, isize> {
        self.with_root(|v, cap| read_file(v, cap, path, at, max, sink))
    }

    /// Removes the file or empty directory at `path` and makes it durable.
    pub fn remove_path(&mut self, path: &str) -> Result<(), isize> {
        self.with_root(|v, cap| {
            v.remove(cap, path).map_err(errno)?;
            v.flush().map_err(errno)
        })
    }

    /// The length and CRC-32 of the file at `path`.
    pub fn sum(&mut self, path: &str) -> Result<FileSum, isize> {
        self.with_root(|v, cap| sum_file(v, cap, path))
    }
}

/// `path`'s parents, made where missing. The volume's own roots (`/apps`) exist already: EEXIST is not an error.
fn make_parents<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
) -> Result<(), isize> {
    for (i, _) in path.match_indices('/').skip(1) {
        match v.mkdir(cap, &path[..i]) {
            Ok(()) | Err(FsError::Exists) => {}
            Err(e) => return Err(errno(e)),
        }
    }
    Ok(())
}

/// Streams `len` bytes of `source` into `path`, which is created or emptied. Returns their CRC-32.
fn stream_into<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
    len: u64,
    source: &mut Source<'_>,
) -> Result<u32, isize> {
    stream_mode(v, cap, path, OpenMode::Create, len, source)
}

/// Streams `len` bytes of `source` into `path` opened as `mode`. Returns their CRC-32.
#[inline(never)]
fn stream_mode<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
    mode: OpenMode,
    len: u64,
    source: &mut Source<'_>,
) -> Result<u32, isize> {
    let h = v.open(cap, path, mode).map_err(errno)?;
    let mut buf = [0u8; GATHER];
    let (mut at, mut crc) = (0u64, 0u32);
    let mut done = Ok(());
    while at < len && done.is_ok() {
        let want = GATHER.min(usize::try_from(len - at).unwrap_or(GATHER));
        done = gather(at, &mut buf[..want], source).and_then(|()| {
            crc = crc32(crc, &buf[..want]);
            at += want as u64;
            write_all(v, cap, h, &buf[..want])
        });
    }
    let closed = v.close(cap, h).map_err(errno);
    done.and(closed).map(|()| crc)
}

/// Fills `buf` with what `source` has from `at` on; one that ends before is an error.
fn gather(at: u64, buf: &mut [u8], source: &mut Source<'_>) -> Result<(), isize> {
    let mut have = 0;
    while have < buf.len() {
        match source(at + have as u64, &mut buf[have..])? {
            0 => return Err(err::EIO),
            n => have = (have + n).min(buf.len()),
        }
    }
    Ok(())
}

fn write_all<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    h: crate::FileHandle,
    mut data: &[u8],
) -> Result<(), isize> {
    while !data.is_empty() {
        match v.write(cap, h, data).map_err(errno)? {
            0 => return Err(err::ENOSPC),
            n => data = &data[n.min(data.len())..],
        }
    }
    Ok(())
}

#[inline(never)]
fn put_file<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
    len: u64,
    source: &mut Source<'_>,
) -> Result<FileSum, isize> {
    let mut tmp = [0u8; MAX_PATH];
    let n = path.len() + PART.len();
    if n > MAX_PATH || !path.starts_with('/') || path.ends_with('/') {
        return Err(err::EINVAL);
    }
    tmp[..path.len()].copy_from_slice(path.as_bytes());
    tmp[path.len()..n].copy_from_slice(PART.as_bytes());
    let tmp = core::str::from_utf8(&tmp[..n]).map_err(|_| err::EINVAL)?;
    make_parents(v, cap, path)?;
    // `flush`: the job's own file is closed, and what an app is writing is not to be copied or published here
    let crc = match stream_into(v, cap, tmp, len, source).and_then(|c| v.flush().map_err(errno).map(|()| c)) {
        Ok(c) => c,
        Err(e) => {
            let _ = v.remove(cap, tmp);
            return Err(e);
        }
    };
    replace(v, cap, tmp, path)?;
    v.flush().map_err(errno)?;
    let got = sum_file(v, cap, path)?;
    if got != (FileSum { len, crc }) {
        return Err(err::EIO);
    }
    Ok(got)
}

/// `from` takes `to`'s name. A volume that cannot rename over a file (FAT) removes it first.
#[inline(never)]
fn replace<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    from: &str,
    to: &str,
) -> Result<(), isize> {
    match v.rename(cap, from, to) {
        Err(FsError::Exists) => {
            v.remove(cap, to).map_err(errno)?;
            v.rename(cap, from, to).map_err(errno)
        }
        r => r.map_err(errno),
    }
}

#[inline(never)]
fn sum_file<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
) -> Result<FileSum, isize> {
    read_file(v, cap, path, 0, u32::MAX, &mut |_, _| Ok(()))
}

/// Reads the whole file into `sink`; its length and CRC-32.
#[inline(never)]
fn read_file<'m, B: Backend<'m, FILES>, const FILES: usize>(
    v: &mut FsService<'m, B, FILES>,
    cap: &Capability,
    path: &str,
    from: u64,
    max: u32,
    sink: &mut Sink<'_>,
) -> Result<FileSum, isize> {
    let h = v.open(cap, path, OpenMode::Read).map_err(errno)?;
    let mut buf = [0u8; CHUNK];
    let mut sum = FileSum { len: 0, crc: 0 };
    let start = if from == 0 { Ok(0) } else { v.seek(cap, h, SeekFrom::Start(from)).map_err(errno) };
    let read = start.and_then(|_| loop {
        let want = CHUNK.min(usize::try_from(u64::from(max) - sum.len).unwrap_or(CHUNK));
        if want == 0 {
            break Ok(sum);
        }
        match v.read(cap, h, &mut buf[..want]) {
            Ok(0) => break Ok(sum),
            Ok(n) => {
                let at = u32::try_from(sum.len).map_err(|_| err::E2BIG);
                if let Err(e) = at.and_then(|at| sink(at, &buf[..n])) {
                    break Err(e);
                }
                sum.len += n as u64;
                sum.crc = crc32(sum.crc, &buf[..n]);
            }
            Err(e) => break Err(errno(e)),
        }
    });
    let closed = v.close(cap, h).map_err(errno);
    read.and_then(|s| closed.map(|()| s))
}

#[cfg(test)]
mod tests;
