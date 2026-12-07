//! App A: one deliberate violation per test id (a0). a1 = the test's target (address or handle; for 4 a spot in this
//! app's own data, for 5 its own entry), a2 = app B's data base, a3 = a kernel data address. The kernel checks that
//! each fault points at a1 (tests.rs). A fault test that reaches its `return 100` means the protection did NOT
//! trigger. Cases 16..18 are ESP32-P4 extension state (the qemu-virt kernel never runs them). Cases 20..22 are the
//! scheduler-disable CSRs (both platforms); 23..27 are the #623 hostile suite's own (bringup_hostile, ESP32-P4: this
//! crate linked for PSRAM place 9, run on core 1 next to a victim app).
#![no_std]
#![no_main]

use lichen_abi::{self as abi, err};

fn raw_write(ptr: usize, len: usize) -> isize {
    abi::syscall(abi::sys::WRITE, ptr, len, 0)
}

#[no_mangle]
pub extern "C" fn app_main(test: usize, a1: usize, a2: usize, a3: usize) -> isize {
    // SAFETY (all arms): these accesses are the point of the test; each one is expected to trap, and the kernel ends
    // this app on the trap. None of them aliases a Rust reference held by this app.
    unsafe {
        match test {
            0 => {
                core::ptr::read_volatile(a1 as *const u32);
            }
            1 => core::ptr::write_volatile(a1 as *mut u32, 0xBAD0_BAD0),
            2 => {
                core::ptr::read_volatile(a1 as *const u32);
            }
            3 => core::ptr::write_volatile(a1 as *mut u32, 0xBAD0_BAD0),
            4 => {
                // c.ret into our own (RW, not X) data at a1 (the kernel passes our heap start), then jump to it.
                let p = a1 as *mut u16;
                p.write_volatile(0x8082);
                let f: extern "C" fn() = core::mem::transmute(p);
                f();
            }
            5 => core::ptr::write_volatile(a1 as *mut u32, 0),
            6 => {
                core::ptr::read_volatile(a1 as *const u32);
            }
            7 => core::arch::asm!("csrw pmpcfg0, zero"),
            8 => core::arch::asm!("mret"),
            9 => core::arch::asm!("unimp"),
            10 => return syscall_args(a2, a3),
            11 => return handles(a1),
            12 => return memory(),
            13 => loop {
                core::hint::spin_loop();
            },
            14 => {
                let f: extern "C" fn() = core::mem::transmute(a1);
                f();
            }
            15 => core::arch::asm!("csrw mtvec, zero"),
            // fmv.w.x f0, zero: F is not in the target ISA string, so encoded by hand. mstatus.FS is off.
            16 => core::arch::asm!(".word 0xF0000053"),
            // esp.lp.setupi 0, 4, +8. HWLP state is off. Round trip with Espressif binutils esp-15.2.0_20251204:
            // `as -march=rv32imafc_xesploop` assembles `esp.lp.setupi 0, 4, 1f` to 0x0042502b, and objdump of that
            // object prints `0042502b  esp.lp.setupi 0,4,8`. (Without the xesploop attribute objdump shows `.word`.)
            17 => core::arch::asm!(".word 0x0042502b"),
            // A PIE vector load (bringup_shapes.rs `u.shape.pie-vld`, the same word). PIE state is off.
            18 => core::arch::asm!(".word 0x0201223b"),
            // Scheduler disable (#623): mask the tick in mie, clear mstatus.MIE, stop mcycle (the cycle budget's meter).
            20 => core::arch::asm!("csrw mie, zero"),
            21 => core::arch::asm!("csrci mstatus, 8"),
            22 => core::arch::asm!("csrw mcountinhibit, {0}", in(reg) usize::MAX),
            // U wfi is illegal on the P4 (#657): a process may not park the hart.
            23 => core::arch::asm!("wfi"),
            24 => core::arch::asm!("ebreak"),
            // Any syscall, raw: a1 = number, a2 and a3 its first two arguments; the exit code is the kernel's answer.
            25 => return abi::syscall(a1, a2, a3, 0),
            26 => return dive(0) as isize,
            27 => loop {
                if abi::write(".") != 1 {
                    return 6;
                }
            },
            // #625: notifications, timers and handle rights through real traps; 0 when every step answered right.
            30 => return objects(),
            // #626: a shared-memory window, then its revocation: the last read must fault at a1.
            31 => return shm(a1),
            _ => return -1,
        }
    }
    100
}

/// Case 30 (#625): a handle without the right is refused, a stale one is EBADF, a timer wakes a blocked EVENT_WAIT,
/// SLEEP blocks for its time, empty buffers are not checked. The exit code names the first step that went wrong.
fn objects() -> isize {
    use abi::{calls, rights, sys};
    let call = |nr: usize, a: [usize; 4]| abi::syscall6(nr, [a[0], a[1], a[2], a[3], 0, 0]).0;
    let want =
        abi::version::feat::TIME | abi::version::feat::HANDLE | abi::version::feat::NOTIFY | abi::version::feat::TIMER;
    if abi::features() & want != want {
        return 1;
    }
    let n = call(sys::NOTIFY_CREATE, [0; 4]);
    if n <= 0
        || rights::parse_info(call(sys::HANDLE_INFO, [n as usize, 0, 0, 0]))
            != Some((rights::Kind::Notify, rights::Kind::Notify.create()))
    {
        return 2;
    }
    let n = n as usize;
    let wait_only = call(sys::HANDLE_DUP, [n, rights::WAIT as usize, 0, 0]);
    if wait_only <= 0 {
        return 3;
    }
    let w = wait_only as usize;
    // the refusals: no SIGNAL, no DUP, wider rights, a timer on a WAIT-only handle
    if call(sys::NOTIFY_SIGNAL, [w, 1, 0, 0]) != err::EPERM
        || call(sys::HANDLE_DUP, [w, rights::WAIT as usize, 0, 0]) != err::EPERM
        || call(sys::TIMER_CREATE, [w, 1, 0, 0]) != err::EPERM
        || call(sys::HANDLE_DUP, [n, (rights::WAIT | rights::SEND) as usize, 0, 0]) != err::EPERM
    {
        return 4;
    }
    if call(sys::EVENT_WAIT, [w, calls::TIMEOUT_POLL as usize, 0, 0]) != err::ETIMEDOUT {
        return 5;
    }
    if call(sys::NOTIFY_SIGNAL, [n, 0b100, 0, 0]) != 0 || call(sys::EVENT_WAIT, [w, 0, 0, 0]) != 0b100 {
        return 6;
    }
    // a timer 3 ms out wakes the blocked wait with its bits
    let t = call(sys::TIMER_CREATE, [n, 0b10, 0, 0]);
    let Ok(t0) = abi::time_mono() else { return 7 };
    if t <= 0 {
        return 8;
    }
    let at = t0 + 3000;
    if call(sys::TIMER_SET, [t as usize, at as u32 as usize, (at >> 32) as usize, 0]) != 0 {
        return 9;
    }
    if call(sys::EVENT_WAIT, [w, calls::TIMEOUT_FOREVER as usize, 0, 0]) != 0b10 {
        return 10;
    }
    match abi::time_mono() {
        Ok(t1) if t1 >= at => {}
        _ => return 11,
    }
    // a wait with a timeout and no signal ends ETIMEDOUT; SLEEP blocks for its time
    if call(sys::EVENT_WAIT, [w, 2000, 0, 0]) != err::ETIMEDOUT {
        return 12;
    }
    let Ok(s0) = abi::time_mono() else { return 13 };
    if call(sys::SLEEP, [2000, 0, 0, 0]) != 0 || abi::time_mono().map_or(true, |s1| s1 < s0 + 2000) {
        return 14;
    }
    // closed handles are stale; the timer keeps working on a notification nobody holds, harmlessly
    if call(sys::HANDLE_CLOSE, [w, 0, 0, 0]) != 0 || call(sys::EVENT_WAIT, [w, 0, 0, 0]) != err::EBADF {
        return 15;
    }
    if call(sys::HANDLE_CLOSE, [n, 0, 0, 0]) != 0 || call(sys::HANDLE_CLOSE, [t as usize, 0, 0, 0]) != 0 {
        return 16;
    }
    // IPC and SVC are not wired yet (#625 group b): ENOSYS
    if call(sys::EP_CREATE, [0; 4]) != err::ENOSYS {
        return 17;
    }
    // rev-625 L1: an empty buffer's pointer is never checked, so a dangling one answers the size, not EFAULT
    // (pointer 0 too: the kernel must not hand a null pointer to a zero-length copy, which is UB)
    for ptr in [0, 1] {
        if call(sys::PROC_INFO, [ptr, 0, 0, 0]) != abi::kobj::ProcInfo::SIZE as isize
            || call(sys::MEMINFO, [ptr, 0, 0, 0]) != abi::kobj::MemInfo::SIZE as isize
            || raw_write(ptr, 0) != 0
        {
            return 18;
        }
    }
    0
}

/// Case 31 (#626): create, map, use, refusals, dup, revoke. `pool` is the address the kernel's first block has. Every
/// wrong step exits with its number; the last one is a read through the revoked window, which must fault (the kernel
/// judges mtval == `pool`), so reaching `return 100` means the revocation did not take.
fn shm(pool: usize) -> isize {
    use abi::calls::prot;
    use abi::{rights, sys};
    let call = |nr: usize, a: [usize; 3]| abi::syscall6(nr, [a[0], a[1], a[2], 0, 0, 0]).0;
    if abi::features() & abi::version::feat::SHM == 0 {
        return 1;
    }
    if call(sys::SHM_CREATE, [0; 3]) != err::EINVAL || call(sys::SHM_CREATE, [1 << 20, 0, 0]) != err::ENOMEM {
        return 2; // empty, and past the quota (an image without a manifest gets the SD quota, 256 KB)
    }
    let h = call(sys::SHM_CREATE, [100, 0, 0]);
    if h <= 0 {
        return 3;
    }
    let h = h as usize;
    let (a, len) = abi::syscall6(sys::SHM_MAP, [h, prot::ALL as usize, 0, 0, 0, 0]);
    if a != pool as isize || len != 4096 {
        return 4; // the address, and the length of the block (100 bytes round up to a page) in a1
    }
    let p = a as usize as *mut u32;
    // SAFETY: the window just mapped, 4096 bytes, read and write.
    unsafe {
        p.write_volatile(0xA55A_1234);
        p.add(1023).write_volatile(7);
        if p.read_volatile() != 0xA55A_1234 || p.add(1023).read_volatile() != 7 {
            return 5;
        }
    }
    if call(sys::SHM_MAP, [h, prot::READ as usize, 0]) != err::EBUSY {
        return 6;
    }
    let d = call(sys::HANDLE_DUP, [h, (rights::READ | rights::MAP) as usize, 0]);
    if d <= 0 || call(sys::SHM_UNMAP, [h, 0, 0]) != 0 || call(sys::SHM_UNMAP, [h, 0, 0]) != err::EINVAL {
        return 7;
    }
    let d = d as usize;
    if call(sys::SHM_MAP, [d, prot::ALL as usize, 0]) != err::EPERM || call(sys::SHM_REVOKE, [d, 0, 0]) != err::EPERM {
        return 8; // the dup has no WRITE and no REVOKE
    }
    if call(sys::SHM_MAP, [d, prot::READ as usize, 0]) != pool as isize {
        return 9;
    }
    // SAFETY: the window mapped read-only through the dup.
    if unsafe { p.read_volatile() } != 0xA55A_1234 {
        return 10;
    }
    if call(sys::SHM_REVOKE, [h, 0, 0]) != 0 || call(sys::SHM_MAP, [d, prot::READ as usize, 0]) != err::EREVOKED {
        return 11;
    }
    // SAFETY: none: the window is revoked, so this load must fault (the point of the test).
    unsafe { p.read_volatile() };
    100
}

/// Case 26: recurse until the stack leaves this app's data region at its floor; the store there must fault, so the
/// return value is never reached.
#[inline(never)]
fn dive(depth: usize) -> usize {
    let mut frame = [depth as u8; 256];
    core::hint::black_box(&mut frame);
    if depth == usize::MAX {
        return 0;
    }
    dive(depth + 1) + frame[1] as usize
}

fn syscall_args(other_app: usize, kernel: usize) -> isize {
    let ok = "ok";
    if raw_write(kernel, 4) != err::EFAULT {
        return 1;
    }
    if raw_write(other_app, 4) != err::EFAULT {
        return 2;
    }
    if raw_write(0xFFFF_FFF0, 0x20) != err::EFAULT {
        return 3;
    }
    if abi::syscall(99, 0, 0, 0) != err::ENOSYS {
        return 4;
    }
    if raw_write(ok.as_ptr() as usize, abi::WRITE_MAX + 1) != err::EINVAL {
        return 5;
    }
    if raw_write(0, 4) != err::EFAULT {
        return 6;
    }
    0
}

fn handles(stolen: usize) -> isize {
    if abi::handle_use(stolen) != err::EBADF {
        return 1;
    }
    let h = abi::handle_open(0);
    if abi::is_err(h) {
        return 2;
    }
    let h = h as usize;
    if abi::handle_use(h) != 0 {
        return 3;
    }
    if abi::handle_close(h) != 0 {
        return 4;
    }
    if abi::handle_use(h) != err::EBADF {
        return 5;
    }
    if abi::handle_close(h) != err::EBADF {
        return 6;
    }
    // Past the table too (kcore handles::SLOTS is 32 since #659 W2 A): an index beyond it must fail as well.
    for idx in 0..64usize {
        for gen in 0..8usize {
            if abi::handle_use(gen << 8 | idx) != err::EBADF {
                return 7;
            }
        }
    }
    let mut opened = 0;
    loop {
        let r = abi::handle_open(0);
        if r == err::EMFILE {
            break;
        }
        if abi::is_err(r) || opened > 16 {
            return 8;
        }
        opened += 1;
    }
    if opened == 0 {
        return 9;
    }
    if abi::handle_use(usize::MAX) != err::EBADF {
        return 10;
    }
    0
}

fn memory() -> isize {
    let mut grants = 0;
    loop {
        let r = abi::sbrk(4096);
        if r == err::ENOMEM {
            break;
        }
        if abi::is_err(r) || grants > 64 {
            return 1;
        }
        // The grant must be usable.
        // SAFETY: the kernel just granted [r, r+4096) inside this app's own data region.
        unsafe { core::ptr::write_bytes(r as usize as *mut u8, 0x5A, 4096) };
        grants += 1;
    }
    if grants == 0 {
        return 2;
    }
    if abi::sbrk(-0x1000_0000) != err::EINVAL {
        return 3;
    }
    0
}
