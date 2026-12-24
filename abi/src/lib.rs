//! Lichen v3 application ABI (version 1), the one authoritative definition (#624; the contract is v3/docs/abi.md).
//!
//! The ABI is registers, numbers and byte-level layouts only, never Rust layouts: `ecall` with the syscall number in
//! a7, arguments in a0..a5, the result in a0 (a1 too for a 64-bit result). A result in [-4095, -1] is an error code;
//! anything else is a value. That keeps it callable from C and C++ apps unchanged.
//!
//! - `sys`: syscall numbers; `calls::TABLE` their arity, result kind and feature group.
//! - `err`: error codes. `version`: ABI version acceptance and feature discovery.
//! - `rights`: handle kinds and rights (reduce-only). `kobj`: copy-in/copy-out structs of the syscalls.
//! - `manifest`: the app manifest blob, capabilities and the SD-app ceiling.
//! - `wire`, `msg`, `svc`: the versioned service messages (fs, gfx, input, system, proc).
#![no_std]
#[cfg(test)]
extern crate std;

pub mod apprec;
pub mod calls;
pub mod kobj;
pub mod manifest;
pub mod msg;
pub mod rights;
pub mod stack;
pub mod svc;
#[cfg(test)]
mod testkit;
pub mod version;
pub mod wire;
pub mod words;

/// The ABI version an image header carries and this kernel runs. Additive changes (new syscalls, new service ops)
/// keep it and are discovered through `version::features`; only an incompatible change bumps it. build.sh reads this
/// line and writes the number into every image header (apps/app.ld.in `@ABI@`), so keep its exact form.
pub const ABI_VERSION: u32 = 2;

/// An error code from `err` (in [-4095, -1]).
pub type Errno = isize;
/// "LAPP", little endian: the first word of every app image.
pub const IMAGE_MAGIC: u32 = 0x5050_414C;

/// The first ABI version whose image header carries the place-len word (#749): magic, abi, entry, heap start, image
/// end, place len (u32 little endian each). An older image has the first five only and is a single place (its slot's
/// length).
pub const PLACE_LEN_ABI: u32 = 2;
/// The place lens the kernel takes (#749, #741 O3): 64 KiB << k for k = 0..3, one place to a group of 8
/// (kcore `life::group_log2`, which asserts the same bounds).
pub const PLACE_LEN_MIN: u32 = 0x1_0000;
pub const PLACE_LEN_MAX: u32 = 0x8_0000;
/// Whether `len` is a place len the kernel takes.
pub const fn place_len_ok(len: u32) -> bool {
    len.is_power_of_two() && len >= PLACE_LEN_MIN && len <= PLACE_LEN_MAX
}
/// The image header length of an image whose header says ABI version `abi`, for a kernel where the place-len word
/// starts at version `place_len_abi` (`PLACE_LEN_ABI`; a parameter so the older layout stays testable).
pub const fn image_header_len(abi: u32, place_len_abi: u32) -> usize {
    if abi >= place_len_abi {
        24
    } else {
        20
    }
}

pub mod sys {
    pub const EXIT: usize = 0;
    pub const WRITE: usize = 1;
    pub const YIELD: usize = 2;
    pub const TICKS: usize = 3;
    pub const SBRK: usize = 4;
    pub const HANDLE_OPEN: usize = 5;
    pub const HANDLE_USE: usize = 6;
    pub const HANDLE_CLOSE: usize = 7;
    // #624: the full primitive set. Numbers are never reused; `calls::TABLE` is the reference.
    pub const ABI_QUERY: usize = 8;
    pub const PROC_INFO: usize = 9;
    pub const MEMINFO: usize = 10;
    pub const TIME_MONO: usize = 11;
    pub const SLEEP: usize = 12;
    pub const HANDLE_DUP: usize = 13;
    pub const HANDLE_INFO: usize = 14;
    pub const NOTIFY_CREATE: usize = 15;
    pub const NOTIFY_SIGNAL: usize = 16;
    pub const EVENT_WAIT: usize = 17;
    pub const TIMER_CREATE: usize = 18;
    pub const TIMER_SET: usize = 19;
    pub const TIMER_CANCEL: usize = 20;
    pub const SHM_CREATE: usize = 21;
    pub const SHM_MAP: usize = 22;
    pub const SHM_UNMAP: usize = 23;
    pub const SHM_REVOKE: usize = 24;
    pub const EP_CREATE: usize = 25;
    pub const IPC_SEND: usize = 26;
    pub const IPC_RECV: usize = 27;
    pub const IPC_CALL: usize = 28;
    pub const IPC_REPLY: usize = 29;
    pub const SVC_CONNECT: usize = 30;
    /// #766: bind an endpoint's readiness to a notification bit.
    pub const EP_BIND: usize = 31;
    /// #876: a service in its own process signals the bit a client bound to its connection.
    pub const EP_SIGNAL: usize = 32;
    /// One past the highest number; everything at or above is ENOSYS.
    pub const COUNT: usize = 33;
}

pub mod err {
    pub const EPERM: isize = -1;
    pub const EBADF: isize = -9;
    pub const EAGAIN: isize = -11;
    pub const ENOMEM: isize = -12;
    pub const EFAULT: isize = -14;
    pub const EINVAL: isize = -22;
    pub const EMFILE: isize = -24;
    pub const ENOSYS: isize = -38;
    // #624. The numbers are Linux's, so C code and newlib map them unchanged.
    pub const ENOENT: isize = -2;
    pub const EINTR: isize = -4;
    pub const EIO: isize = -5;
    pub const E2BIG: isize = -7;
    pub const EACCES: isize = -13;
    pub const EBUSY: isize = -16;
    pub const EEXIST: isize = -17;
    pub const ENODEV: isize = -19;
    pub const ENOTDIR: isize = -20;
    pub const EISDIR: isize = -21;
    pub const ENOSPC: isize = -28;
    /// #625: SEND or CALL on an endpoint nobody can receive on any more, or a CALL whose server ended.
    pub const EPIPE: isize = -32;
    pub const EROFS: isize = -30;
    pub const ERANGE: isize = -34;
    pub const ENAMETOOLONG: isize = -36;
    pub const ENOTEMPTY: isize = -39;
    pub const EPROTO: isize = -71;
    pub const ENOTSUP: isize = -95;
    pub const ETIMEDOUT: isize = -110;
    /// A part of a long request is done: the same call again goes on with it (fs, #968).
    pub const EINPROGRESS: isize = -115;
    // #770 (network): Linux's numbers again.
    pub const EAFNOSUPPORT: isize = -97;
    pub const EADDRINUSE: isize = -98;
    pub const ENETDOWN: isize = -100;
    pub const ENETUNREACH: isize = -101;
    pub const ECONNRESET: isize = -104;
    pub const ECONNREFUSED: isize = -111;
    pub const EHOSTUNREACH: isize = -113;
    /// The object behind a handle was revoked by its owner (an SHM grant): the handle stays until closed. Linux's
    /// EKEYREVOKED number.
    pub const EREVOKED: isize = -128;
    /// The secret service holds something under this app's name, but the kernel does not vouch for the running copy, so it
    /// may not see it (#896): installing the app again from its package helps. Linux's EKEYREJECTED number.
    pub const ENOTVOUCHED: isize = -129;

    /// Whether `r` is in the error range [-4095, -1].
    pub const fn is_code(r: isize) -> bool {
        r >= -4095 && r < 0
    }
}

/// The test app `rogue`'s modes (its a0), shared by the app and the kernels that start it (review-659 L4): a drift
/// here would silently change what a stage or prod runs. Not part of the app ABI proper.
pub mod rogue {
    /// Store to the other app's memory (a1): must fault; the kernel ends only this process.
    pub const CRASH: usize = 0;
    /// Spin for ever (never faults; only the cycle budget ends it).
    pub const SPIN: usize = 1;
    /// Exit with `EXIT_CODE` at once.
    pub const EXIT: usize = 2;
    pub const EXIT_CODE: isize = 77;
    /// A flood of full-size WRITEs for ever (#619).
    pub const WRITE_LOOP: usize = 3;
    /// `PINGS` one-byte WRITEs, a newline, then exit 0.
    pub const PING: usize = 4;
    pub const PINGS: u32 = 100;
    /// #625: connect to the echo service and make `IPC_ROUNDS` checked calls (the service ping-pong); exit
    /// `IPC_REFUSED` if the connect is refused (an app without the service in its grant).
    pub const IPC_ECHO: usize = 5;
    /// #625: answer `IPC_ROUNDS` calls on the endpoint handle in a1 with the bytes they carried, then exit 0.
    pub const IPC_SERVE: usize = 6;
    /// #625: make `IPC_ROUNDS` checked calls on the endpoint handle in a1 (the app-to-app ping-pong).
    pub const IPC_CLIENT: usize = 7;
    pub const IPC_ROUNDS: u32 = 100;
    pub const IPC_REFUSED: isize = 8;
    /// The heap block (#750; the kernel starts it with a heap grant of a1 bytes): SBRK a page, which must lie past the
    /// data place, then the rest of the block (`manifest::heap_block`, past the grant: L2); write its first byte, the
    /// first past the grant and its last, each read back; one byte more is ENOMEM. Then a2 says what follows:
    /// `HEAP_EXIT` exits 0, `HEAP_SPIN` spins (the kill case), `HEAP_PAST` stores at the block's end, which must
    /// fault. Exit codes 10..=14 name the step that failed.
    pub const HEAP: usize = 8;
    pub const HEAP_EXIT: usize = 0;
    pub const HEAP_SPIN: usize = 1;
    pub const HEAP_PAST: usize = 2;
    /// A full-screen PSRAM-backed SHM surface (#792): refuse an empty and an over-quota create, create `SHM_SURFACE` bytes
    /// (720 x 720 RGB565, a 1 MiB block), map it read-write, check it reads zero, write and read back a pattern in every
    /// page, refuse a second surface (the quota is one block), revoke, and read through the revoked window, which must
    /// fault. Exit codes 20..=28 name the step that failed.
    pub const SHM: usize = 9;
    pub const SHM_SURFACE: usize = 1_036_800;
}

/// Overwrite `buf` with zeros in a way the optimiser may not drop: for buffers that held secret material or raw entropy (#773).
pub fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference to one byte; the volatile store only keeps it from being elided.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Longest WRITE the kernel accepts in one call.
pub const WRITE_MAX: usize = 256;

pub fn is_err(r: isize) -> bool {
    err::is_code(r)
}

#[cfg(target_arch = "riscv32")]
#[inline(always)]
pub fn syscall(n: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let r: isize;
    // SAFETY: ecall traps to the kernel, which validates every argument and only writes a0 back. No memory is
    // touched on the app side, so no Rust invariant is affected.
    unsafe {
        core::arch::asm!("ecall", inlateout("a0") a0 => r, in("a1") a1, in("a2") a2, in("a7") n,
                         options(nostack));
    }
    r
}

#[cfg(not(target_arch = "riscv32"))]
pub fn syscall(_n: usize, _a0: usize, _a1: usize, _a2: usize) -> isize {
    err::ENOSYS
}

/// The full calling convention (#624): up to six arguments in a0..a5; returns (a0, a1). a1 is meaningful only for a
/// `calls::Ret::Pair` syscall (TIME_MONO) or a successful `Ret::AddrLen` one (SHM_MAP); the kernel writes no other
/// register.
#[cfg(target_arch = "riscv32")]
#[inline(always)]
pub fn syscall6(n: usize, a: [usize; 6]) -> (isize, usize) {
    let (r0, r1): (isize, usize);
    // SAFETY: as `syscall`: the kernel validates every argument and writes only a0 and a1 back; a pointer argument is
    // checked against the caller's own regions before the kernel copies in or out.
    unsafe {
        core::arch::asm!("ecall", inlateout("a0") a[0] => r0, inlateout("a1") a[1] => r1, in("a2") a[2],
                         in("a3") a[3], in("a4") a[4], in("a5") a[5], in("a7") n, options(nostack));
    }
    (r0, r1)
}

/// The host stub answers like a kernel without the call: ENOSYS in a0, a1 left as passed in.
#[cfg(not(target_arch = "riscv32"))]
pub fn syscall6(_n: usize, a: [usize; 6]) -> (isize, usize) {
    (err::ENOSYS, a[1])
}

// The kernel ends the task on EXIT, so the loop is never reached; an app that survives has nowhere to go.
#[allow(clippy::empty_loop)]
pub fn exit(code: isize) -> ! {
    syscall(sys::EXIT, code as usize, 0, 0);
    loop {}
}
pub fn write(s: &str) -> isize {
    syscall(sys::WRITE, s.as_ptr() as usize, s.len(), 0)
}
pub fn yield_now() {
    syscall(sys::YIELD, 0, 0, 0);
}
pub fn sbrk(incr: isize) -> isize {
    syscall(sys::SBRK, incr as usize, 0, 0)
}
pub fn handle_open(kind: usize) -> isize {
    syscall(sys::HANDLE_OPEN, kind, 0, 0)
}
pub fn handle_use(h: usize) -> isize {
    syscall(sys::HANDLE_USE, h, 0, 0)
}
pub fn handle_close(h: usize) -> isize {
    syscall(sys::HANDLE_CLOSE, h, 0, 0)
}
/// TIME_MONO: microseconds since boot, or the error (ENOSYS on a kernel without `feat::TIME`).
pub fn time_mono() -> Result<u64, Errno> {
    let (a0, a1) = syscall6(sys::TIME_MONO, [0, calls::PAIR_ERR_HI, 0, 0, 0, 0]);
    calls::pair_result(a0, a1)
}
/// The kernel's ABI features (`version::feat`); a kernel without ABI_QUERY has the v1 base only.
pub fn features() -> u32 {
    version::features_from(syscall(sys::ABI_QUERY, version::query::FEATURES, 0, 0))
}

/// A fixed-size line buffer so apps can format without an allocator.
pub struct Line {
    buf: [u8; 128],
    len: usize,
}
impl Line {
    pub const fn new() -> Self {
        Self { buf: [0; 128], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?")
    }
}
impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}
impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[cfg(all(feature = "rt", target_arch = "riscv32"))]
mod rt {
    // The kernel enters with a0..a3 = arguments and sp = top of the app's data region. _start moves sp to the image's
    // own stack (`stack.rs`; the top of the region for the kernel's check apps, apps/app.ld.in), copies .data from its
    // load address in the image, zeroes .bss (t registers only, so a0..a3 survive) and calls app_main.
    core::arch::global_asm!(
        ".section .text.start, \"ax\"",
        ".global _start",
        "_start:",
        "  la sp, _stack_top",
        "  la t0, _sidata",
        "  la t1, _sdata",
        "  la t2, _edata",
        "1: bgeu t1, t2, 2f",
        "  lw t3, 0(t0)",
        "  sw t3, 0(t1)",
        "  addi t0, t0, 4",
        "  addi t1, t1, 4",
        "  j 1b",
        "2: la t1, _sbss",
        "  la t2, _ebss",
        "3: bgeu t1, t2, 4f",
        "  sw zero, 0(t1)",
        "  addi t1, t1, 4",
        "  j 3b",
        "4: call app_main",
        "  li a7, 0",
        "  ecall",
        "  unimp",
    );

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo) -> ! {
        super::exit(-99)
    }
}
