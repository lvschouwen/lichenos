//! The service's own error type: no engine type leaks past the API.

use hadris_fs::ErrorKind;

/// Why a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// The capability does not cover the path or the right (the app-visible refusal).
    Denied,
    /// The path is malformed: not absolute, `.`/`..`, empty or oversize component, illegal character.
    BadPath,
    NotFound,
    Exists,
    NotADirectory,
    IsADirectory,
    NotEmpty,
    /// The volume is full.
    NoSpace,
    ReadOnly,
    /// A name or path component is too long.
    NameTooLong,
    /// Too many open files.
    TooManyOpen,
    /// The handle is stale, closed, or belongs to another capability.
    BadHandle,
    /// The volume is damaged or not FAT.
    Corrupt,
    /// The block device failed.
    Io,
    Unsupported,
    /// Any other engine refusal (invalid argument, busy, file too large).
    Invalid,
}

impl From<ErrorKind> for FsError {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::Io => Self::Io,
            ErrorKind::NotRecognized | ErrorKind::Corrupt => Self::Corrupt,
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::AlreadyExists => Self::Exists,
            ErrorKind::NotADirectory => Self::NotADirectory,
            ErrorKind::IsADirectory => Self::IsADirectory,
            ErrorKind::DirectoryNotEmpty => Self::NotEmpty,
            ErrorKind::NoSpace | ErrorKind::FileTooLarge => Self::NoSpace,
            ErrorKind::ReadOnly => Self::ReadOnly,
            ErrorKind::NameTooLong => Self::NameTooLong,
            ErrorKind::LimitExceeded => Self::TooManyOpen,
            ErrorKind::InvalidHandle => Self::BadHandle,
            ErrorKind::Unsupported => Self::Unsupported,
            _ => Self::Invalid,
        }
    }
}
