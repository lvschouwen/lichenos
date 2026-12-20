//! The misbehaving process of the #618 stage; a0 picks how. It opens a handle first, so the kernel has something to
//! take back when it ends it. a1 = an address in the other app's data. Its WRITEs go to core 0's console (#619).
#![no_std]
#![no_main]

use lichen_abi as abi;

// a0, the mode (lichen_abi::rogue, shared with the kernel): CRASH stores to the other app's memory (must fault; the
// kernel ends only this process); SPIN spins for ever (only the cycle budget ends it); EXIT exits with EXIT_CODE at
// once (its image replaces another app's in the same slot, the ICache case: the code that runs is this one only if
// the instruction fetch sees the new bytes); WRITE_LOOP floods full-size WRITEs for ever (#619: each is forwarded to
// core 0's console and blocks this process until core 0 answers; exit 5: WRITE was refused, EPERM, not forwarded;
// exit 6: a WRITE came back with less than it wrote); PING makes PINGS one-byte WRITEs, each checked (exit 6 if
// short), a newline, then exits 0 (the round-trip latency run). The IPC modes (#625): IPC_ECHO calls the echo service
// on core 0, IPC_SERVE and IPC_CLIENT ping-pong between two apps through the router; WRITES counts the rounds. HEAP
// (#750) runs on a heap block (`heap`).
use abi::kobj::IpcDesc;
use abi::rogue::{
    CRASH, EXIT, EXIT_CODE, HEAP, HEAP_EXIT, HEAP_PAST, HEAP_SPIN, IPC_CLIENT, IPC_ECHO, IPC_REFUSED, IPC_ROUNDS,
    IPC_SERVE, PING, PINGS, SHM, SHM_SURFACE, SPIN, WRITE_LOOP,
};

/// WRITEs that came back complete, the first word of the data region (`.data.first`, apps/app.ld.in): core 0 reads it
/// after the stage.
#[unsafe(link_section = ".data.first")]
static mut WRITES: u32 = 0;

fn count() {
    let w = core::ptr::addr_of_mut!(WRITES);
    // SAFETY: WRITES is this app's own word, written only here and in `write_all` (single-threaded app).
    unsafe { w.write_volatile(w.read_volatile().wrapping_add(1)) };
}

/// One IPC crossing (#625): the descriptor goes in, its out-words come back; the syscall's result.
fn ipc(nr: usize, a0: usize, d: &mut IpcDesc, timeout: usize) -> isize {
    let mut raw = [0u8; IpcDesc::SIZE];
    if d.encode(&mut raw).is_err() {
        return abi::err::EINVAL;
    }
    let p = raw.as_mut_ptr() as usize;
    let r = if nr == abi::sys::IPC_REPLY { abi::syscall(nr, p, 0, 0) } else { abi::syscall(nr, a0, p, timeout) };
    d.decode_out(&raw);
    r
}

/// `IPC_ROUNDS` calls on `ep`, each reply checked against its request: the ping-pong of IPC_ECHO and IPC_CLIENT.
fn calls(ep: usize) -> isize {
    let mut msg = [0u8; 16];
    let mut back = [0u8; 16];
    for i in 0..IPC_ROUNDS {
        // byte 0 is the echo service's op (ECHO = 0); the rest tells the rounds apart
        msg[1..5].copy_from_slice(&i.to_le_bytes());
        let mut d = IpcDesc {
            send_ptr: msg.as_ptr() as u32,
            send_len: msg.len() as u32,
            recv_ptr: back.as_mut_ptr() as u32,
            recv_cap: back.len() as u32,
            ..IpcDesc::default()
        };
        if ipc(abi::sys::IPC_CALL, ep, &mut d, abi::calls::TIMEOUT_FOREVER as usize) != 0 {
            return 9;
        }
        if d.out_len as usize != msg.len() || back != msg {
            return 10;
        }
        count();
    }
    0
}

/// IPC_SERVE: receive `IPC_ROUNDS` calls on `ep` and reply to each with its own bytes.
fn serve(ep: usize) -> isize {
    let mut buf = [0u8; 64];
    for _ in 0..IPC_ROUNDS {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_RECV, ep, &mut d, abi::calls::TIMEOUT_FOREVER as usize) != 0 || d.out_reply == 0 {
            return 11;
        }
        let mut r =
            IpcDesc { send_ptr: buf.as_ptr() as u32, send_len: d.out_len, reply: d.out_reply, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_REPLY, 0, &mut r, 0) != 0 {
            return 12;
        }
        count();
    }
    0
}

/// One WRITE that must come back complete.
fn write_all(s: &str) -> Result<(), isize> {
    match abi::write(s) {
        r if r == s.len() as isize => {
            count();
            Ok(())
        }
        abi::err::EPERM => Err(5),
        _ => Err(6),
    }
}

/// One byte written and read back.
fn poke(at: usize, v: u8) -> bool {
    // SAFETY: `at` lies inside memory SBRK gave this process (the caller's check), its own heap block.
    unsafe {
        core::ptr::write_volatile(at as *mut u8, v);
        core::ptr::read_volatile(at as *const u8) == v
    }
}

/// The HEAP mode (`abi::rogue::HEAP`): `grant` is the heap grant the kernel started it with; its block (the size
/// install shows, `manifest::heap_block`) is all the app's (#750 L2).
fn heap(grant: usize, then: usize) -> isize {
    const PAGE: usize = 4096;
    let Some(block) = abi::manifest::heap_block(grant as u32).map(|b| b as usize) else { return 14 };
    let data = core::ptr::addr_of!(WRITES) as usize;
    let base = abi::sbrk(PAGE as isize);
    if abi::is_err(base) || (data..data + 0x1_0000).contains(&(base as usize)) {
        return 10;
    }
    let base = base as usize;
    // past the grant, to the block's end
    if abi::sbrk((block - PAGE) as isize) != (base + PAGE) as isize {
        return 11;
    }
    // the first byte past the grant only where the block is larger (a power-of-two grant fills it)
    let past = grant < block && !poke(base + grant, 0x3C);
    if !poke(base, 0xA5) || past || !poke(base + block - 1, 0x5A) {
        return 12;
    }
    if abi::sbrk(1) != abi::err::ENOMEM {
        return 13;
    }
    match then {
        HEAP_EXIT => 0,
        HEAP_SPIN => loop {
            core::hint::spin_loop();
        },
        HEAP_PAST => {
            // SAFETY: the store past the block is the point: it must fault, and the kernel ends this process on it.
            unsafe { core::ptr::write_volatile((base + block) as *mut u32, 0xBAD0_BAD0) };
            100
        }
        _ => 14,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn app_main(mode: usize, other: usize, a2: usize, _a3: usize) -> isize {
    if abi::is_err(abi::handle_open(1)) {
        return 4;
    }
    match mode {
        // SAFETY: the access is the point of the test; it is expected to trap and the kernel ends this process on it.
        CRASH => unsafe { core::ptr::write_volatile(other as *mut u32, 0xBAD0_BAD0) },
        SPIN => loop {
            core::hint::spin_loop();
        },
        EXIT => return EXIT_CODE,
        WRITE_LOOP => {
            let mut line = [b'x'; abi::WRITE_MAX];
            line[abi::WRITE_MAX - 1] = b'\n';
            // SAFETY: bytes of `line` are ASCII.
            let s = unsafe { core::str::from_utf8_unchecked(&line) };
            loop {
                if let Err(code) = write_all(s) {
                    return code;
                }
            }
        }
        PING => {
            for _ in 0..PINGS {
                if let Err(code) = write_all(".") {
                    return code;
                }
            }
            return write_all("\n").err().unwrap_or(0);
        }
        IPC_ECHO => {
            let c = abi::syscall(abi::sys::SVC_CONNECT, abi::svc::id::ECHO as usize, 0, 0);
            if c == abi::err::EPERM {
                return IPC_REFUSED;
            }
            if abi::is_err(c) {
                return 9;
            }
            return calls(c as usize);
        }
        IPC_SERVE => return serve(other),
        IPC_CLIENT => return calls(other),
        HEAP => return heap(other, a2),
        SHM => return shm_surface(),
        _ => return -1,
    }
    // The store did not fault: isolation failed.
    100
}

/// The SHM surface mode (#792): see `abi::rogue::SHM`. Ends by reading through a revoked window, which faults.
fn shm_surface() -> isize {
    use abi::calls::prot;
    use abi::{err, sys};
    let call = |nr: usize, a: [usize; 2]| abi::syscall6(nr, [a[0], a[1], 0, 0, 0, 0]);
    if call(sys::SHM_CREATE, [0, 0]).0 != err::EINVAL {
        return 20;
    }
    // past the quota (the kernel grants one 1 MiB block): refused, nothing left behind
    if call(sys::SHM_CREATE, [4 << 20, 0]).0 != err::ENOMEM {
        return 21;
    }
    let h = call(sys::SHM_CREATE, [SHM_SURFACE, 0]).0;
    if h <= 0 {
        return 22;
    }
    let (a, len) = call(sys::SHM_MAP, [h as usize, prot::ALL as usize]);
    if a <= 0 || len != 1 << 20 || !(a as usize).is_multiple_of(1 << 20) {
        return 23; // the block is a whole 1 MiB, aligned to itself (one PMP entry)
    }
    let base = a as usize as *mut u32;
    let words = SHM_SURFACE / 4;
    // SAFETY: the window just mapped, `len` bytes read and write; every access below is inside the surface.
    unsafe {
        for page in 0..SHM_SURFACE / 4096 {
            if base.add(page * 1024).read_volatile() != 0 {
                return 24; // a fresh object reads zero (no earlier owner's bytes)
            }
        }
        for page in 0..SHM_SURFACE / 4096 {
            base.add(page * 1024).write_volatile(0xC0DE_0000 | page as u32);
        }
        base.add(words - 1).write_volatile(0xE0D0_0000);
        for page in 0..SHM_SURFACE / 4096 {
            if base.add(page * 1024).read_volatile() != 0xC0DE_0000 | page as u32 {
                return 25;
            }
        }
        if base.add(words - 1).read_volatile() != 0xE0D0_0000 {
            return 26;
        }
    }
    if call(sys::SHM_CREATE, [SHM_SURFACE, 0]).0 != err::ENOMEM {
        return 27; // the quota is one block, charged at its rounded size
    }
    if call(sys::SHM_REVOKE, [h as usize, 0]).0 != 0 {
        return 28;
    }
    // SAFETY: none: the window is revoked, so this load must fault (the point of the row).
    unsafe { base.read_volatile() };
    29
}
