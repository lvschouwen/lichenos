//! Public, borrow-checked handles over the internal filesystem state.

mod readonly;
pub use readonly::{ReadOnlyDir, ReadOnlyFile, ReadOnlyFilesystem};
mod volume;
pub use volume::{BlockCount, DirPlace, FileId, Volume};

use crate::blocks::BlockView;
use crate::dir::{Bit, MDir, RecordKey};
use crate::file::{FileBarrier, FileEnd, FileState};
use crate::fs::{Fs, Slot};
use crate::tag::{DIR, pair_eq, pair_from};
use crate::{Attribute, Error, FsInfo, Info, OpenFlags, Result, SeekFrom, Storage};

/// A path: anything viewable as bytes (`&str`, `&[u8]`, `b"..."`).
/// littlefs names are raw bytes and need not be UTF-8.
pub trait Path: AsRef<[u8]> {}
impl<T: AsRef<[u8]> + ?Sized> Path for T {}
use ::core::cell::{RefCell, RefMut};

/// A mounted littlefs volume borrowing its storage.
///
/// `N` is the number of files and directories that may be open at once.
pub struct Filesystem<'s, S: Storage, const N: usize = 4> {
    fs: RefCell<Fs<'s, S, N>>,
}

impl<'s, S: Storage, const N: usize> BlockView<'s, S, N> for &Filesystem<'s, S, N> {
    const PUBLIC: bool = true;
    type Guard<'b> = RefMut<'b, Fs<'s, S, N>> where Self: 'b;
    fn acquire(&mut self) -> Result<Self::Guard<'_>> { self.core() }
}

impl<'s, S: Storage, const N: usize> Filesystem<'s, S, N> {
    /// Format `storage` with an empty filesystem.
    pub fn format(storage: &mut S) -> Result<()> {
        const { assert!(N > 0, "need at least one handle slot") };
        Fs::<S, N>::new(storage).format()
    }

    /// Convert a littlefs v1 volume in place, retaining its file data blocks.
    /// After interruption, call this again on the same device. A compatible
    /// v2 volume is accepted. Requires a known physical block count.
    #[cfg(feature = "migrate")]
    pub fn migrate(storage: &mut S) -> Result<()> {
        // Reuse the mount's metadata code for small handle tables. Conversion
        // opens no handles, so cap its unused slot storage on larger mounts.
        if const { N > 0 && N <= 256 / core::mem::size_of::<Slot>() } {
            Fs::<S, N>::new(storage).migrate()
        } else {
            Fs::<S, 1>::new(storage).migrate()
        }
    }

    /// Mount the filesystem on `storage`.
    #[inline(always)]
    pub fn mount(storage: &'s mut S) -> Result<Self> {
        const { assert!(N > 0, "need at least one handle slot") };
        if const {
            core::mem::size_of::<S::Cache>() >= 32
                && core::mem::size_of::<S::Cache>() <= 64
                && !core::mem::needs_drop::<S::Cache>()
        } {
            let layout = Fs::<S, N>::discover(storage)?;
            Ok(Self { fs: RefCell::new(Fs::from_layout(storage, layout)) })
        } else if core::mem::size_of::<S::Cache>() >= 32 && !core::mem::needs_drop::<S::Cache>() {
            Self::construct_mount(storage)
        } else {
            Self::mount_device(storage)
        }
    }

    #[inline(always)]
    fn construct_mount(storage: &'s mut S) -> Result<Self> {
        let mut state = Fs::new(storage);
        state.mount_fresh()?;
        Ok(Self { fs: RefCell::new(state) })
    }

    pub(crate) fn mount_device(storage: &'s mut S) -> Result<Self> {
        Self::construct_mount(storage)
    }

    /// Mount `storage` for the duration of `use_fs` and return its result.
    /// The callback borrows the mount where it was constructed, avoiding a
    /// move of the caches and slot table into the caller. A mount error is
    /// returned before invoking the callback. Handles borrow the mount for
    /// the duration of the callback.
    ///
    /// ```
    /// use littlefs::{Filesystem, ram::RamStorage};
    ///
    /// let mut image = [0; 512 * 16];
    /// let mut flash = RamStorage::<512>::new(&mut image);
    /// Filesystem::<_>::format(&mut flash)?;
    /// Filesystem::<_>::with_mount(&mut flash, |fs| fs.write_file("/hello", b"world"))?;
    /// # Ok::<(), littlefs::Error>(())
    /// ```
    ///
    /// ```compile_fail
    /// use littlefs::{Filesystem, OpenFlags, Storage};
    /// fn open_outside_mount<S: Storage>(storage: &mut S) {
    ///     let _file = Filesystem::<S>::with_mount(storage, |fs| fs.open("/hello", OpenFlags::READ));
    /// }
    /// ```
    pub fn with_mount<R>(storage: &'s mut S, use_fs: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        const { assert!(N > 0, "need at least one handle slot") };
        let mut fs = Self { fs: RefCell::new(Fs::new(storage)) };
        fs.fs.get_mut().mount_fresh()?;
        use_fs(&fs)
    }

    /// Unmount, returning the storage. Open handles borrow the filesystem, so
    /// they are necessarily closed by now.
    pub fn unmount(self) -> &'s mut S {
        self.fs.into_inner().dev.inner.into_borrowed()
    }

    #[inline]
    fn core(&self) -> Result<RefMut<'_, Fs<'s, S, N>>> {
        self.fs.try_borrow_mut().map_err(|_| Error::Invalid)
    }

    /// Create a directory.
    pub fn create_dir<P: Path + ?Sized>(&self, path: &P) -> Result<()> {
        let path = path.as_ref();
        self.core()?.mkdir(path)
    }

    /// Remove a file or an empty directory.
    #[inline(always)]
    pub fn remove<P: Path + ?Sized>(&self, path: &P) -> Result<()> {
        self.change_entry(path.as_ref(), None)
    }

    /// Rename or move an entry, replacing a compatible destination.
    #[inline(always)]
    pub fn rename<P: Path + ?Sized, Q: Path + ?Sized>(&self, from: &P, to: &Q) -> Result<()> {
        self.change_entry(from.as_ref(), Some(to.as_ref()))
    }

    fn change_entry(&self, from: &[u8], destination: Option<&[u8]>) -> Result<()> {
        self.core()?.change_entry(from, destination)
    }

    /// Look up an entry.
    pub fn stat<P: Path + ?Sized>(&self, path: &P) -> Result<Info> {
        // filled in place: `Info` is large, so no copy into the result
        let mut r = Ok(Info::empty_directory());
        if let Ok(info) = &mut r {
            if let Err(e) = self.stat_into(path, info) {
                r = Err(e);
            }
        }
        r
    }

    /// Look up an entry in a reusable buffer, such as [`Info::default()`].
    /// On success, the buffer holds the entry's name, type and size.
    pub fn stat_into<P: Path + ?Sized>(&self, path: &P, info: &mut Info) -> Result<()> {
        let path = path.as_ref();
        self.core()?.stat(path, info)
    }

    /// Whether `path` exists.
    pub fn exists<P: Path + ?Sized>(&self, path: &P) -> Result<bool> {
        let mut path = path.as_ref();
        let mut fs = self.core()?;
        let mut dir = MDir::NULL;
        let found = fs.find(&mut dir, &mut path).and_then(|tag| {
            if tag.id() == 0x3ff { return Ok(()); }
            fs.entry_size(&dir, tag.id(), tag.size()).map(|_| ())
        });
        match found {
            Ok(()) => Ok(true),
            Err(Error::NoEntry) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Read custom attribute `ty` into `buf`; returns the attribute's full size.
    pub fn attribute<P: Path + ?Sized>(&self, path: &P, ty: u8, buf: &mut [u8]) -> Result<usize> {
        let path = path.as_ref();
        self.core()?.get_attr(path, ty, buf).map(|n| n as usize)
    }

    /// Set custom attribute `ty`.
    pub fn set_attribute<P: Path + ?Sized>(&self, path: &P, ty: u8, data: &[u8]) -> Result<()> {
        let path = path.as_ref();
        self.core()?.set_attr(path, ty, Some(data))
    }

    /// Remove custom attribute `ty`.
    pub fn remove_attribute<P: Path + ?Sized>(&self, path: &P, ty: u8) -> Result<()> {
        let path = path.as_ref();
        self.core()?.set_attr(path, ty, None)
    }

    /// Return an [`OpenOptions`] builder to configure how a file is opened.
    pub fn options(&self) -> OpenOptions<'_, 's, S, N> {
        OpenOptions::new(self)
    }

    /// Open a file.
    pub fn open<P: Path + ?Sized>(&self, path: &P, flags: OpenFlags) -> Result<File<'_, 's, S, N>> {
        self.open_inner(path.as_ref(), flags, NoAttributes, Fs::WRITER)
    }

    /// Open a file whose custom attributes are kept in `attrs`: read when the
    /// file is opened readable, written on every sync when writable.
    /// Closing the handle releases the descriptor list for use with another file.
    /// An empty list uses the same sync path as [`Self::open`].
    pub fn open_with_attributes<'a, 'buf, P: Path + ?Sized>(
        &'a self,
        path: &P,
        flags: OpenFlags,
        attrs: &'a mut [Attribute<'buf>],
    ) -> Result<FileHandle<'a, 's, 'buf, S, N, &'a mut [Attribute<'buf>]>> {
        let writer = if attrs.is_empty() { Fs::WRITER } else { Fs::WRITER_ATTRS };
        self.open_inner(path.as_ref(), flags, attrs, writer)
    }

    fn open_inner<'a, 'buf, A: AsMut<[Attribute<'buf>]>>(
        &'a self,
        path: &[u8],
        flags: OpenFlags,
        mut attrs: A,
        writer: FileBarrier<'s, S, N>,
    ) -> Result<FileHandle<'a, 's, 'buf, S, N, A>> {
        let mut fs = self.core()?;
        let barrier = if flags.bits() & (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNC).bits() != 0 {
            let writer = if flags.contains(OpenFlags::WRITE) {
                fs.validate_attributes(attrs.as_mut())?;
                writer
            } else {
                // Create and truncate can need a data commit on a read handle.
                Fs::WRITER
            };
            fs.force_consistency()?;
            writer
        } else {
            Fs::READER
        };
        let slot = free_slot(&fs.slots)?;
        // Complete namespace edits before reserving a large file cache.
        // Resource-owning buffers keep their construction before file creation.
        if core::mem::size_of::<S::Cache>() >= 512 && !core::mem::needs_drop::<S::Cache>() {
            let mut entry = crate::file::OpenEntry::EMPTY;
            fs.open_entry(path, flags.bits() as u16, &mut entry)?;
            return self.finish_open(&mut fs, &entry, slot, flags.contains(OpenFlags::READ), attrs, barrier);
        }
        let mut st = FileState::new(slot);
        let read_attrs = if flags.contains(OpenFlags::READ) { attrs.as_mut() } else { &mut [] };
        fs.file_open(&mut st, path, flags.bits() as u16, read_attrs)?;
        let file = OpenFile { fs: self, st, barrier };
        Ok(FileHandle { file, attrs, buffers: core::marker::PhantomData })
    }

    #[inline(never)]
    fn finish_open<'a, 'buf, A: AsMut<[Attribute<'buf>]>>(
        &'a self, fs: &mut Fs<'s, S, N>, entry: &crate::file::OpenEntry,
        slot: usize, read: bool, mut attrs: A, barrier: FileBarrier<'s, S, N>,
    ) -> Result<FileHandle<'a, 's, 'buf, S, N, A>> {
        let mut st = FileState::new(slot);
        let read_attrs = if read { attrs.as_mut() } else { &mut [] };
        fs.open_contents(&mut st, entry, read_attrs)?;
        let file = OpenFile { fs: self, st, barrier };
        Ok(FileHandle { file, attrs, buffers: core::marker::PhantomData })
    }

    /// Write a whole file, replacing any previous contents.
    pub fn write_file<P: Path + ?Sized>(&self, path: &P, data: &[u8]) -> Result<()> {
        let mut f = self.open(path, OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNC)?;
        f.write(data)?;
        f.close()
    }

    /// Read a file into `buf`; returns the number of bytes read.
    pub fn read_file<P: Path + ?Sized>(&self, path: &P, buf: &mut [u8]) -> Result<usize> {
        let mut f = self.open(path, OpenFlags::READ)?;
        let n = f.read(buf)?;
        f.close()?;
        Ok(n)
    }

    /// Iterate a directory (including `.` and `..`).
    pub fn read_dir<P: Path + ?Sized>(&self, path: &P) -> Result<Dir<'_, 's, S, N>> {
        let path = path.as_ref();
        let mut fs = self.core()?;
        let mut slot = free_slot(&fs.slots)?;
        fs.dir_open(&mut slot, path)?;
        Ok(Dir { fs: self, slot })
    }

    /// Filesystem information.
    pub fn info(&self) -> Result<FsInfo> {
        self.core()?.fs_stat()
    }

    /// Estimate used blocks from the metadata thread and open handles.
    /// Shared blocks may count more than once. After an interrupted relocation,
    /// [`Self::traverse`] also reports the parent's reference to the replacement pair.
    pub fn used_blocks(&self) -> Result<u32> {
        self.core()?.fs_size()
    }

    /// Number of explicit bad-block reports from device program/erase calls
    /// since this mount, saturating at `u32::MAX`. Repeated reports count
    /// separately. Read or verification errors do not count.
    pub fn bad_blocks(&self) -> Result<u32> {
        Ok(self.core()?.dev.reports)
    }

    /// Visit each live block reference, including both directory references
    /// during relocation. Shared blocks can appear more than once.
    /// The visitor can query the mount or close handles. For a consistent
    /// inventory, keep file data, directory entries and open handles stable
    /// until the walk finishes. An error from the visitor stops it immediately.
    pub fn traverse(&self, mut f: impl FnMut(u32) -> Result<()>) -> Result<()> {
        let mut mounted = self;
        mounted.traverse_blocks(&mut f, true)
    }

    /// Finish pending recovery work, compact metadata above the compaction
    /// threshold and refill the allocator.
    pub fn gc(&self) -> Result<()> {
        self.core()?.gc()
    }

    /// Complete any pending recovery (orphans, moves) now.
    pub fn make_consistent(&self) -> Result<()> {
        self.core()?.mkconsistent()
    }

    /// Grow the filesystem to `block_count` blocks.
    pub fn grow(&self, block_count: u32) -> Result<()> {
        self.core()?.grow(block_count)
    }

    /// Unmount and shrink to `block_count` blocks without moving data.
    /// Completes pending recovery before checking the suffix. Returns
    /// [`Error::NotEmpty`] if the suffix contains a live block.
    /// The device can be shortened after this returns successfully.
    /// On error the mount is consumed and the original device is available
    /// to the caller for recovery at its full physical capacity.
    pub fn shrink(self, block_count: u32) -> Result<&'s mut S> {
        let mut fs = self.fs.into_inner();
        fs.shrink(block_count)?;
        Ok(fs.dev.inner.into_borrowed())
    }
}

fn free_slot(slots: &[Slot]) -> Result<usize> {
    slots.iter().position(Slot::available).ok_or(Error::NoMemory)
}

/// Attribute storage of a [`File`] opened without custom attributes; it
/// takes no space and lets the attribute code compile away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NoAttributes;

impl<'a> AsMut<[Attribute<'a>]> for NoAttributes {
    fn as_mut(&mut self) -> &mut [Attribute<'a>] {
        &mut []
    }
}

/// A file returned by [`Filesystem::open`]. With explicit attribute storage,
/// this also names a handle whose buffers share the mount borrow's lifetime.
pub type File<'a, 's, S, const N: usize, A = NoAttributes> = FileHandle<'a, 's, 'a, S, N, A>;

// The mount borrow, cursor and barrier are independent of attribute storage.
struct OpenFile<'a, 's, S: Storage, const N: usize> {
    fs: &'a Filesystem<'s, S, N>,
    st: FileState<S::Cache>,
    barrier: FileBarrier<'s, S, N>,
}

/// Builder for configuring how a file is opened on a [`Filesystem`].
/// Created by [`Filesystem::options`].
#[derive(Clone, Copy)]
pub struct OpenOptions<'a, 's, S: Storage, const N: usize> {
    fs: &'a Filesystem<'s, S, N>,
    flags: OpenFlags,
}

impl<'a, 's, S: Storage, const N: usize> OpenOptions<'a, 's, S, N> {
    fn new(fs: &'a Filesystem<'s, S, N>) -> Self {
        Self { fs, flags: OpenFlags::EMPTY }
    }

    #[inline(always)]
    fn flag(&mut self, bit: OpenFlags, enable: bool) -> &mut Self {
        if enable { self.flags |= bit; } else { self.flags = self.flags.without(bit); }
        self
    }

    #[inline(always)]
    fn effective_flags(&self) -> OpenFlags {
        if self.flags.contains(OpenFlags::EXCL) { self.flags | OpenFlags::CREATE } else { self.flags }
    }

    /// Set read access (`OpenFlags::READ`).
    pub fn read(&mut self, read: bool) -> &mut Self { self.flag(OpenFlags::READ, read) }
    /// Set write access (`OpenFlags::WRITE`).
    pub fn write(&mut self, write: bool) -> &mut Self { self.flag(OpenFlags::WRITE, write) }
    /// Set append mode (`OpenFlags::APPEND`).
    pub fn append(&mut self, append: bool) -> &mut Self { self.flag(OpenFlags::APPEND, append) }
    /// Truncate an existing file to zero length (`OpenFlags::TRUNC`).
    pub fn truncate(&mut self, truncate: bool) -> &mut Self { self.flag(OpenFlags::TRUNC, truncate) }
    /// Create the file if it does not already exist (`OpenFlags::CREATE`).
    pub fn create(&mut self, create: bool) -> &mut Self { self.flag(OpenFlags::CREATE, create) }
    /// Require creating a new file, failing with [`Error::Exists`] if it exists
    /// (`OpenFlags::CREATE | OpenFlags::EXCL`).
    pub fn create_new(&mut self, create_new: bool) -> &mut Self { self.flag(OpenFlags::EXCL, create_new) }
    /// Return the combined [`OpenFlags`] currently configured.
    pub fn flags(&self) -> OpenFlags { self.effective_flags() }

    /// Open the file at `path` with the configured options.
    #[inline(always)]
    pub fn open<P: Path + ?Sized>(&self, path: &P) -> Result<File<'a, 's, S, N>> {
        self.fs.open(path, self.effective_flags())
    }

    /// Open the file at `path` with the configured options and custom attributes.
    #[inline(always)]
    pub fn open_with_attributes<'buf, P: Path + ?Sized>(
        &self,
        path: &P,
        attrs: &'a mut [Attribute<'buf>],
    ) -> Result<FileHandle<'a, 's, 'buf, S, N, &'a mut [Attribute<'buf>]>> {
        self.fs.open_with_attributes(path, self.effective_flags(), attrs)
    }
}

impl<S: Storage, const N: usize> core::fmt::Debug for OpenOptions<'_, '_, S, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpenOptions").field("flags", &self.effective_flags()).finish()
    }
}

/// An open file. Dropping it closes it. Call [`Self::close`] to observe sync errors.
/// The handle borrows the mount for `'a`. Its attribute descriptors can point
/// to buffers with an independent lifetime `'buf`.
pub struct FileHandle<'a, 's, 'buf, S: Storage, const N: usize, A: AsMut<[Attribute<'buf>]>> {
    file: OpenFile<'a, 's, S, N>,
    attrs: A,
    buffers: core::marker::PhantomData<&'buf [u8]>,
}

impl<'a, 's, S: Storage, const N: usize> OpenFile<'a, 's, S, N> {
    #[inline]
    fn core(&self) -> Result<RefMut<'a, Fs<'s, S, N>>> {
        self.fs.core()
    }

    #[inline(never)]
    fn finish(&mut self, attrs: &[Attribute<'_>], end: FileEnd) -> Result<()> {
        self.fs.core()?.file_finish(&mut self.st, attrs, self.barrier, end)
    }

    fn write_fmt(&mut self, args: core::fmt::Arguments<'_>) -> Result<()> {
        struct Writer<'r, 'a, 's, S: Storage, const N: usize> {
            file: &'r mut OpenFile<'a, 's, S, N>,
            err: Option<Error>,
        }
        impl<S: Storage, const N: usize> core::fmt::Write for Writer<'_, '_, '_, S, N> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                match self.file.core() {
                    Ok(mut fs) => match fs.file_write(&mut self.file.st, s.as_bytes()) {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            self.err = Some(e);
                            Err(core::fmt::Error)
                        }
                    },
                    Err(e) => {
                        self.err = Some(e);
                        Err(core::fmt::Error)
                    }
                }
            }
        }
        let mut w = Writer { file: self, err: None };
        match core::fmt::Write::write_fmt(&mut w, args) {
            Ok(()) => Ok(()),
            Err(_) => Err(w.err.unwrap_or(Error::Other)),
        }
    }
}

impl<'a, 's, 'buf, S: Storage, const N: usize, A: AsMut<[Attribute<'buf>]>> FileHandle<'a, 's, 'buf, S, N, A> {
    /// Read up to `buf.len()` bytes.
    // Hosted callers share the cached read path across different buffer lengths.
    #[cfg_attr(not(target_os = "none"), inline(never))]
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.file.core()?.file_read(&mut self.file.st, buf, self.file.barrier)
    }

    /// Fill `buf` completely or fail with `Error::Corrupt` at end of file.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        if self.read(buf)? != buf.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Write all of `data`.
    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.file.core()?.file_write(&mut self.file.st, data)?;
        Ok(data.len())
    }

    /// Write all of `data`, returning `()`.
    #[inline(always)]
    pub fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.write(data).map(|_| ())
    }

    /// Write formatted arguments (supports `write!(file, ...)` and
    /// `writeln!(file, ...)` directly without extra imports).
    #[inline(always)]
    pub fn write_fmt(&mut self, args: core::fmt::Arguments<'_>) -> Result<()> {
        self.file.write_fmt(args)
    }

    /// Move the file position.
    pub fn seek(&mut self, to: SeekFrom) -> Result<u32> {
        self.file.core()?.file_seek(&mut self.file.st, to, self.file.barrier)
    }

    /// Current position.
    #[inline(always)]
    pub fn tell(&self) -> u32 {
        self.file.st.pos
    }

    /// Seek to the start.
    pub fn rewind(&mut self) -> Result<()> {
        self.seek(SeekFrom::Start(0)).map(|_| ())
    }

    /// Current size including unsynced writes.
    pub fn size(&self) -> Result<u32> {
        Ok(self.file.core()?.file_size(&self.file.st))
    }

    /// Truncate or zero-extend to `size` bytes, preserving the file position.
    /// Requests beyond the mounted file-size limit are rejected before writing.
    pub fn set_len(&mut self, size: u32) -> Result<()> {
        self.file.core()?.file_truncate(&mut self.file.st, size)
    }

    /// Make written data and attributes durable.
    pub fn sync(&mut self) -> Result<()> {
        self.file.finish(self.attrs.as_mut(), FileEnd::Sync)
    }

    /// Access the attributes configured at open time.
    pub fn attributes(&mut self) -> &mut [Attribute<'buf>] {
        self.file.st.expose_attributes();
        self.attrs.as_mut()
    }

    /// Sync and close.
    pub fn close(mut self) -> Result<()> {
        let r = self.close_inner();
        // A custom cache can own resources. Let its destructor run while
        // skipping the second sync; plain inline buffers need no drop.
        if core::mem::needs_drop::<(A, S::Cache)>() {
            self.file.st.slot = N;
        } else {
            core::mem::forget(self);
        }
        r
    }

    fn close_inner(&mut self) -> Result<()> {
        self.file.finish(self.attrs.as_mut(), FileEnd::Close)
    }
}

impl<'buf, S: Storage, const N: usize, A: AsMut<[Attribute<'buf>]>> Drop for FileHandle<'_, '_, 'buf, S, N, A> {
    fn drop(&mut self) {
        if !core::mem::needs_drop::<(A, S::Cache)>() || self.file.st.slot != N {
            let _ = self.close_inner();
        }
    }
}

/// An open directory iterator.
pub struct Dir<'a, 's, S: Storage, const N: usize> {
    fs: &'a Filesystem<'s, S, N>,
    slot: usize,
}

impl<S: Storage, const N: usize> Dir<'_, '_, S, N> {
    /// Read the next entry, or `None` at the end.
    pub fn read(&mut self) -> Result<Option<Info>> {
        // filled in place (see `Filesystem::stat`)
        let mut r = Ok(Some(Info::empty_directory()));
        if let Ok(Some(info)) = &mut r {
            match self.fill(info) {
                Ok(Bit::Yes) => {}
                Ok(Bit::No) => r = Ok(None),
                Err(e) => r = Err(e),
            }
        }
        r
    }

    fn fill(&mut self, info: &mut Info) -> Result<Bit> {
        self.fs.core()?.dir_read(&mut self.slot, info)
    }

    /// Reuse an entry buffer, such as [`Info::default()`].
    /// `Ok(true)` fills the buffer and `Ok(false)` reports the end of the directory.
    pub fn read_into(&mut self, info: &mut Info) -> Result<bool> {
        self.fill(info).map(Bit::is)
    }

    /// Position for [`Dir::seek`].
    pub fn tell(&self) -> Result<u32> {
        Ok(self.fs.core()?.sl(self.slot).write_size_or_dir_pos)
    }

    /// Return to a position from [`Dir::tell`].
    pub fn seek(&mut self, off: u32) -> Result<()> {
        self.fs.core()?.dir_seek(&mut self.slot, off)
    }

    /// Restart from the beginning.
    pub fn rewind(&mut self) -> Result<()> {
        self.fs.core()?.dir_rewind(&mut self.slot)
    }
}

impl<S: Storage, const N: usize> Iterator for Dir<'_, '_, S, N> {
    type Item = Result<Info>;
    fn next(&mut self) -> Option<Result<Info>> {
        self.read().transpose()
    }
}

impl<S: Storage, const N: usize> core::iter::FusedIterator for Dir<'_, '_, S, N> {}

impl<S: Storage, const N: usize> Drop for Dir<'_, '_, S, N> {
    fn drop(&mut self) {
        if let Ok(mut fs) = self.fs.core() {
            fs.sl(self.slot).release();
        }
    }
}

/// A writable mount keeps directory positions where a rename can update them.
/// On an immutable mount each iterator owns its position.
trait DirectorySlot {
    fn get<'a, S: Storage, const N: usize>(&'a mut self, fs: &'a mut Fs<'_, S, N>) -> &'a mut Slot;
}

impl DirectorySlot for usize {
    fn get<'a, S: Storage, const N: usize>(&'a mut self, fs: &'a mut Fs<'_, S, N>) -> &'a mut Slot {
        fs.sl(*self)
    }
}

impl DirectorySlot for Slot {
    fn get<'a, S: Storage, const N: usize>(&'a mut self, _: &'a mut Fs<'_, S, N>) -> &'a mut Slot {
        self
    }
}

impl<'s, S: Storage, const N: usize> Fs<'s, S, N> {
    #[inline(never)]
    fn dir_open(&mut self, cursor: &mut impl DirectorySlot, path: &[u8]) -> Result<()> {
        let mut m = MDir::NULL;
        let tag = self.find(&mut m, &mut { path })?;
        if tag.type3() != DIR {
            return Err(Error::NotDir);
        }
        self.directory_pair(&m.cursor, tag, &mut m.tail)?;
        self.fetch_tail(&mut m, false)?;
        let s = cursor.get(self);
        s.set_dir_cursor(&m, 0);
        s.write_size_or_dir_pos = 0;
        [s.head, s.size] = m.pair;
        Ok(())
    }

    fn dir_read(&mut self, cursor: &mut impl DirectorySlot, info: &mut Info) -> Result<Bit> {
        loop {
            let s = cursor.get(self);
            if s.write_size_or_dir_pos < 2 {
                info.set_dot(s.write_size_or_dir_pos);
                break;
            }
            if s.id == s.dir_count() {
                if !self.dir_advance(cursor)?.is() { return Ok(Bit::No); }
                continue;
            }
            let (m, id) = (s.dir_log(), s.id);
            let found = match self.get_info(&m, id as u32, info) {
                Ok(()) => true,
                Err(Error::NoEntry) => false,
                Err(e) => return Err(e),
            };
            cursor.get(self).id += 1;
            if found { break; }
        }
        cursor.get(self).write_size_or_dir_pos += 1;
        Ok(Bit::Yes)
    }

    /// The cursor is past its mdir's last entry: move to the directory's next
    /// mdir (`Bit::No` if there is none).
    fn dir_advance(&mut self, cursor: &mut impl DirectorySlot) -> Result<Bit> {
        let s = cursor.get(self);
        if !s.dir_split() {
            return Ok(Bit::No);
        }
        let log = s.dir_log();
        let mut tail = [0; 8];
        self.get(&log, RecordKey::TAIL, &mut tail)?;
        self.dir_fetch(cursor, pair_from(&tail))?;
        Ok(Bit::Yes)
    }

    fn dir_rewind(&mut self, cursor: &mut impl DirectorySlot) -> Result<()> {
        let pair = {
            let s = cursor.get(self);
            [s.head, s.size]
        };
        self.dir_fetch(cursor, pair)?;
        cursor.get(self).write_size_or_dir_pos = 0;
        Ok(())
    }

    fn dir_fetch(&mut self, cursor: &mut impl DirectorySlot, pair: [u32; 2]) -> Result<()> {
        let mut m = MDir::NULL;
        self.fetch(&mut m, pair)?;
        let s = cursor.get(self);
        s.set_dir_cursor(&m, 0);
        Ok(())
    }

    fn dir_seek(&mut self, cursor: &mut impl DirectorySlot, position: u32) -> Result<()> {
        if position < cursor.get(self).write_size_or_dir_pos {
            self.dir_rewind(cursor)?;
        }
        let root = self.root;
        let pending = self.gdisk;
        let s = cursor.get(self);
        s.write_size_or_dir_pos = s.write_size_or_dir_pos.max(position.min(2));
        loop {
            let s = cursor.get(self);
            if s.write_size_or_dir_pos == position { return Ok(()); }
            if s.id == s.dir_count() {
                if !self.dir_advance(cursor)?.is() { return Err(Error::Invalid); }
                continue;
            }
            // Positions count visible names. Both the superblock and a
            // pending move source occupy a physical ID without a position.
            if s.id == 0 && pair_eq(&s.pair, &root) {
                s.id += 1;
                continue;
            }
            let mut end = s.dir_count();
            if pending.has_move_here(s.pair) {
                let hidden = pending.tag.id() as u16;
                if s.id == hidden { s.id += 1; continue; }
                if s.id < hidden { end = end.min(hidden); }
            }
            let diff = u32::from(end - s.id).min(position - s.write_size_or_dir_pos);
            s.id += diff as u16;
            s.write_size_or_dir_pos += diff;
        }
    }
}
