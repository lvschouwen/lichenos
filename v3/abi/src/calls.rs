//! The syscall table (#624): per number, its arguments, result kind and feature group. The kernel's dispatch and
//! v3/docs/abi.md follow this table (a C header, when there is one, is generated from it); the tests keep it dense and
//! consistent with `sys`.
use crate::sys;
use crate::version::feat;

/// How a syscall returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    /// a0: a value >= 0, or an error code in [-4095, -1].
    Value,
    /// a0 a value >= 0 or an error; a1 unused. The value is a handle (> 0).
    Handle,
    /// a0 = low word, a1 = high word of a u64; never fails, so a0 is never read as an error. Call it through
    /// `syscall6`: the three-argument `syscall` does not read a1 back.
    Pair,
    /// Never returns (EXIT).
    NoReturn,
}

#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub nr: usize,
    pub name: &'static str,
    /// Arguments used, a0 upwards (at most 6).
    pub args: u8,
    pub ret: Ret,
    pub feature: u32,
}

const fn c(nr: usize, name: &'static str, args: u8, ret: Ret, feature: u32) -> Call {
    Call { nr, name, args, ret, feature }
}

use Ret::*;
/// Indexed by number.
pub const TABLE: [Call; sys::COUNT] = [
    c(sys::EXIT, "exit(code)", 1, NoReturn, feat::BASE),
    c(sys::WRITE, "write(ptr, len)", 2, Value, feat::BASE),
    c(sys::YIELD, "yield()", 0, Value, feat::BASE),
    c(sys::TICKS, "ticks()", 0, Value, feat::BASE),
    c(sys::SBRK, "sbrk(incr)", 1, Value, feat::BASE),
    c(sys::HANDLE_OPEN, "handle_open(kind)", 1, Handle, feat::BASE),
    c(sys::HANDLE_USE, "handle_use(h)", 1, Value, feat::BASE),
    c(sys::HANDLE_CLOSE, "handle_close(h)", 1, Value, feat::BASE),
    c(sys::ABI_QUERY, "abi_query(sel, arg)", 2, Value, feat::INFO),
    c(sys::PROC_INFO, "proc_info(ptr, len)", 2, Value, feat::INFO),
    c(sys::MEMINFO, "meminfo(ptr, len)", 2, Value, feat::INFO),
    c(sys::TIME_MONO, "time_mono() -> us", 0, Pair, feat::TIME),
    c(sys::SLEEP, "sleep(us)", 1, Value, feat::TIME),
    c(sys::HANDLE_DUP, "handle_dup(h, rights)", 2, Handle, feat::HANDLE),
    c(sys::HANDLE_INFO, "handle_info(h) -> kind << 16 | rights", 1, Value, feat::HANDLE),
    c(sys::NOTIFY_CREATE, "notify_create()", 0, Handle, feat::NOTIFY),
    c(sys::NOTIFY_SIGNAL, "notify_signal(h, bits)", 2, Value, feat::NOTIFY),
    c(sys::EVENT_WAIT, "event_wait(h, timeout_us) -> bits", 2, Value, feat::NOTIFY),
    c(sys::TIMER_CREATE, "timer_create(notify, bits)", 2, Handle, feat::TIMER),
    c(sys::TIMER_SET, "timer_set(h, deadline_lo, deadline_hi, period_us)", 4, Value, feat::TIMER),
    c(sys::TIMER_CANCEL, "timer_cancel(h)", 1, Value, feat::TIMER),
    c(sys::SHM_CREATE, "shm_create(len)", 1, Handle, feat::SHM),
    c(sys::SHM_MAP, "shm_map(h, prot) -> addr", 2, Value, feat::SHM),
    c(sys::SHM_UNMAP, "shm_unmap(h)", 1, Value, feat::SHM),
    c(sys::SHM_REVOKE, "shm_revoke(h)", 1, Value, feat::SHM),
    c(sys::EP_CREATE, "ep_create()", 0, Handle, feat::IPC),
    c(sys::IPC_SEND, "ipc_send(ep, desc)", 2, Value, feat::IPC),
    c(sys::IPC_RECV, "ipc_recv(ep, desc, timeout_us)", 3, Value, feat::IPC),
    c(sys::IPC_CALL, "ipc_call(ep, desc, timeout_us)", 3, Value, feat::IPC),
    c(sys::IPC_REPLY, "ipc_reply(desc)", 1, Value, feat::IPC),
    c(sys::SVC_CONNECT, "svc_connect(service) -> endpoint", 1, Handle, feat::SVC),
];

/// Timeouts (EVENT_WAIT, IPC_RECV, IPC_CALL) in microseconds: 0 polls, `FOREVER` blocks without a limit.
pub const TIMEOUT_POLL: u32 = 0;
pub const TIMEOUT_FOREVER: u32 = u32::MAX;
/// EVENT_WAIT's result is the signalled bits; only these may be signalled, so the result is never negative.
pub const NOTIFY_BITS: u32 = 0x00FF_FFFF;
/// SHM_MAP's prot (a1).
pub mod prot {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const ALL: u32 = READ | WRITE;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_and_numbered() {
        for (i, c) in TABLE.iter().enumerate() {
            assert_eq!(c.nr, i, "{}", c.name);
            assert!(c.args <= 6, "{}", c.name);
            assert_eq!(c.feature.count_ones(), 1, "{}", c.name);
            assert_eq!(c.feature & !feat::ALL, 0, "{}", c.name);
        }
    }

    #[test]
    fn v1_numbers_unchanged() {
        // the #623 suite and every v1 app depend on these exact numbers
        let v1 = [sys::EXIT, sys::WRITE, sys::YIELD, sys::TICKS, sys::SBRK, sys::HANDLE_OPEN, sys::HANDLE_USE];
        assert_eq!(v1, [0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(sys::HANDLE_CLOSE, 7);
        assert!(TABLE[..8].iter().all(|c| c.feature == feat::BASE));
        assert!(TABLE[8..].iter().all(|c| c.feature != feat::BASE));
    }

    #[test]
    fn every_feature_has_a_call() {
        for bit in 0..feat::ALL.count_ones() {
            assert!(TABLE.iter().any(|c| c.feature == 1 << bit), "feature bit {bit} is empty");
        }
    }

    #[test]
    fn limits_keep_results_non_negative() {
        const { assert!(NOTIFY_BITS < 1 << 31) };
        assert_eq!(prot::ALL, 3);
    }
}
