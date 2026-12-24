//! The kernel seam. `Os` is `Copy` (a zero-size `Sys`, or a reference to a mock), so handles carry it by value.
//!
//! Required methods are the four shapes of crossing: plain integers (`call`), a byte buffer in (`write`), a struct out
//! (`copy_out`) and the IPC descriptor (`ipc`). Everything else is a provided method on top of them, so a mock
//! implements four methods, and 32-bit pointers never have to survive a 64-bit host.
use crate::abi::kobj::{IpcDesc, MemInfo, ProcInfo};
use crate::abi::rights::{self, Kind};
use crate::abi::{calls, err, sys, version};

/// A kernel error code (`abi::err`, in [-4095, -1]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error(pub isize);

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    pub const PERM: Error = Error(err::EPERM);
    pub const ACCES: Error = Error(err::EACCES);
    pub const NODEV: Error = Error(err::ENODEV);
    pub const BUSY: Error = Error(err::EBUSY);
    pub const IO: Error = Error(err::EIO);
    pub const NOENT: Error = Error(err::ENOENT);
    pub const BADF: Error = Error(err::EBADF);
    pub const AGAIN: Error = Error(err::EAGAIN);
    pub const NOMEM: Error = Error(err::ENOMEM);
    pub const INVAL: Error = Error(err::EINVAL);
    pub const NOSYS: Error = Error(err::ENOSYS);
    pub const PROTO: Error = Error(err::EPROTO);
    pub const TIMEDOUT: Error = Error(err::ETIMEDOUT);
    /// A part of a long request is done; `Client` asks again by itself, so an app does not see it.
    pub const INPROGRESS: Error = Error(err::EINPROGRESS);
    pub const REVOKED: Error = Error(err::EREVOKED);
    /// The kernel does not vouch for this copy of the app, and something is kept under its name (`secret`).
    pub const NOT_VOUCHED: Error = Error(err::ENOTVOUCHED);
    pub const TOO_BIG: Error = Error(err::E2BIG);
    pub const NOSPC: Error = Error(err::ENOSPC);
    pub const EXIST: Error = Error(err::EEXIST);
    pub const NAMETOOLONG: Error = Error(err::ENAMETOOLONG);
    // network (#770)
    pub const AFNOSUPPORT: Error = Error(err::EAFNOSUPPORT);
    pub const ADDRINUSE: Error = Error(err::EADDRINUSE);
    pub const NETDOWN: Error = Error(err::ENETDOWN);
    pub const NETUNREACH: Error = Error(err::ENETUNREACH);
    pub const CONNRESET: Error = Error(err::ECONNRESET);
    pub const CONNREFUSED: Error = Error(err::ECONNREFUSED);
    pub const HOSTUNREACH: Error = Error(err::EHOSTUNREACH);

    pub const fn code(self) -> isize {
        self.0
    }
    /// The conventional name of the common codes.
    pub const fn name(self) -> &'static str {
        match self.0 {
            err::EPERM => "EPERM",
            err::ENOENT => "ENOENT",
            err::EINTR => "EINTR",
            err::EIO => "EIO",
            err::E2BIG => "E2BIG",
            err::EBADF => "EBADF",
            err::EAGAIN => "EAGAIN",
            err::ENOMEM => "ENOMEM",
            err::EACCES => "EACCES",
            err::ENODEV => "ENODEV",
            err::EFAULT => "EFAULT",
            err::EBUSY => "EBUSY",
            err::EEXIST => "EEXIST",
            err::ENOTDIR => "ENOTDIR",
            err::EISDIR => "EISDIR",
            err::EINVAL => "EINVAL",
            err::EMFILE => "EMFILE",
            err::ENOSPC => "ENOSPC",
            err::EPIPE => "EPIPE",
            err::ENOSYS => "ENOSYS",
            err::ENOTSUP => "ENOTSUP",
            err::EPROTO => "EPROTO",
            err::ETIMEDOUT => "ETIMEDOUT",
            err::EINPROGRESS => "EINPROGRESS",
            err::EREVOKED => "EREVOKED",
            err::ENOTVOUCHED => "ENOTVOUCHED",
            err::EAFNOSUPPORT => "EAFNOSUPPORT",
            err::EADDRINUSE => "EADDRINUSE",
            err::ENETDOWN => "ENETDOWN",
            err::ENETUNREACH => "ENETUNREACH",
            err::ECONNRESET => "ECONNRESET",
            err::ECONNREFUSED => "ECONNREFUSED",
            err::EHOSTUNREACH => "EHOSTUNREACH",
            _ => "error",
        }
    }
}

impl core::fmt::Debug for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}({})", self.name(), self.0)
    }
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}
impl From<crate::abi::wire::WireError> for Error {
    fn from(e: crate::abi::wire::WireError) -> Self {
        Error(e.errno())
    }
}

/// A syscall's a0 as a value or an error.
pub fn ret(r: isize) -> Result<usize> {
    if err::is_code(r) {
        Err(Error(r))
    } else {
        Ok(r as usize)
    }
}

/// What a receive (IPC_RECV, or the reply of IPC_CALL) wrote back into the descriptor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Received {
    pub len: usize,
    /// A handle that came with the message, 0 for none.
    pub handle: u32,
    pub badge: u32,
    pub pid: u32,
    /// The token to reply with (a CALL received by a server), 0 for a plain SEND.
    pub reply: u32,
    pub flags: u32,
    pub caps: u32,
}

impl Received {
    pub fn from_desc(d: &IpcDesc) -> Self {
        Received {
            len: d.out_len as usize,
            handle: d.out_handle,
            badge: d.out_badge,
            pid: d.out_pid,
            reply: d.out_reply,
            flags: d.out_flags,
            caps: d.out_caps,
        }
    }
}

/// The handle moved with an IPC message: (handle, the rights the receiver gets).
pub type Move = Option<(u32, u32)>;

/// A buffer's (pointer, length) for a descriptor: (0, 0) when it is empty. An empty slice's pointer is dangling (1 for
/// bytes); the ABI ignores the pointer of an empty buffer, and 0 says so plainly (rev-627-abi H1).
pub fn span(ptr: u32, len: usize) -> (u32, u32) {
    if len == 0 {
        (0, 0)
    } else {
        (ptr, len as u32)
    }
}

/// The in-words of an IPC descriptor from (pointer, length) pairs; pure, so it is tested on the host. The kernel
/// refuses a non-zero `send_rights` without a handle, so rights are dropped when there is none.
pub fn build_desc(send: (u32, u32), recv: (u32, u32), moved: Move, token: u32) -> IpcDesc {
    let (send_handle, send_rights) = moved.unwrap_or((0, 0));
    IpcDesc {
        send_ptr: send.0,
        send_len: send.1,
        recv_ptr: recv.0,
        recv_cap: recv.1,
        send_handle,
        send_rights,
        reply: token,
        ..Default::default()
    }
}

/// The buffers and scalars of one IPC crossing. `send` and `recv` may be empty; a timeout is `calls::TIMEOUT_*`.
#[derive(Default)]
pub struct Io<'a> {
    pub send: &'a [u8],
    pub recv: &'a mut [u8],
    pub moved: Move,
    /// IPC_REPLY: the token from the receive.
    pub token: u32,
    pub timeout: u32,
}

pub trait Os: Copy {
    /// A syscall whose arguments are all integers, a0..a5; returns (a0, a1).
    fn call(self, nr: usize, a: [usize; 6]) -> (isize, usize);
    /// WRITE: bytes to the console.
    fn write(self, b: &[u8]) -> isize;
    /// A syscall that fills `out` (PROC_INFO, MEMINFO); returns the struct's full size or an error.
    fn copy_out(self, nr: usize, out: &mut [u8]) -> isize;
    /// IPC_SEND, IPC_RECV, IPC_CALL (on endpoint `ep`) or IPC_REPLY (`token`): one descriptor, one crossing. The raw
    /// result and the out-words, read back whatever the result (an E2BIG's `len` is the length needed, #752).
    fn ipc_raw(self, nr: usize, ep: u32, io: Io<'_>) -> (isize, Received);

    /// `ipc_raw` as a result.
    fn ipc(self, nr: usize, ep: u32, io: Io<'_>) -> Result<Received> {
        let (r, out) = self.ipc_raw(nr, ep, io);
        ret(r).map(|_| out)
    }

    fn int(self, nr: usize, a: [usize; 4]) -> Result<usize> {
        ret(self.call(nr, [a[0], a[1], a[2], a[3], 0, 0]).0)
    }
    fn abi_query(self, sel: usize, arg: usize) -> Result<usize> {
        self.int(sys::ABI_QUERY, [sel, arg, 0, 0])
    }
    /// The kernel's feature groups (`version::feat`); a kernel without ABI_QUERY has the base only.
    fn features(self) -> u32 {
        version::features_from(self.call(sys::ABI_QUERY, [version::query::FEATURES, 0, 0, 0, 0, 0]).0)
    }
    fn time_mono(self) -> Result<u64> {
        let (a0, a1) = self.call(sys::TIME_MONO, [0, calls::PAIR_ERR_HI, 0, 0, 0, 0]);
        calls::pair_result(a0, a1).map_err(Error)
    }
    fn sleep_us(self, us: u32) -> Result<()> {
        self.int(sys::SLEEP, [us as usize, 0, 0, 0]).map(drop)
    }
    /// Gives up the rest of the time slice. It is **not** a wait for the runaway watchdog: an SD app that only computes and
    /// yields is ended after 10 s of its own CPU (docs/sdk.md, #708); `sleep_us(1)` or a service call is a wait.
    fn yield_now(self) {
        let _ = self.int(sys::YIELD, [0; 4]);
    }
    /// SBRK: the old break.
    fn sbrk(self, incr: isize) -> Result<usize> {
        self.int(sys::SBRK, [incr as usize, 0, 0, 0])
    }
    fn meminfo(self) -> Result<MemInfo> {
        let mut b = [0u8; MemInfo::SIZE];
        ret(self.copy_out(sys::MEMINFO, &mut b))?;
        Ok(MemInfo::decode(&b)?)
    }
    /// PROC_INFO: this process's pid, parent, ABI version, core and name.
    fn proc_info(self) -> Result<ProcInfo> {
        let mut b = [0u8; ProcInfo::SIZE];
        ret(self.copy_out(sys::PROC_INFO, &mut b))?;
        Ok(ProcInfo::decode(&b)?)
    }
    fn handle_close(self, h: u32) -> Result<()> {
        self.int(sys::HANDLE_CLOSE, [h as usize, 0, 0, 0]).map(drop)
    }
    fn handle_dup(self, h: u32, rights: u32) -> Result<u32> {
        self.int(sys::HANDLE_DUP, [h as usize, rights as usize, 0, 0]).map(|v| v as u32)
    }
    fn handle_info(self, h: u32) -> Result<(Kind, u32)> {
        let r = self.int(sys::HANDLE_INFO, [h as usize, 0, 0, 0])?;
        rights::parse_info(r as isize).ok_or(Error::PROTO)
    }
}

/// The real kernel: `ecall`. Only on the target does it do anything; on the host it answers like a kernel without the
/// call (ENOSYS), as `lichen_abi::syscall` does.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sys;

impl Os for Sys {
    fn call(self, nr: usize, a: [usize; 6]) -> (isize, usize) {
        crate::abi::syscall6(nr, a)
    }
    fn write(self, b: &[u8]) -> isize {
        crate::abi::syscall(sys::WRITE, b.as_ptr() as usize, b.len(), 0)
    }
    fn copy_out(self, nr: usize, out: &mut [u8]) -> isize {
        crate::abi::syscall(nr, out.as_mut_ptr() as usize, out.len(), 0)
    }
    #[cfg(target_arch = "riscv32")]
    fn ipc_raw(self, nr: usize, ep: u32, io: Io<'_>) -> (isize, Received) {
        let Io { send, recv, moved, token, timeout } = io;
        let d = build_desc(
            span(send.as_ptr() as u32, send.len()),
            span(recv.as_mut_ptr() as u32, recv.len()),
            moved,
            token,
        );
        let mut raw = [0u8; IpcDesc::SIZE];
        if let Err(e) = d.encode(&mut raw) {
            return (Error::from(e).0, Received::default());
        }
        let p = raw.as_mut_ptr() as usize;
        let r = match nr {
            sys::IPC_REPLY => crate::abi::syscall(nr, p, 0, 0),
            _ => crate::abi::syscall(nr, ep as usize, p, timeout as usize),
        };
        let mut out = d;
        out.decode_out(&raw);
        (r, Received::from_desc(&out))
    }
    #[cfg(not(target_arch = "riscv32"))]
    fn ipc_raw(self, _: usize, _: u32, _: Io<'_>) -> (isize, Received) {
        (err::ENOSYS, Received::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desc_without_a_handle_carries_no_rights() {
        // the kernel refuses send_rights without a handle (IpcDesc::decode_in)
        let d = build_desc((1, 2), (3, 4), None, 9);
        assert_eq!((d.send_ptr, d.send_len, d.recv_ptr, d.recv_cap, d.reply), (1, 2, 3, 4, 9));
        assert_eq!((d.send_handle, d.send_rights), (0, 0));
        let d = build_desc((0, 0), (0, 0), Some((7, rights::READ)), 0);
        assert_eq!((d.send_handle, d.send_rights), (7, rights::READ));
        let mut raw = [0u8; IpcDesc::SIZE];
        d.encode(&mut raw).unwrap();
        assert_eq!(IpcDesc::decode_in(&raw).unwrap().send_handle, 7);
    }

    #[test]
    fn an_empty_buffer_is_pointer_zero() {
        let empty: &[u8] = &[];
        assert_eq!(span(empty.as_ptr() as u32, 0), (0, 0));
        assert_eq!(span(0x4800_0010, 3), (0x4800_0010, 3));
    }

    #[test]
    fn host_sys_is_a_kernel_without_the_calls() {
        assert_eq!(Sys.time_mono(), Err(Error::NOSYS));
        assert_eq!(Sys.features(), version::feat::BASE);
        assert_eq!(Sys.ipc(sys::IPC_CALL, 1, Io::default()), Err(Error::NOSYS));
    }

    #[test]
    fn errors_print_their_name() {
        assert_eq!(std::format!("{}", Error::NOENT), "ENOENT (-2)");
        assert_eq!(Error(err::EREVOKED).name(), "EREVOKED");
        assert_eq!(Error::NOT_VOUCHED.name(), "ENOTVOUCHED");
        assert_eq!(ret(-4096), Ok((-4096isize) as usize));
        assert_eq!(ret(-4095), Err(Error(-4095)));
    }
}
