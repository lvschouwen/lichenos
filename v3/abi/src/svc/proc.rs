//! The proc service, protocol version 1 (#624): starting and ending processes. Spawn is a service, not a syscall:
//! the process manager checks the caller's manifest, loads the image (refusing an ABI version it does not accept,
//! `version::accepts`) and answers with the new pid. WAIT blocks until the process ends; a caller may wait for and
//! kill only processes it spawned.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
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
payload!(Request<'a>, id::PROC, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Spawned {
        pid: u32,
    },
    /// EXIT's code, or a negative error code when the kernel ended it (a fault, the cycle budget, a kill).
    Exited {
        code: i32,
    },
    Killed,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Spawned { .. } => op::SPAWN,
            Reply::Exited { .. } => op::WAIT,
            Reply::Killed => op::KILL,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Spawned { pid } => w.u32(pid),
            Reply::Exited { code } => w.i32(code),
            Reply::Killed => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        Ok(match op {
            op::SPAWN => Reply::Spawned { pid: r.u32()? },
            op::WAIT => Reply::Exited { code: r.i32()? },
            op::KILL => Reply::Killed,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::PROC, VERSION, Kind::Reply);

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
            &[Reply::Spawned { pid: 9 }, Reply::Exited { code: -14 }, Reply::Exited { code: 77 }, Reply::Killed]
        );
        assert!((op::SPAWN..=op::KILL).all(|o| ops[o as usize]));
    }
}
