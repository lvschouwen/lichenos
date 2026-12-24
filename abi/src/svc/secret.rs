//! The app secret service (#772, `id::SECRET`): the credentials an app keeps for itself, in a namespace the kernel attests.
//! Every operation needs `cap::APP_SECRETS` (`manifest::op_needs`) and works on the caller's own namespace only: there is
//! no field that names another app's. Pure logic of the rules is `kcore::secrets`; this is the wire.
//!
//! **What persists.** `Persist::Persistent` keeps a secret sealed in internal flash (`kcore::secretstore`) for an app
//! whose running image the kernel vouches for: a system app, or a card app installed from a signed package. Any other app
//! gets `ENOTSUP` and keeps secrets for the session only; `Info` says which. A plaintext copy on the card is never an
//! option. Errors are errnos on the call: `EPERM` (no capability), `EINVAL` (a key or value size), `ENOENT` (no such
//! secret; another app's is the same answer), `ENOSPC` (the app's quota or the store is full), `ENOTSUP` (no persistence
//! for this app), `EAGAIN` (too many flash writes: later), `EIO` (the store could not be read or written, now or when the
//! app started: whether the secret is there is not known), `ENOTVOUCHED` (`Get`, `Delete`: no such secret for this copy of
//! the app, but something is kept under the app's name; install the app again from its package).
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Key and value limits on the wire (a message carries at most 240 bytes).
pub const KEY_MAX: usize = 32;
pub const VALUE_MAX: usize = 192;

pub mod op {
    pub const INFO: u16 = 1;
    pub const PUT: u16 = 2;
    pub const GET: u16 = 3;
    pub const DELETE: u16 = 4;
    /// System apps only: everything a removed or cleared card app kept.
    pub const PURGE: u16 = 5;
}

wire_enum! {
    pub enum Persist {
        /// Kept until reboot or until the app is removed or cleared.
        Session = 0,
        /// Kept across reboots (`ENOTSUP` for an app the kernel cannot vouch for).
        Persistent = 1,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    /// How many secrets the caller holds and whether it may persist them.
    Info,
    Put {
        key: &'a str,
        value: &'a [u8],
        persist: Persist,
    },
    Get {
        key: &'a str,
    },
    Delete {
        key: &'a str,
    },
    /// Forget every secret of the card app `app` (it was removed or its data cleared). `EPERM` for anything but a system app.
    Purge {
        app: &'a str,
    },
}

fn key_ok(k: &str) -> WireResult<()> {
    if k.is_empty() || k.len() > KEY_MAX {
        Err(WireError::BadValue)
    } else {
        Ok(())
    }
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Put { .. } => op::PUT,
            Request::Get { .. } => op::GET,
            Request::Delete { .. } => op::DELETE,
            Request::Purge { .. } => op::PURGE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info => Ok(()),
            Request::Put { key, value, persist } => {
                key_ok(key)?;
                w.str(key, KEY_MAX)?;
                persist.put(w)?;
                w.bytes(value, VALUE_MAX)
            }
            Request::Get { key } | Request::Delete { key } => {
                key_ok(key)?;
                w.str(key, KEY_MAX)
            }
            Request::Purge { app } => {
                key_ok(app)?;
                w.str(app, KEY_MAX)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Request::Info,
            op::PUT => {
                let key = r.str(KEY_MAX)?;
                key_ok(key)?;
                Request::Put { key, persist: Persist::get(r)?, value: r.bytes(VALUE_MAX)? }
            }
            op::GET | op::DELETE => {
                let key = r.str(KEY_MAX)?;
                key_ok(key)?;
                if op == op::GET {
                    Request::Get { key }
                } else {
                    Request::Delete { key }
                }
            }
            op::PURGE => {
                let app = r.str(KEY_MAX)?;
                key_ok(app)?;
                Request::Purge { app }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::SECRET, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    /// The caller's secrets held, and whether it may persist (false: session only).
    Info {
        held: u8,
        persistent: bool,
    },
    Stored,
    /// The secret's value.
    Value {
        data: &'a [u8],
    },
    Deleted,
    /// How many secrets a `Purge` removed.
    Purged {
        count: u8,
    },
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info { .. } => op::INFO,
            Reply::Stored => op::PUT,
            Reply::Value { .. } => op::GET,
            Reply::Deleted => op::DELETE,
            Reply::Purged { .. } => op::PURGE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info { held, persistent } => {
                w.u8(held)?;
                w.bool(persistent)
            }
            Reply::Stored | Reply::Deleted => Ok(()),
            Reply::Value { data } => w.bytes(data, VALUE_MAX),
            Reply::Purged { count } => w.u8(count),
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Reply::Info { held: r.u8()?, persistent: r.bool()? },
            op::PUT => Reply::Stored,
            op::GET => Reply::Value { data: r.bytes(VALUE_MAX)? },
            op::DELETE => Reply::Deleted,
            op::PURGE => Reply::Purged { count: r.u8()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::SECRET, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::Put { key: "k", value: b"v", persist: Persist::Session },
                Request::Put { key: "a key", value: &[7; VALUE_MAX], persist: Persist::Persistent },
                Request::Get { key: "k" },
                Request::Delete { key: "k" },
                Request::Purge { app: "meshcore" },
            ]
        );
        assert!((op::INFO..=op::PURGE).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info { held: 3, persistent: false },
                Reply::Stored,
                Reply::Value { data: b"secret" },
                Reply::Value { data: &[] },
                Reply::Deleted,
                Reply::Purged { count: 2 },
            ]
        );
        assert!((op::INFO..=op::PURGE).all(|o| ops[o as usize]));
    }

    #[test]
    fn sizes_are_bounded_on_both_sides() {
        let mut buf = [0u8; 256];
        let long = "k".repeat(KEY_MAX + 1);
        for bad in [Request::Get { key: "" }, Request::Delete { key: &long }] {
            assert_eq!(bad.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue));
        }
        let big = [0u8; VALUE_MAX + 1];
        assert!(Request::Put { key: "k", value: &big, persist: Persist::Session }
            .put_body(&mut Writer::new(&mut buf))
            .is_err());
        assert!(Reply::Value { data: &big }.put_body(&mut Writer::new(&mut buf)).is_err());
    }
}
