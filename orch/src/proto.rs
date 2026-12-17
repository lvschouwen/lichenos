//! One JSON line each way over the Unix socket; `wait` answers with a line per change.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Raised when a word or record changes meaning. A client and a daemon that differ say so instead of guessing.
pub const VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug)]
pub struct Request {
    pub v: u32,
    pub op: String,
    #[serde(default)]
    pub arg: Value,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub data: Value,
}

impl Reply {
    pub fn ok(data: Value) -> Reply {
        Reply { ok: true, error: String::new(), data }
    }
    pub fn err(e: impl Into<String>) -> Reply {
        Reply { ok: false, error: e.into(), data: Value::Null }
    }
}
