//! LOCAL ADDITION (Lichen #840, see PROVENANCE.md): an owned volume with a handle table.
//!
//! The upstream API borrows the storage (`Filesystem<'s, S>`) and hands out handles that borrow the filesystem, so a
//! caller that must hold the device, the mount and its open files in one value (a filesystem service behind a trait
//! that passes files around as plain ids) cannot express it without a self-reference. `Volume` owns the storage, the
//! mount and `N` file states; a file is a `FileId` index. The engine calls are those `Filesystem` makes, in the same order
//! (`open` follows `Filesystem::open`'s two branches); only the bookkeeping around them differs.

use super::free_slot;
use crate::blocks::BlockView;
use crate::fs::Slot;
use crate::file::{FileBarrier, FileEnd, FileState, F_ERRED};
use crate::fs::Fs;
use crate::{Error, FsInfo, Info, OpenFlags, Result, SeekFrom, Storage};

use crate::dir::Bit;

/// An open file of a [`Volume`]: an index into its handle table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(u8);

/// Where a listing of one directory stopped (`Volume::read_dir`), to go on there without a walk from its start. It holds
/// only while nothing has changed in any directory of the volume; `read_dir` checks that. One place belongs to one path of
/// one volume.
#[derive(Clone, Copy)]
pub struct DirPlace(Option<(Slot, u32)>);

impl DirPlace {
    pub const fn none() -> Self { Self(None) }
}

/// What a count of the blocks in use found so far (`Volume::count_step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockCount {
    /// Blocks of the directories, and of the files as their entries say.
    pub entries: u32,
    /// Blocks that open files held besides when it started.
    pub held: u32,
}

struct Open<'s, S: Storage + 's, const N: usize> {
    st: FileState<S::Cache>,
    barrier: FileBarrier<'s, S, N>,
    /// See `Volume::emptied`.
    emptied: u32,
    /// The failure that lost data of this file (`F_ERRED`), for the close to answer again.
    failure: Option<Error>,
}

impl<'s, S: Storage + 's, const N: usize> Open<'s, S, N> {
    /// After a request that ended with `r` and left the file with `flags`. What is refused later does not replace the
    /// failure that did the harm.
    fn note<T>(&mut self, r: Result<T>, flags: u16) -> Result<T> {
        if flags & F_ERRED == 0 {
            self.failure = None;
        } else if self.failure.is_none() {
            self.failure = r.as_ref().err().copied();
        }
        r
    }
}

/// Compile-time guard for `Volume::init`: every field named, so a new one breaks the build until it is initialised.
#[allow(dead_code)]
fn volume_init_names_every_field<'s, S: Storage + 's, const N: usize>(v: Volume<'s, S, N>) {
    let Volume { fs: _, files: _ } = v;
}

/// A mounted volume that owns its storage; at most `N` files (and one directory listing) open at once.
pub struct Volume<'s, S: Storage + 's, const N: usize> {
    pub(crate) fs: Fs<'s, S, N>,
    files: [Option<Open<'s, S, N>>; N],
}

impl<'s, S: Storage + 's, const N: usize> Volume<'s, S, N> {
    /// Mounts `storage`. Reads only: no recovery runs here (see [`Self::open`] for when it does). A failed mount drops
    /// the storage.
    pub fn mount(storage: S) -> Result<Self> {
        const { assert!(N > 0 && N < 255, "need between 1 and 254 handle slots") };
        let mut fs = Fs::<'s, S, N>::new_owned(storage);
        fs.mount_fresh()?;
        Ok(Self { fs, files: [const { None }; N] })
    }

    /// An unmounted volume over `storage`: nothing is read. `remount` mounts it. For a volume that lives in a static
    /// and is mounted, dropped and mounted again in place (a service's mount token).
    pub fn new(storage: S) -> Self {
        const { assert!(N > 0 && N < 255, "need between 1 and 254 handle slots") };
        Self { fs: Fs::<'s, S, N>::new_owned(storage), files: [const { None }; N] }
    }

    /// `new`, built in place at `slot` (a static): the volume is about 21 KB with four 4 KiB-cache files, too much to
    /// move by value on a system process's stack.
    #[allow(unsafe_code)]
    pub fn init(slot: &mut core::mem::MaybeUninit<Self>, storage: S) -> &mut Self {
        use core::ptr::addr_of_mut;
        let p = slot.as_mut_ptr();
        // SAFETY: `p` is the slot's own storage, valid and aligned for `Self`; each field is written once before the
        // reference to the whole is formed (`Fs::init_owned_at` writes every field of `fs`; `files` is filled here).
        unsafe {
            Fs::<'s, S, N>::init_owned_at(addr_of_mut!((*p).fs), storage);
            let files = addr_of_mut!((*p).files) as *mut Option<Open<'s, S, N>>;
            for i in 0..N {
                files.add(i).write(None);
            }
            &mut *p
        }
    }

    /// Forgets every open file and the previous mount, then mounts what the storage holds now. Reads only. In place:
    /// no second volume value is built, so the stack never carries one.
    pub fn remount(&mut self) -> Result<()> {
        self.files.iter_mut().for_each(|f| *f = None);
        self.fs.reset();
        self.fs.mount_fresh()
    }

    /// The storage, mutably (attach and detach a device in place).
    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.fs.dev.inner
    }

    /// The storage, for the caller's own bookkeeping (what it last refused).
    pub fn storage(&self) -> &S {
        &self.fs.dev.inner
    }

    /// Gives the storage back. Open files are discarded without being synced (callers close them first).
    pub fn unmount(self) -> S {
        match self.fs.dev.inner {
            crate::bd::Held::Owned(s) => s,
            crate::bd::Held::Borrowed(_) => unreachable!("a volume owns its storage"),
        }
    }

    /// Geometry and limits.
    pub fn info(&mut self) -> Result<FsInfo> {
        self.fs.fs_stat()
    }

    /// Blocks in use (a walk of the whole tree, reads only) and the volume's block count.
    pub fn used_blocks(&mut self) -> Result<(u32, u32)> {
        let used = self.fs.fs_size()?;
        Ok((used, self.fs.dev.block_count))
    }

    /// Starts a count, one at a time: at its end the two numbers together are what `used_blocks` says. It takes them from
    /// the files' sizes, with no read for their data.
    pub fn count_start(&mut self) -> BlockCount {
        (self.fs.counting.next, self.fs.counting.pairs) = ([0, 1], 0);
        BlockCount { entries: 0, held: self.held_blocks() }
    }

    /// Counts one directory pair, about 20 reads of 512 bytes. True: that was the last one. Changes between two steps do
    /// not lose the place. A file whose entry moves meanwhile may be missed, and so may what an open file alone still holds
    /// after its entry got other data or went: both are for the caller to add.
    pub fn count_step(&mut self, count: &mut BlockCount) -> Result<bool> {
        if !crate::tag::pair_null(self.fs.counting.next) {
            self.fs.count_pair(&mut count.entries)?;
        }
        Ok(crate::tag::pair_null(self.fs.counting.next))
    }

    /// Every block in use, one that an open file shares with its entry more than once. To check a count with.
    pub fn visit_blocks(&mut self, visit: &mut dyn FnMut(u32)) -> Result<()> {
        self.fs.traverse_blocks(&mut |block| { visit(block); Ok(()) }, true)
    }

    /// Blocks that open files hold and no entry names yet, or any more.
    pub fn held_blocks(&self) -> u32 {
        self.fs.count_open_files()
    }

    /// Blocks that the data of a file of `size` bytes takes, their pointers included.
    pub fn blocks_of(size: u32) -> u32 {
        crate::count::chain::<S>(size)
    }

    /// Blocks the allocator has handed out since the mount, wrapping.
    pub fn blocks_taken(&self) -> u32 {
        self.fs.counting.taken
    }

    /// Blocks of the old content that the open of `id` threw away, which its next sync gives back. A hint: 0 where the
    /// read for it failed, and with a cache under 512 bytes.
    pub fn emptied(&self, id: FileId) -> u32 {
        self.files.get(usize::from(id.0)).and_then(Option::as_ref).map_or(0, |o| o.emptied)
    }

    /// What is known of the free blocks. A change that finds none known searches the whole volume in one go: while this is
    /// `Missing`, `search_step` first.
    pub fn free_map(&self) -> crate::FreeMap {
        self.fs.free_map()
    }

    /// Goes on with the search for free blocks, for `reads` reads of the storage and up to about 16 more. True: it is
    /// through. Reads only. A change of anything on the volume between two steps makes it begin again.
    pub fn search_step(&mut self, reads: u32) -> Result<bool> {
        self.fs.search_step(reads)
    }

    /// Whether the next sync, seek, read or close of `id` writes something.
    pub fn unwritten(&self, id: FileId) -> bool {
        let file = self.files.get(usize::from(id.0)).and_then(Option::as_ref);
        file.and_then(|o| self.fs.slots.get(o.st.slot))
            .is_some_and(|s| s.flags & (crate::file::F_DIRTY | crate::file::F_WRITING) != 0)
    }

    /// The entry at `path` into `info`.
    pub fn stat(&mut self, path: &[u8], info: &mut Info) -> Result<()> {
        self.fs.stat(path, info)
    }

    /// Creates a directory. Like every mutation it first completes an interrupted update (the one write a mount
    /// leaves undone).
    pub fn mkdir(&mut self, path: &[u8]) -> Result<()> {
        self.fs.mkdir(path)
    }

    /// Removes a file or an empty directory.
    pub fn remove(&mut self, path: &[u8]) -> Result<()> {
        self.fs.change_entry(path, None)
    }

    /// Renames or moves an entry, replacing a compatible destination.
    pub fn rename(&mut self, from: &[u8], to: &[u8]) -> Result<()> {
        self.fs.change_entry(from, Some(to))
    }

    /// Lists the entries of `path` after position `from` (0 = start; `.` and `..` are skipped) into `f`, which
    /// returns `false` to stop. Returns the position to resume from, `None` when the listing ended. No
    /// handle stays open between calls, and the cursor is a local, not an entry of the engine's table, so a listing
    /// works with every file slot in use (nothing is written between its steps, so nothing needs to fix it up).
    ///
    /// `place` is where the listing stopped. While the volume has not changed since it is the cursor of the walk from the
    /// start, the pair's log included; otherwise this call walks from the start, and leaves a place that holds again.
    pub fn read_dir(
        &mut self, path: &[u8], from: u32, place: &mut DirPlace, f: &mut dyn FnMut(&Info) -> bool,
    ) -> Result<Option<u32>> {
        let mut cursor = match place.0.take() {
            Some((cursor, changes)) if changes == self.fs.changes => cursor,
            _ => {
                let mut cursor = Slot::FREE;
                self.fs.dir_open(&mut cursor, path)?;
                cursor
            }
        };
        // Positions 0 and 1 are `.` and `..`; the first real entry is position 2.
        self.fs.dir_seek(&mut cursor, from.max(2))?;
        let mut info = Info::empty_directory();
        loop {
            let at = cursor;
            match self.fs.dir_read(&mut cursor, &mut info)? {
                Bit::No => return Ok(None),
                Bit::Yes => {
                    if !f(&info) {
                        place.0 = Some((at, self.fs.changes));
                        return Ok(Some(at.write_size_or_dir_pos));
                    }
                }
            }
        }
    }

    /// Opens a file. A mode that can write first completes an interrupted update (orphans, a half-done move):
    /// that recovery is the only write on the path from mount, and a read-only open never triggers it.
    pub fn open(&mut self, path: &[u8], flags: OpenFlags) -> Result<FileId> {
        let idx = self.files.iter().position(Option::is_none).ok_or(Error::NoMemory)?;
        let writes = flags.bits() & (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNC).bits() != 0;
        let barrier = if writes {
            self.fs.force_consistency()?;
            Fs::<'s, S, N>::WRITER
        } else {
            Fs::<'s, S, N>::READER
        };
        let slot = free_slot(&self.fs.slots)?;
        let bits = flags.bits() as u16;
                // Like `Filesystem::open`: with a large cache, finish the namespace edit before the file state exists.
        if core::mem::size_of::<S::Cache>() >= 512 && !core::mem::needs_drop::<S::Cache>() {
            let mut entry = crate::file::OpenEntry::EMPTY;
            self.fs.open_entry(path, bits, &mut entry)?;
            let emptied = if flags.bits() & OpenFlags::TRUNC.bits() != 0 { self.fs.emptied_by(&entry) } else { 0 };
            self.files[idx] = Some(Open { st: FileState::new(slot), barrier, emptied, failure: None });
            let open = self.files[idx].as_mut().ok_or(Error::Other)?;
            if let Err(e) = self.fs.open_contents(&mut open.st, &entry, &mut []) {
                self.files[idx] = None;
                return Err(e);
            }
            return Ok(FileId(idx as u8));
        }
        self.files[idx] = Some(Open { st: FileState::new(slot), barrier, emptied: 0, failure: None });
        let open = self.files[idx].as_mut().ok_or(Error::Other)?;
        if let Err(e) = self.fs.file_open(&mut open.st, path, bits, &mut []) {
            self.files[idx] = None;
            return Err(e);
        }
        Ok(FileId(idx as u8))
    }

    pub fn read(&mut self, id: FileId, buf: &mut [u8]) -> Result<usize> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_read(&mut o.st, buf, o.barrier);
        o.note(r, self.fs.sl(o.st.slot).flags)
    }

    pub fn write(&mut self, id: FileId, data: &[u8]) -> Result<usize> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_write(&mut o.st, data);
        o.note(r, self.fs.sl(o.st.slot).flags).map(|()| data.len())
    }

    pub fn seek(&mut self, id: FileId, to: SeekFrom) -> Result<u32> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_seek(&mut o.st, to, o.barrier);
        o.note(r, self.fs.sl(o.st.slot).flags)
    }

    pub fn set_len(&mut self, id: FileId, len: u32) -> Result<()> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_truncate(&mut o.st, len);
        o.note(r, self.fs.sl(o.st.slot).flags)
    }

    /// Makes one file's written data durable.
    pub fn sync_file(&mut self, id: FileId) -> Result<()> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_finish(&mut o.st, &[], o.barrier, FileEnd::Sync);
        o.note(r, self.fs.sl(o.st.slot).flags)
    }

    /// Bytes behind the last write that a sync, seek, read or close of `id` would copy first (see `file_settle`).
    pub fn rest(&mut self, id: FileId) -> Result<u32> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        Ok(self.fs.file_rest(&o.st))
    }

    /// Copies at most `max` of those bytes now, when there are more.
    pub fn settle(&mut self, id: FileId, max: u32) -> Result<()> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let r = self.fs.file_settle(&mut o.st, max);
        o.note(r, self.fs.sl(o.st.slot).flags)
    }

    /// Closes without writing anything more: the file stays as its last sync left it.
    pub fn abandon(&mut self, id: FileId) -> Result<()> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        self.fs.file_abandon(&o.st);
        self.files[usize::from(id.0)] = None;
        Ok(())
    }

    /// The device's own sync, without the open files.
    pub fn sync_device(&mut self) -> Result<()> {
        self.fs.dev.inner.sync()
    }

    /// Syncs and closes; the slot is free afterwards whether or not the sync worked (upstream `File::close`). A file whose
    /// last write or sync failed is not written any more: that error is the answer, where upstream says all is well.
    pub fn close(&mut self, id: FileId) -> Result<()> {
        let o = self.files.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::BadFile)?;
        let lost = (self.fs.sl(o.st.slot).flags & F_ERRED != 0).then_some(o.failure.unwrap_or(Error::Io));
        let r = self.fs.file_finish(&mut o.st, &[], o.barrier, FileEnd::Close);
        self.files[usize::from(id.0)] = None;
        lost.map_or(r, Err)
    }

    /// Makes everything written so far durable: every open file and the device.
    pub fn sync(&mut self) -> Result<()> {
        for i in 0..N {
            if self.files[i].is_some() {
                self.sync_file(FileId(i as u8))?;
            }
        }
        self.fs.dev.inner.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ram::RamStorage, Filesystem};
    use std::{format, string::String, vec::Vec};

    /// Blocks of 512 bytes, so a folder has many pairs, and a pair moves to other blocks after a few writes.
    type Ram<'a> = RamStorage<'a, 512, 16, 16, 512, 32, 4>;
    type Vol<'a> = Volume<'a, Ram<'a>, 2>;

    /// One entry of `path` from `from`, as a listing gets it: its name, and where the next one is.
    fn one(v: &mut Vol<'_>, path: &str, from: u32, place: &mut DirPlace) -> Result<(Option<String>, Option<u32>)> {
        let mut name = None;
        let next = v.read_dir(path.as_bytes(), from, place, &mut |info| {
            if name.is_some() { return false; }
            name = Some(String::from_utf8(info.name_bytes().to_vec()).unwrap());
            true
        })?;
        Ok((name, next))
    }

    struct Dice(u64);
    impl Dice {
        fn next(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 20) as usize % n
        }
    }

    /// Entries come, go and change their names in two folders. True: a file got data, too.
    fn change(v: &mut Vol<'_>, n: usize, dice: &mut Dice, files: &mut Vec<String>) {
        let new = format!("/d{}/file_{n}", dice.next(2));
        match dice.next(4) {
            0 if files.len() > 30 => v.remove(files.swap_remove(dice.next(files.len())).as_bytes()).unwrap(),
            1 if !files.is_empty() => {
                let i = dice.next(files.len());
                v.rename(files[i].as_bytes(), new.as_bytes()).unwrap();
                files[i] = new;
            }
            _ => {
                let f = v.open(new.as_bytes(), OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
                v.write(f, &[1; 200][..dice.next(200)]).unwrap();
                v.close(f).unwrap();
                files.push(new);
            }
        }
    }

    /// Three listings with a place of their own, two of them of one folder, and any change between any two requests: each
    /// answer is the one of a walk from the start, errors too. The folders split, shrink again, and their pairs move.
    #[test]
    fn a_listing_with_a_place_is_the_walk_from_the_start() {
        let mut moved = 0;
        for seed in 1..=6 {
            let mut image = std::vec![0u8; 512 * 2048];
            let mut ram = Ram::new(&mut image);
            Filesystem::<_>::format(&mut ram).unwrap();
            let mut v = Vol::mount(ram).unwrap();
            let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
            (0..2).for_each(|d| v.mkdir(format!("/d{d}").as_bytes()).unwrap());
            let mut files = Vec::new();
            (0..60).for_each(|n| change(&mut v, n, &mut dice, &mut files));
            let mut lists = [("/d0", 0, DirPlace::none()), ("/d0", 0, DirPlace::none()), ("/d1", 0, DirPlace::none())];
            let (mut kept, mut ended, mut first) = (0, 0, Vec::new());
            for n in 100..3000 {
                if dice.next(5) == 0 {
                    change(&mut v, n, &mut dice, &mut files);
                }
                if dice.next(200) == 0 {
                    v.remount().unwrap();
                }
                let (path, from, place) = &mut lists[dice.next(3)];
                kept += u32::from(place.0.is_some_and(|(_, c)| c == v.fs.changes));
                let walk = one(&mut v, path, *from, &mut DirPlace::none());
                assert_eq!(one(&mut v, path, *from, place), walk, "seed {seed}, step {n}: {path} from {from}");
                match walk {
                    Ok((Some(_), Some(next))) => *from = next,
                    _ => (*from, *place, ended) = (0, DirPlace::none(), ended + 1),
                }
                let mut head = Slot::FREE;
                v.fs.dir_open(&mut head, b"/d0").unwrap();
                head.pair.sort();
                if !first.contains(&head.pair) { first.push(head.pair); }
            }
            assert!(kept > 500 && ended > 10, "seed {seed}: {kept} {ended}");
            moved += first.len() - 1;
        }
        assert!(moved > 2, "{moved}");
    }

    /// Another card in the same volume: a place on the first one says nothing about it.
    #[test]
    fn a_place_ends_with_the_mount() {
        let image = |names: &[&str]| {
            let mut image = std::vec![0u8; 512 * 64];
            let mut ram = Ram::new(&mut image);
            Filesystem::<_>::format(&mut ram).unwrap();
            let mut v = Vol::mount(ram).unwrap();
            for name in names {
                let f = v.open(name.as_bytes(), OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
                v.close(f).unwrap();
            }
            drop(v);
            image
        };
        let (mut a, mut b) = (image(&["/a", "/b", "/c"]), image(&["/long_name_1", "/long_name_2", "/long_name_3"]));
        let mut v = Vol::mount(Ram::from_image(&mut a)).unwrap();
        let mut place = DirPlace::none();
        let next = one(&mut v, "/", 0, &mut place).unwrap().1.unwrap();
        *v.storage_mut() = Ram::from_image(&mut b);
        v.remount().unwrap();
        assert_eq!(one(&mut v, "/", next, &mut place).unwrap().0.as_deref(), Some("long_name_2"));
    }
}
