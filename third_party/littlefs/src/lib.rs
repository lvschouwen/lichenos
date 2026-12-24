//! A compact, allocation-free littlefs (v2.0 and v2.1 on-disk formats) in safe Rust.
//!
//! * Geometry is part of the [`Storage`] type, so alignment arithmetic is
//!   resolved at compile time and invalid configurations do not compile.
//! * No heap: caches are inline buffers, file caches live in the [`File`]
//!   handle itself.
//! * Handles borrow the [`Filesystem`]; several may be open at once (up to the
//!   `N` slot capacity) and the borrow checker prevents unmounting while any
//!   handle is alive.
//!
//! ```
//! use littlefs::{Filesystem, OpenFlags, ram::RamStorage};
//!
//! let mut image = [0u8; 512 * 32];
//! let mut flash = RamStorage::<512>::new(&mut image);
//! Filesystem::<_>::format(&mut flash).unwrap();
//! let fs = Filesystem::<_>::mount(&mut flash).unwrap();
//! fs.write_file("/hello", b"world").unwrap();
//! let mut buf = [0; 8];
//! let mut f = fs.open("/hello", OpenFlags::READ).unwrap();
//! assert_eq!(f.read(&mut buf).unwrap(), 5);
//! ```
#![no_std]
#![cfg_attr(doctest, doc = include_str!("../README.md"))]
#![deny(unsafe_code)]

#[cfg(test)]
extern crate std;

mod api;
mod bd;
mod blocks;
mod count;
mod ctz;
mod dir;
mod file;
mod fs;
#[cfg(feature = "migrate")]
mod migrate;
mod ops;
mod search;
pub mod ram;
mod tag;

pub use search::FreeMap;
pub use api::{BlockCount, DirPlace, FileId, Volume, Dir, File, FileHandle, Filesystem, NoAttributes, OpenOptions, Path, ReadOnlyDir, ReadOnlyFile, ReadOnlyFilesystem};

/// Errors, numbered like the C implementation's negative error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum Error {
    /// Unspecified failure. Its value also closes the discriminant range at
    /// -1, so `Result<(), Error>` encodes `Ok` as 0 like C's `int` returns
    /// (testable with a single `cbz`).
    Other = -1,
    /// Error during device operation.
    Io = -5,
    /// Corrupted metadata, or a bad block reported by the device.
    Corrupt = -84,
    /// No directory entry.
    NoEntry = -2,
    /// Entry already exists.
    Exists = -17,
    /// Entry is not a directory.
    NotDir = -20,
    /// Entry is a directory.
    IsDir = -21,
    /// Directory is not empty.
    NotEmpty = -39,
    /// Bad file handle (e.g. writing a read-only file).
    BadFile = -9,
    /// File too large.
    FileTooBig = -27,
    /// Invalid parameter.
    Invalid = -22,
    /// No space left on device.
    NoSpace = -28,
    /// No free handle slot.
    NoMemory = -12,
    /// No such attribute.
    NoAttribute = -61,
    /// File name too long.
    NameTooLong = -36,
}

impl ::core::fmt::Display for Error {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        let msg = match self {
            Self::Other => "unspecified littlefs error",
            Self::Io => "device I/O error",
            Self::Corrupt => "corrupted metadata or bad block",
            Self::NoEntry => "no such file or directory",
            Self::Exists => "entry already exists",
            Self::NotDir => "not a directory",
            Self::IsDir => "is a directory",
            Self::NotEmpty => "directory not empty",
            Self::BadFile => "bad file descriptor or mode",
            Self::FileTooBig => "file too large",
            Self::Invalid => "invalid argument",
            Self::NoSpace => "no space left on device",
            Self::NoMemory => "no free handle slot",
            Self::NoAttribute => "attribute not found",
            Self::NameTooLong => "file name too long",
        };
        f.write_str(msg)
    }
}

impl ::core::error::Error for Error {}

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = ::core::result::Result<T, E>;

/// Fixed-size byte buffer used for caches; implemented for every `[u8; N]`.
/// Its shared and mutable views both contain exactly [`Self::SIZE`] bytes.
pub trait Buffer: AsRef<[u8]> + AsMut<[u8]> {
    /// Buffer length in bytes.
    const SIZE: usize;
    /// A buffer filled with `byte`.
    fn filled(byte: u8) -> Self;
}

impl<const N: usize> Buffer for [u8; N] {
    const SIZE: usize = N;
    #[inline(always)]
    fn filled(byte: u8) -> Self {
        [byte; N]
    }
}

/// On-disk format used for new volumes and metadata commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum DiskVersion {
    /// Original v2 format, for devices sharing media with v2.0 readers.
    V2_0 = 0x0002_0000,
    /// Includes forward CRCs to detect interrupted metadata programs.
    V2_1 = 0x0002_0001,
}

/// A block device together with its (compile-time) geometry and limits.
///
/// Reads and programs are always aligned to `READ_SIZE` / `PROG_SIZE`.
/// `prog` and `erase` may return [`Error::Corrupt`] to report a bad block.
pub trait Storage {
    /// Highest format accepted at mount and the version written by format.
    /// Mounting an older volume preserves its version until consistency work
    /// upgrades its superblock.
    const DISK_VERSION: DiskVersion = DiskVersion::V2_1;
    /// Minimum read unit in bytes.
    const READ_SIZE: u32;
    /// Minimum program unit in bytes.
    const PROG_SIZE: u32;
    /// Erase block size in bytes (>= 128).
    const BLOCK_SIZE: u32;
    /// Erase cycles before a metadata pair is moved for wear levelling;
    /// 0 disables block-level wear levelling.
    const BLOCK_CYCLES: u32 = 0;
    /// Maximum file name length in bytes. Values above 255 require the
    /// `long-names` feature. The on-disk limit is 1022.
    const NAME_MAX: u32 = 255;
    /// Maximum file size in bytes (<= 2^31 - 1).
    const FILE_MAX: u32 = 0x7fff_ffff;
    /// Maximum custom attribute size in bytes (<= 1022).
    const ATTR_MAX: u32 = 1022;
    /// Upper bound for metadata pair usage; must divide `BLOCK_SIZE`.
    const METADATA_MAX: u32 = Self::BLOCK_SIZE;
    /// Maximum inline file size; 0 disables inline files.
    const INLINE_MAX: u32 = min3(
        Self::Cache::SIZE as u32,
        Self::ATTR_MAX,
        Self::METADATA_MAX / 8,
    );
    /// Metadata compaction threshold used by `gc`; 0 = 7/8 of a block,
    /// `u32::MAX` disables gc compaction.
    const COMPACT_THRESH: u32 = 0;
    /// Cache buffer: a multiple of the read/program sizes dividing the block size.
    type Cache: Buffer;
    /// Nonempty scratch bitmap for scanning live blocks. Each byte covers eight blocks.
    type Lookahead: Buffer;

    /// Number of erase blocks, or 0 to take the count from the superblock.
    fn block_count(&self) -> u32;
    /// Read `buf.len()` bytes at `off` in `block`.
    fn read(&mut self, block: u32, off: u32, buf: &mut [u8]) -> Result<()>;
    /// Program previously erased bytes.
    fn prog(&mut self, block: u32, off: u32, data: &[u8]) -> Result<()>;
    /// Erase a block.
    fn erase(&mut self, block: u32) -> Result<()>;
    /// Make all previous programs durable.
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

const fn min3(a: u32, b: u32, c: u32) -> u32 {
    let m = if a < b { a } else { b };
    if m < c { m } else { c }
}

/// Entry type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
    /// Regular file.
    File,
    /// Directory.
    Dir,
}

/// Maximum name length supported by [`Info`].
#[cfg(not(feature = "long-names"))]
pub const NAME_MAX: usize = 255;
/// Maximum name length supported by [`Info`] with the `long-names` feature.
#[cfg(feature = "long-names")]
pub const NAME_MAX: usize = 1022;

#[cfg(not(feature = "long-names"))]
type NameLength = u8;
#[cfg(feature = "long-names")]
type NameLength = u16;

/// Directory entry / stat information.
#[derive(Clone)]
#[repr(C)]
pub struct Info {
    // Keep the fixed-size header together ahead of the variable-length name.
    size: u32,
    regular: bool,
    len: NameLength,
    name: [u8; NAME_MAX],
}

impl Info {
    pub(crate) const fn empty_directory() -> Self {
        Info { regular: false, size: 0, len: 0, name: [0; NAME_MAX] }
    }

    fn set_dot(&mut self, position: u32) {
        self.size = 0;
        self.regular = false;
        self.name[0] = b'.';
        self.name[1] = b'.';
        self.len = (position + 1) as NameLength;
    }

    fn set_root(&mut self) {
        self.size = 0;
        self.regular = false;
        self.name[0] = b'/';
        self.len = 1;
    }
    /// Entry type.
    pub fn file_type(&self) -> FileType {
        if self.regular { FileType::File } else { FileType::Dir }
    }
    /// True for directories.
    pub fn is_dir(&self) -> bool {
        !self.regular
    }
    /// File size in bytes (0 for directories).
    pub fn size(&self) -> u32 {
        self.size
    }
    /// Raw name bytes.
    pub fn name_bytes(&self) -> &[u8] {
        bd::head(&self.name, self.len as usize)
    }
    /// Name as UTF-8, if valid.
    pub fn name(&self) -> Option<&str> {
        ::core::str::from_utf8(self.name_bytes()).ok()
    }
}

impl Default for Info {
    fn default() -> Self { Self::empty_directory() }
}

impl ::core::fmt::Debug for Info {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        f.debug_struct("Info")
            .field("type", &self.file_type())
            .field("size", &self.size)
            .field("name", &self.name())
            .finish()
    }
}

/// Filesystem-wide information.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FsInfo {
    /// On-disk version (major << 16 | minor).
    pub disk_version: u32,
    /// Block size.
    pub block_size: u32,
    /// Block count.
    pub block_count: u32,
    /// Maximum name length.
    pub name_max: u32,
    /// Maximum file size.
    pub file_max: u32,
    /// Maximum attribute size.
    pub attr_max: u32,
}

/// File open flags (combine with `|`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OpenFlags(u32);

impl OpenFlags {
    /// Empty flag set.
    pub const EMPTY: Self = Self(0);
    /// Open for reading.
    pub const READ: Self = Self(1);
    /// Open for writing.
    pub const WRITE: Self = Self(2);
    /// Open for reading and writing.
    pub const RDWR: Self = Self(3);
    /// Create if missing.
    pub const CREATE: Self = Self(0x100);
    /// Fail if it exists (with `CREATE`).
    pub const EXCL: Self = Self(0x200);
    /// Truncate to zero length.
    pub const TRUNC: Self = Self(0x400);
    /// Every write appends.
    pub const APPEND: Self = Self(0x800);
    /// Raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// True when no flag bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Test whether all bits of `o` are set.
    pub const fn contains(self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }
    /// Return `self` with all bits of `o` cleared.
    pub const fn without(self, o: Self) -> Self {
        Self(self.0 & !o.0)
    }
}

impl ::core::ops::BitOr for OpenFlags {
    type Output = Self;
    #[inline(always)]
    fn bitor(self, o: Self) -> Self {
        Self(self.0 | o.0)
    }
}

impl ::core::ops::BitOrAssign for OpenFlags {
    #[inline(always)]
    fn bitor_assign(&mut self, o: Self) {
        self.0 |= o.0;
    }
}

impl ::core::ops::BitAnd for OpenFlags {
    type Output = Self;
    #[inline(always)]
    fn bitand(self, o: Self) -> Self {
        Self(self.0 & o.0)
    }
}

impl ::core::ops::BitAndAssign for OpenFlags {
    #[inline(always)]
    fn bitand_assign(&mut self, o: Self) {
        self.0 &= o.0;
    }
}

/// Seek origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SeekFrom {
    /// From the start.
    Start(u32),
    /// Relative to the current position.
    Current(i32),
    /// Relative to the end.
    End(i32),
}

/// A custom attribute kept in sync with an open file: read at open (when
/// readable) and written on every sync (when writable), like C's
/// `lfs_file_config::attrs`.
pub struct Attribute<'a> {
    /// Attribute type (0..=255).
    pub ty: u8,
    /// Attribute contents; its length is the attribute size.
    pub buf: &'a mut [u8],
}
