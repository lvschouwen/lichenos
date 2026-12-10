//! Immutable volumes share one cache among all open files and directories.

use super::{Filesystem, Path};
use crate::bd;
use crate::ctz;
use crate::dir::{Bit, MDir, StructureKind};
use crate::fs::Slot;
use crate::tag::{INLINE, NULL, REG};
use crate::{Attribute, Error, FsInfo, Info, Result, SeekFrom, Storage};

/// A read-only littlefs volume. Files and iterators borrow the mount and own
/// their positions. Opening a handle uses only the space for its cursor.
///
/// ```compile_fail
/// use littlefs::{ReadOnlyFilesystem, Storage};
/// fn erase_file<S: Storage>(fs: &ReadOnlyFilesystem<'_, S>) {
///     fs.remove("/config").unwrap();
/// }
/// ```
#[repr(transparent)]
pub struct ReadOnlyFilesystem<'s, S: Storage> {
    inner: Filesystem<'s, S, 0>,
}

impl<'s, S: Storage> ReadOnlyFilesystem<'s, S> {
    /// Mount and validate an existing volume using only device reads.
    pub fn mount(storage: &'s mut S) -> Result<Self> {
        Filesystem::mount_device(storage).map(|inner| Self { inner })
    }

    /// Release the exclusive storage borrow after the final handle is dropped.
    pub fn unmount(self) -> &'s mut S {
        self.inner.unmount()
    }

    /// Open a file for reading.
    pub fn open<P: Path + ?Sized>(&self, path: &P) -> Result<ReadOnlyFile<'_, 's, S>> {
        self.open_with_attributes(path, &mut [])
    }

    /// Open a file and read its configured attributes into the given buffers.
    /// A missing key leaves its buffer untouched. The file never retains the buffers.
    pub fn open_with_attributes<P: Path + ?Sized>(
        &self, path: &P, attrs: &mut [Attribute<'_>],
    ) -> Result<ReadOnlyFile<'_, 's, S>> {
        let mut path = path.as_ref();
        let mut fs = self.inner.core()?;
        let mut dir = MDir::NULL;
        let tag = fs.find(&mut dir, &mut path)?;
        if tag.type3() != REG { return Err(Error::IsDir); }
        let entry = tag.id();
        let mut w = [0; 2];
        let (source, size) = match fs.entry_structure(&dir, entry, &mut w)? {
            StructureKind::Inline => (FileSource { block: dir.pair[0], inline_offset: w[0] }, w[1]),
            StructureKind::Ctz if w[0] != INLINE => (FileSource { block: w[0], inline_offset: 0 }, w[1]),
            _ => return Err(Error::Corrupt),
        };
        fs.read_file_attrs(&dir, entry as u16, attrs)?;
        Ok(ReadOnlyFile { fs: self, source, size, pos: 0, block: NULL, off: S::BLOCK_SIZE })
    }

    /// Read up to the length of `buf` from the start of a file.
    pub fn read_file<P: Path + ?Sized>(&self, path: &P, buf: &mut [u8]) -> Result<usize> {
        self.open(path)?.read(buf)
    }

    /// Iterate a directory, including its dot entries.
    pub fn read_dir<P: Path + ?Sized>(&self, path: &P) -> Result<ReadOnlyDir<'_, 's, S>> {
        let path = path.as_ref();
        let mut cursor = Slot::FREE;
        self.inner.core()?.dir_open(&mut cursor, path)?;
        Ok(ReadOnlyDir { fs: self, cursor })
    }

    /// Look up a file or directory.
    pub fn stat<P: Path + ?Sized>(&self, path: &P) -> Result<Info> { self.inner.stat(path) }

    /// Look up a file or directory in a reusable buffer.
    pub fn stat_into<P: Path + ?Sized>(&self, path: &P, info: &mut Info) -> Result<()> {
        self.inner.stat_into(path, info)
    }

    /// Return whether the named entry exists.
    pub fn exists<P: Path + ?Sized>(&self, path: &P) -> Result<bool> { self.inner.exists(path) }

    /// Read an attribute and return its stored length.
    pub fn attribute<P: Path + ?Sized>(&self, path: &P, ty: u8, buf: &mut [u8]) -> Result<usize> {
        self.inner.attribute(path, ty, buf)
    }

    /// Return the mounted geometry and limits.
    pub fn info(&self) -> Result<FsInfo> { self.inner.info() }

    /// Estimate the number of used blocks, as in [`Filesystem::used_blocks`].
    pub fn used_blocks(&self) -> Result<u32> { self.inner.used_blocks() }

    /// Visit live block references. The visitor can issue reads on this mount.
    pub fn traverse(&self, visitor: impl FnMut(u32) -> Result<()>) -> Result<()> {
        self.inner.traverse(visitor)
    }
}

#[derive(Clone, Copy)]
struct FileSource {
    block: u32,
    // Inline bytes follow a metadata tag. Offset zero therefore identifies a CTZ head.
    inline_offset: u32,
}

/// An open file on an immutable volume. Its cursor stays valid when another
/// reader replaces the shared cache window.
pub struct ReadOnlyFile<'a, 's, S: Storage> {
    fs: &'a ReadOnlyFilesystem<'s, S>,
    source: FileSource,
    size: u32,
    pos: u32,
    block: u32,
    off: u32,
}

impl<S: Storage> ReadOnlyFile<'_, '_, S> {
    /// Read into `buf`, returning zero at EOF. On a device error, progress
    /// through earlier complete blocks is retained.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let fs = &mut *self.fs.inner.core()?;
        let n = buf.len().min(self.size.saturating_sub(self.pos) as usize);
        let mut out = bd::head_mut(buf, n);
        while !out.is_empty() {
            if self.off == S::BLOCK_SIZE {
                let mut off = self.pos;
                self.block = if self.source.inline_offset == 0 {
                    ctz::find(&mut fs.dev, &mut fs.rcache, self.source.block, self.size, &mut off)?
                } else {
                    off += self.source.inline_offset;
                    self.source.block
                };
                self.off = off;
            }
            let n = bd::read_file_block(&mut fs.dev, &mut fs.rcache, self.block, self.off, out)?;
            out = bd::tail_mut(out, n);
            self.off += n as u32;
            self.pos += n as u32;
        }
        Ok(n)
    }

    /// Fill the entire buffer or return [`Error::Corrupt`] at EOF.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        if self.read(buf)? == buf.len() { Ok(()) } else { Err(Error::Corrupt) }
    }

    /// Move the logical cursor. Reading beyond EOF returns zero.
    pub fn seek(&mut self, to: SeekFrom) -> Result<u32> {
        let pos = match to {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => self.pos.wrapping_add_signed(delta),
            SeekFrom::End(delta) => self.size.wrapping_add_signed(delta),
        };
        if pos > self.fs.inner.core()?.file_max { return Err(Error::Invalid); }
        let mut off = S::BLOCK_SIZE;
        if self.off < S::BLOCK_SIZE {
            let candidate = self.off.wrapping_add(pos.wrapping_sub(self.pos));
            // A forward seek stays past the block's CTZ links. A backward
            // seek checks that the logical position maps to this same offset.
            if candidate < S::BLOCK_SIZE && (pos >= self.pos || {
                let mut mapped = pos;
                ctz::index::<S>(&mut mapped);
                candidate == mapped
            }) {
                off = candidate;
            }
        }
        self.off = off;
        self.pos = pos;
        Ok(pos)
    }

    /// Return the logical byte position.
    pub fn tell(&self) -> u32 { self.pos }

    /// Return the file length in bytes.
    pub fn size(&self) -> u32 { self.size }

    /// Return to the start of the file.
    pub fn rewind(&mut self) { self.pos = 0; self.off = S::BLOCK_SIZE; }
}

/// An independent iterator over an immutable directory.
pub struct ReadOnlyDir<'a, 's, S: Storage> {
    fs: &'a ReadOnlyFilesystem<'s, S>,
    cursor: Slot,
}

impl<S: Storage> ReadOnlyDir<'_, '_, S> {
    /// Read one entry.
    pub fn read(&mut self) -> Result<Option<Info>> {
        let mut info = Info::empty_directory();
        match self.fs.inner.core()?.dir_read(&mut self.cursor, &mut info)? {
            Bit::Yes => Ok(Some(info)),
            Bit::No => Ok(None),
        }
    }

    /// Reuse an entry buffer, such as [`Info::default()`].
    /// `Ok(true)` fills the buffer and `Ok(false)` reports the end of the directory.
    pub fn read_into(&mut self, info: &mut Info) -> Result<bool> {
        self.fs.inner.core()?.dir_read(&mut self.cursor, info).map(Bit::is)
    }

    /// Return the directory position for [`Self::seek`].
    pub fn tell(&self) -> u32 { self.cursor.write_size_or_dir_pos }

    /// Move to the given directory position.
    pub fn seek(&mut self, pos: u32) -> Result<()> {
        self.fs.inner.core()?.dir_seek(&mut self.cursor, pos)
    }

    /// Restart iteration from the beginning.
    pub fn rewind(&mut self) -> Result<()> { self.fs.inner.core()?.dir_rewind(&mut self.cursor) }
}

impl<S: Storage> Iterator for ReadOnlyDir<'_, '_, S> {
    type Item = Result<Info>;
    fn next(&mut self) -> Option<Self::Item> { self.read().transpose() }
}

impl<S: Storage> core::iter::FusedIterator for ReadOnlyDir<'_, '_, S> {}
