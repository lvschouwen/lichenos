//! The proc service, protocol version 1 (#624): starting and ending processes. Spawn is a service, not a syscall:
//! the process manager checks the caller's manifest, loads the image (refusing an ABI version it does not accept,
//! `version::accepts`) and answers with the new pid. WAIT blocks until the process ends; a caller may wait for and
//! kill only processes it spawned.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 1;
/// Longest app name in bytes (as in its manifest).
pub const NAME_MAX: usize = 32;

pub mod op {
    pub const SPAWN: u16 = 1;
    pub const WAIT: u16 = 2;
    pub const KILL: u16 = 3;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    /// Start app `name` with `arg` in its a0.
    Spawn {
        name: &'a str,
        arg: u32,
    },
    Wait {
        pid: u32,
    },
    Kill {
        pid: u32,
    },
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Spawn { .. } => op::SPAWN,
            Request::Wait { .. } => op::WAIT,
            Request::Kill { .. } => op::KILL,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Spawn { name, arg } => {
                w.str(name, NAME_MAX)?;
                w.u32(arg)
            }
            Request::Wait { pid } | Request::Kill { pid } => w.u32(pid),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::SPAWN => Request::Spawn { name: r.str(NAME_MAX)?, arg: r.u32()? },
            op::WAIT => Request::Wait { pid: r.u32()? },
            op::KILL => Request::Kill { pid: r.u32()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::PROC, VERSION_MIN, VERSION, Kind::Request);

wire_enum! {
    /// Why the kernel ended a process (WAIT's `Killed`).
    pub enum EndReason {
        /// It faulted (an access outside its regions, an illegal instruction).
        Fault = 1,
        /// Its CPU budget ran out (#708).
        Budget = 2,
        /// KILL by its parent, or the system.
        Killed = 3,
        /// It broke a kernel rule (a bad syscall pattern the kernel ends rather than answers).
        Violation = 4,
    }
}

/// WAIT's reply is one of two shapes on the wire: a tag u8 (0 exited, 1 killed) then the code i32 or the reason u8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Spawned {
        pid: u32,
    },
    /// The process called EXIT with `code`, whatever its sign: a negative code is the app's own, never the kernel's.
    Exited {
        code: i32,
    },
    /// The kernel ended it.
    Killed {
        reason: EndReason,
    },
    /// KILL was accepted; WAIT reports the end.
    KillSent,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Spawned { .. } => op::SPAWN,
            Reply::Exited { .. } | Reply::Killed { .. } => op::WAIT,
            Reply::KillSent => op::KILL,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Spawned { pid } => w.u32(pid),
            Reply::Exited { code } => {
                w.u8(0)?;
                w.i32(code)
            }
            Reply::Killed { reason } => {
                w.u8(1)?;
                reason.put(w)
            }
            Reply::KillSent => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::SPAWN => Reply::Spawned { pid: r.u32()? },
            op::WAIT => match r.u8()? {
                0 => Reply::Exited { code: r.i32()? },
                1 => Reply::Killed { reason: EndReason::get(r)? },
                _ => return Err(WireError::BadValue),
            },
            op::KILL => Reply::KillSent,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::PROC, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_all() {
        let ops = check_payload!(
            Request,
            &[
                Request::Spawn { name: "meshcore", arg: 0 },
                Request::Spawn { name: "a-name-of-exactly-thirty-two-byt", arg: u32::MAX },
                Request::Wait { pid: 4 },
                Request::Kill { pid: 4 },
            ]
        );
        assert!((op::SPAWN..=op::KILL).all(|o| ops[o as usize]));
        let ops = check_payload!(
            Reply,
            &[
                Reply::Spawned { pid: 9 },
                Reply::Exited { code: -14 },
                Reply::Exited { code: 77 },
                Reply::Killed { reason: EndReason::Fault },
                Reply::Killed { reason: EndReason::Budget },
                Reply::KillSent,
            ]
        );
        assert!((op::SPAWN..=op::KILL).all(|o| ops[o as usize]));
    }

    #[test]
    fn an_apps_negative_exit_is_not_a_kill() {
        use crate::msg::{decode, encode, MSG_MAX};
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Reply::Exited { code: -14 }, 1, &mut buf).unwrap();
        assert_eq!(decode::<Reply>(&buf[..n]).unwrap().1, Ok(Reply::Exited { code: -14 }));
        let m = encode(&Reply::Killed { reason: EndReason::Fault }, 1, &mut buf).unwrap();
        assert_ne!(n, m);
        assert_eq!(decode::<Reply>(&buf[..m]).unwrap().1, Ok(Reply::Killed { reason: EndReason::Fault }));
    }
}
