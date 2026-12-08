//! Errors and the exit codes every subcommand shares (stable, for wrappers):
//!
//! | code | meaning |
//! |------|---------|
//! | 0 | done; for a run: PASS |
//! | 1 | a run's verdict is FAIL, or a check found problems |
//! | 2 | usage or unreadable input |
//! | 3 | refused by a safety check (nothing was written) |
//! | 4 | the bench failed: ssh, esptool, a read-back mismatch |
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchError {
    Usage(String),
    Refused(String),
    Bench(String),
}

impl BenchError {
    pub fn exit_code(&self) -> i32 {
        match self {
            BenchError::Usage(_) => 2,
            BenchError::Refused(_) => 3,
            BenchError::Bench(_) => 4,
        }
    }
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BenchError::Usage(m) => write!(f, "usage: {m}"),
            BenchError::Refused(m) => write!(f, "refusing: {m}"),
            BenchError::Bench(m) => write!(f, "bench: {m}"),
        }
    }
}

impl std::error::Error for BenchError {}

pub type Result<T> = std::result::Result<T, BenchError>;

pub fn refused<T>(msg: impl Into<String>) -> Result<T> {
    Err(BenchError::Refused(msg.into()))
}

pub fn bench<T>(msg: impl Into<String>) -> Result<T> {
    Err(BenchError::Bench(msg.into()))
}

pub fn usage<T>(msg: impl Into<String>) -> Result<T> {
    Err(BenchError::Usage(msg.into()))
}

pub fn io(what: &str, e: std::io::Error) -> BenchError {
    BenchError::Bench(format!("{what}: {e}"))
}
