//! The syscall table (#624): per number, its arguments, result kind, feature group and the right it needs on the
//! handle it takes. The kernel's dispatch and v3/docs/abi.md follow this table (a C header, when there is one, is
//! generated from it); the tests keep it dense and consistent with `sys`.
use crate::rights::{self, Kind};
use crate::version::feat;
use crate::{err, sys, Errno};

/// How a syscall returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    /// a0: a value >= 0, or an error code in [-4095, -1].
    Value,
    /// a0 a value >= 0 or an error; a1 unused. The value is a handle (> 0).
    Handle,
    /// a0 = low word, a1 = high word of a u64. The caller passes a1 = `PAIR_ERR_HI` in; an error is a1 ==
    /// `PAIR_ERR_HI` with a0 in the error range (`pair_result`). A u64 of microseconds never reaches that high word,
    /// and a kernel without the call leaves a1 alone, so ENOSYS reads as an error too. Call it through `syscall6`.
    Pair,
    /// SHM_MAP (#626): a0 = the address, or an error code in [-4095, -1]; on success a1 = the mapped length in bytes,
    /// on an error a1 is left as the caller passed it. An address is not a u64 half, so it is not `Pair`. Call it
    /// through `syscall6`.
    AddrLen,
    /// Never returns (EXIT).
    NoReturn,
}

/// The handle a syscall takes: which argument, which kind it must be (None: any) and the rights it must hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleArg {
    pub arg: u8,
    pub kind: Option<Kind>,
    /// Checked with `rights::allows` before anything else; `rights::NONE` only where the table says why.
    pub needs: u32,
    /// 0 is allowed and means "none" (SVC_CONNECT's notify): then nothing is checked.
    pub optional: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub nr: usize,
    pub name: &'static str,
    /// Arguments used, a0 upwards (at most 6).
    pub args: u8,
    pub ret: Ret,
    pub feature: u32,
    pub handle: Option<HandleArg>,
}

const fn c(nr: usize, name: &'static str, args: u8, ret: Ret, feature: u32) -> Call {
    Call { nr, name, args, ret, feature, handle: None }
}
/// `base` whose argument `arg` is a handle of `kind` holding `needs`.
const fn h(base: Call, arg: u8, kind: Option<Kind>, needs: u32) -> Call {
    Call { handle: Some(HandleArg { arg, kind, needs, optional: false }), ..base }
}
/// `h` for an argument that may be 0 ("none").
const fn h_opt(base: Call, arg: u8, kind: Option<Kind>, needs: u32) -> Call {
    Call { handle: Some(HandleArg { arg, kind, needs, optional: true }), ..base }
}

use rights::{CONTROL, DUP, MAP, NONE, READ, RECV, REVOKE, SEND, SIGNAL, WAIT};
use Kind::{Endpoint, Legacy, Notify, Shm, Timer};
use Ret::*;
/// Indexed by number. Rights needed with `rights::NONE`: HANDLE_USE (the v1 test handle has no rights), HANDLE_CLOSE
/// (a holder may always drop its own handle) and HANDLE_INFO (reading one's own handle reveals nothing new).
#[rustfmt::skip]
pub const TABLE: [Call; sys::COUNT] = [
    c(sys::EXIT, "exit(code)", 1, NoReturn, feat::BASE),
    c(sys::WRITE, "write(ptr, len)", 2, Value, feat::BASE),
    c(sys::YIELD, "yield()", 0, Value, feat::BASE),
    c(sys::TICKS, "ticks()", 0, Value, feat::BASE),
    c(sys::SBRK, "sbrk(incr)", 1, Value, feat::BASE),
    c(sys::HANDLE_OPEN, "handle_open(kind)", 1, Handle, feat::BASE),
    h(c(sys::HANDLE_USE, "handle_use(h)", 1, Value, feat::BASE), 0, Some(Legacy), NONE),
    h(c(sys::HANDLE_CLOSE, "handle_close(h)", 1, Value, feat::BASE), 0, None, NONE),
    c(sys::ABI_QUERY, "abi_query(sel, arg)", 2, Value, feat::INFO),
    c(sys::PROC_INFO, "proc_info(ptr, len)", 2, Value, feat::INFO),
    c(sys::MEMINFO, "meminfo(ptr, len)", 2, Value, feat::INFO),
    c(sys::TIME_MONO, "time_mono() -> us", 0, Pair, feat::TIME),
    c(sys::SLEEP, "sleep(us)", 1, Value, feat::TIME),
    h(c(sys::HANDLE_DUP, "handle_dup(h, rights)", 2, Handle, feat::HANDLE), 0, None, DUP),
    h(c(sys::HANDLE_INFO, "handle_info(h) -> kind << 16 | rights", 1, Value, feat::HANDLE), 0, None, NONE),
    c(sys::NOTIFY_CREATE, "notify_create()", 0, Handle, feat::NOTIFY),
    h(c(sys::NOTIFY_SIGNAL, "notify_signal(h, bits)", 2, Value, feat::NOTIFY), 0, Some(Notify), SIGNAL),
    h(c(sys::EVENT_WAIT, "event_wait(h, timeout_us) -> bits", 2, Value, feat::NOTIFY), 0, Some(Notify), WAIT),
    // the timer signals the notification for its creator: without SIGNAL a WAIT-only holder could signal (review M3)
    h(c(sys::TIMER_CREATE, "timer_create(notify, bits)", 2, Handle, feat::TIMER), 0, Some(Notify), SIGNAL),
    h(c(sys::TIMER_SET, "timer_set(h, deadline_lo, deadline_hi, period_us)", 4, Value, feat::TIMER), 0, Some(Timer), CONTROL),
    h(c(sys::TIMER_CANCEL, "timer_cancel(h)", 1, Value, feat::TIMER), 0, Some(Timer), CONTROL),
    c(sys::SHM_CREATE, "shm_create(len)", 1, Handle, feat::SHM),
    // the minimum; prot WRITE needs WRITE too (`shm_map_needs`)
    h(c(sys::SHM_MAP, "shm_map(h, prot) -> addr, len in a1", 2, AddrLen, feat::SHM), 0, Some(Shm), MAP | READ),
    h(c(sys::SHM_UNMAP, "shm_unmap(h)", 1, Value, feat::SHM), 0, Some(Shm), MAP),
    h(c(sys::SHM_REVOKE, "shm_revoke(h)", 1, Value, feat::SHM), 0, Some(Shm), REVOKE),
    c(sys::EP_CREATE, "ep_create()", 0, Handle, feat::IPC),
    h(c(sys::IPC_SEND, "ipc_send(ep, desc)", 2, Value, feat::IPC), 0, Some(Endpoint), SEND),
    h(c(sys::IPC_RECV, "ipc_recv(ep, desc, timeout_us)", 3, Value, feat::IPC), 0, Some(Endpoint), RECV),
    h(c(sys::IPC_CALL, "ipc_call(ep, desc, timeout_us)", 3, Value, feat::IPC), 0, Some(Endpoint), SEND),
    // the reply token in the descriptor, not a handle: bound to the receiving process, single use (abi.md)
    c(sys::IPC_REPLY, "ipc_reply(desc)", 1, Value, feat::IPC),
    // the service signals bit `bit` of `notify` when it has something to pull (signal then pull, abi.md); notify 0:
    // no events (`svc_connect_args`)
    h_opt(c(sys::SVC_CONNECT, "svc_connect(service, notify, bit) -> endpoint", 3, Handle, feat::SVC), 1, Some(Notify), SIGNAL),
    // the endpoint is the gated handle (RECV); its notification (`nfy`, SIGNAL, 0 unbinds) is checked by the handler,
    // so the table keeps one handle per call. Same arguments rules as SVC_CONNECT (`svc_connect_args`).
    h(c(sys::EP_BIND, "ep_bind(ep, nfy, bit)", 3, Value, feat::EP_BIND), 0, Some(Endpoint), RECV),
    // `badge` is no handle: it is the one every message of that client carries (`IpcDesc::out_badge`), and the router
    // checks it, with the caller being the process behind the service (abi.md)
    h(c(sys::EP_SIGNAL, "ep_signal(ep, badge)", 2, Value, feat::EP_SIGNAL), 0, Some(Endpoint), RECV),
];

/// The right `IpcDesc::send_handle` must hold (on top of the call's own); see `rights::derive`.
pub const DESC_HANDLE_NEEDS: u32 = rights::TRANSFER;

/// Timeouts (EVENT_WAIT, IPC_RECV, IPC_CALL) in microseconds: 0 polls, `FOREVER` blocks without a limit.
pub const TIMEOUT_POLL: u32 = 0;
pub const TIMEOUT_FOREVER: u32 = u32::MAX;
/// EVENT_WAIT's result is the signalled bits; only these may be signalled, so the result is never negative.
pub const NOTIFY_BITS: u32 = 0x00FF_FFFF;
/// SVC_CONNECT's `bit` is an index below this.
pub const NOTIFY_BIT_COUNT: u32 = NOTIFY_BITS.count_ones();

/// SVC_CONNECT's and EP_BIND's argument check (review L8). `notify` 0 means "no events" (the app only calls; it never learns of
/// service events) and then `bit` must be 0. Otherwise `bit` is below NOTIFY_BIT_COUNT, else EINVAL. The kernel then
/// checks state this cannot see: `notify` holds SIGNAL (`TABLE`), and no other connection of the caller already uses
/// that bit of that notification (EBUSY), so one bit always names one connection.
pub const fn svc_connect_args(notify: u32, bit: u32) -> Result<(), Errno> {
    if (notify == 0 && bit != 0) || bit >= NOTIFY_BIT_COUNT {
        return Err(err::EINVAL);
    }
    Ok(())
}

/// SHM_MAP's prot (a1).
pub mod prot {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const ALL: u32 = READ | WRITE;
}

/// The rights SHM_MAP with `prot` needs: MAP | READ always (a write-only PMP region is a reserved encoding on RISC-V,
/// so prot WRITE without READ is refused), WRITE as well for a writable map.
pub const fn shm_map_needs(p: u32) -> Result<u32, Errno> {
    if p & !prot::ALL != 0 || p & prot::READ == 0 {
        return Err(err::EINVAL);
    }
    Ok(MAP | READ | if p & prot::WRITE != 0 { rights::WRITE } else { 0 })
}

/// a1 as the caller passes it to a `Ret::Pair` call, and as it comes back with an error.
pub const PAIR_ERR_HI: usize = u32::MAX as usize;

/// A `Ret::Pair` call's (a0, a1) as a u64 or an error code.
pub fn pair_result(a0: isize, a1: usize) -> Result<u64, Errno> {
    let (lo, hi) = (a0 as usize as u32, a1 as u32);
    if hi == u32::MAX {
        let code = lo as i32 as isize;
        return Err(if err::is_code(code) { code } else { err::EPROTO });
    }
    Ok((hi as u64) << 32 | lo as u64)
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

    /// Every argument named h, ep or notify is a handle, and the table names the right it needs; only the three calls
    /// documented above need none.
    #[test]
    fn every_handle_argument_names_its_right() {
        for c in TABLE.iter() {
            let params = &c.name[c.name.find('(').unwrap() + 1..c.name.find(')').unwrap()];
            let is_handle = |p: &str| matches!(p, "h" | "ep" | "notify");
            let count = params.split(", ").filter(|p| is_handle(p)).count();
            let first = params.split(", ").position(is_handle);
            match c.handle {
                None => assert_eq!(count, 0, "{} takes a handle but names no right", c.name),
                Some(ha) => {
                    assert_eq!((count, first), (1, Some(ha.arg as usize)), "{}", c.name);
                    assert!(ha.arg < c.args, "{}", c.name);
                    assert_eq!(ha.needs & !rights::ALL, 0, "{}", c.name);
                    let free = [sys::HANDLE_USE, sys::HANDLE_CLOSE, sys::HANDLE_INFO].contains(&c.nr);
                    assert_eq!(ha.needs == NONE, free, "{} needs {:#x}", c.name, ha.needs);
                    if let Some(k) = ha.kind {
                        assert_eq!(ha.needs & !k.valid(), 0, "{} needs a right {k:?} never holds", c.name);
                    }
                }
            }
        }
        assert_eq!(TABLE[sys::TIMER_CREATE].handle.unwrap().needs, SIGNAL);
        // only SVC_CONNECT's notify may be 0 ("no events")
        assert!(TABLE.iter().all(|c| c.handle.is_none_or(|h| h.optional == (c.nr == sys::SVC_CONNECT))));
    }

    #[test]
    fn shm_map_rights() {
        assert_eq!(shm_map_needs(prot::READ), Ok(MAP | READ));
        assert_eq!(shm_map_needs(prot::ALL), Ok(MAP | READ | rights::WRITE));
        assert_eq!(shm_map_needs(prot::WRITE), Err(err::EINVAL)); // never write-only
        assert_eq!(shm_map_needs(0), Err(err::EINVAL));
        assert_eq!(shm_map_needs(4), Err(err::EINVAL));
    }

    #[test]
    fn pair_results() {
        assert_eq!(pair_result(5, 0), Ok(5));
        assert_eq!(pair_result(-1, 0), Ok(0xFFFF_FFFF)); // a low word with the top bit set is still time
        assert_eq!(pair_result(0, 7), Ok(7 << 32));
        // an old kernel: ENOSYS in a0, a1 left at what the caller passed in
        assert_eq!(pair_result(err::ENOSYS, PAIR_ERR_HI), Err(err::ENOSYS));
        assert_eq!(pair_result(err::EINVAL, PAIR_ERR_HI), Err(err::EINVAL));
        assert_eq!(pair_result(5, PAIR_ERR_HI), Err(err::EPROTO));
        // the host stub behaves like a kernel without TIME_MONO
        assert_eq!(crate::time_mono(), Err(err::ENOSYS));
    }

    #[test]
    fn limits_keep_results_non_negative() {
        const { assert!(NOTIFY_BITS < 1 << 31) };
        assert_eq!(NOTIFY_BIT_COUNT, 24);
    }

    #[test]
    fn svc_connect_arguments() {
        assert_eq!(svc_connect_args(0, 0), Ok(()), "no events");
        assert_eq!(svc_connect_args(0, 3), Err(err::EINVAL));
        assert_eq!(svc_connect_args(0x105, 0), Ok(()));
        assert_eq!(svc_connect_args(0x105, 23), Ok(()));
        assert_eq!(svc_connect_args(0x105, 24), Err(err::EINVAL));
        assert_eq!(svc_connect_args(0x105, u32::MAX), Err(err::EINVAL));
        assert_eq!(prot::ALL, 3);
    }

    /// #778: EP_BIND is probed by its own feature bit, not by ENOSYS, and no other call shares it.
    #[test]
    fn ep_bind_has_its_own_feature_bit() {
        assert_eq!(TABLE[sys::EP_BIND].feature, feat::EP_BIND);
        assert_ne!(feat::EP_BIND, feat::IPC);
        assert_eq!(TABLE.iter().filter(|c| c.feature == feat::EP_BIND).count(), 1);
    }

    /// #876: the same for EP_SIGNAL, under the number after EP_BIND's.
    #[test]
    fn ep_signal_has_its_own_feature_bit() {
        assert_eq!((sys::EP_BIND, sys::EP_SIGNAL), (31, 32));
        assert_eq!(TABLE[sys::EP_SIGNAL].feature, feat::EP_SIGNAL);
        assert_eq!(TABLE.iter().filter(|c| c.feature == feat::EP_SIGNAL).count(), 1);
    }
}
