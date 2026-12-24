//! The service's own error type: no engine type leaks past the API.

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
    /// A write that starts more than `GAP_MAX` past the end of the file.
    TooFar,
    /// A part of a long copy is done and the request itself is not: ask again (`COPY_MAX`).
    InProgress,
    ReadOnly,
    /// A name or path component is too long.
    NameTooLong,
    /// Too many open files.
    TooManyOpen,
    /// The handle is stale, closed, or belongs to another capability.
    BadHandle,
    /// The volume is damaged or not of the backend's format.
    Corrupt,
    /// The block device failed.
    Io,
    Unsupported,
    /// Any other engine refusal (invalid argument, busy, file too large).
    Invalid,
}
