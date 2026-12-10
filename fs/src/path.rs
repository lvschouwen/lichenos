//! Path rules and the scope check. The scope check is lexical on purpose: FAT has no symlinks, `.` and `..` are
//! refused outright (real `..` entries exist in subdirectories), so a path that is lexically under a prefix
//! resolves under it. An 8.3 alias of a long name is a different spelling, so it is simply out of scope.

use crate::error::FsError;

/// Longest absolute path in bytes.
pub const MAX_PATH: usize = 255;
/// Longest path component in bytes (FAT long names are 255 UTF-16 units; longer UTF-8 forms are not addressable).
pub const NAME_MAX: usize = 255;

/// Characters FAT cannot hold in a name, plus the separator handled by the splitter.
const ILLEGAL: &[char] = &['\\', ':', '*', '?', '"', '<', '>', '|'];

/// The components of an absolute path. `"/"` has none.
pub(crate) fn components(path: &str) -> Result<impl Iterator<Item = &str>, FsError> {
    validate(path)?;
    Ok(path[1..].split('/').filter(|c| !c.is_empty()))
}

/// Checks the whole path: absolute, bounded, no empty, `.`, `..`, control or FAT-illegal components.
pub(crate) fn validate(path: &str) -> Result<(), FsError> {
    if path.len() > MAX_PATH || !path.starts_with('/') {
        return Err(FsError::BadPath);
    }
    if path == "/" {
        return Ok(());
    }
    for c in path[1..].split('/') {
        if c.is_empty() || c == "." || c == ".." {
            return Err(FsError::BadPath);
        }
        if c.len() > NAME_MAX {
            return Err(FsError::NameTooLong);
        }
        if c.chars().any(|ch| ch.is_control() || ILLEGAL.contains(&ch)) {
            return Err(FsError::BadPath);
        }
    }
    Ok(())
}

/// A validated path prefix in a fixed buffer (no allocator). `"/"` is the whole volume.
#[derive(Clone, Copy)]
pub struct Prefix {
    buf: [u8; MAX_PATH],
    len: usize,
}

impl Prefix {
    /// Validates `path` (no trailing slash except the root).
    pub fn new(path: &str) -> Result<Self, FsError> {
        validate(path)?;
        let mut buf = [0u8; MAX_PATH];
        buf[..path.len()].copy_from_slice(path.as_bytes());
        Ok(Self { buf, len: path.len() })
    }

    pub fn as_str(&self) -> &str {
        // Only ever filled from a &str in new().
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("/")
    }

    fn depth(&self) -> usize {
        components(self.as_str()).map_or(0, Iterator::count)
    }

    /// Whether `path` is the prefix directory itself or below it, component by component, ASCII case-insensitive
    /// (the engine folds ASCII only, so this matches what the volume treats as the same name).
    pub fn covers(&self, path: &str) -> bool {
        self.covers_with(path, false)
    }

    /// As [`Self::covers`], byte-exact when `exact` (a case-sensitive volume such as LittleFS: `/DATA` is not `/data`).
    pub fn covers_with(&self, path: &str, exact: bool) -> bool {
        let Ok(mut have) = components(path) else { return false };
        let Ok(want) = components(self.as_str()) else { return false };
        want.into_iter().all(|w| have.next().is_some_and(|h| if exact { h == w } else { h.eq_ignore_ascii_case(w) }))
    }

    /// Whether `path` is strictly below the prefix (not the prefix directory itself). Mutations of the prefix
    /// directory itself are refused: the capability's root must not vanish or move.
    pub fn covers_below(&self, path: &str) -> bool {
        self.covers_below_with(path, false)
    }

    pub fn covers_below_with(&self, path: &str, exact: bool) -> bool {
        self.covers_with(path, exact) && components(path).map_or(0, Iterator::count) > self.depth()
    }
}

impl core::fmt::Debug for Prefix {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Prefix").field(&self.as_str()).finish()
    }
}
