//! System call dispatch (#624), table-driven: `lichen_kcore::syscall::gate` checks the number, the feature group and
//! the handle argument against `calls::TABLE` before any handler runs. Every pointer is checked against the caller's
//! own regions per direction (`forward::user_range`: copy-in from readable app memory, copy-out only into writable
//! app data, never text) with overflow-safe arithmetic, and the bytes go through a kernel buffer. On core 1 a WRITE is
//! forwarded to core 0 (#619): the range is checked and copied here on core 1, and core 0 sees only the kernel's copy,
//! never the U pointer.
use crate::kprint;
use crate::loader::STACK_RESERVE;
use crate::sched::{end_proc, End, Kernel, Pcb, State};
use lichen_abi::calls::Ret;
use lichen_abi::kobj::{copy_out_len, MemInfo, ProcInfo};
use lichen_abi::{err, sys, WRITE_MAX};
use lichen_kcore::forward::{user_buf, Dir};
use lichen_kcore::objects::Step;
use lichen_kcore::syscall::{abi_query, gate, Checked};

/// Core 1 has no console of its own (its UART path is a raw busy-wait, about 23 ms for a full WRITE with interrupts
/// off): its WRITE goes to core 0's console service over the mailbox (#619, `forward`). Returns whether the caller
/// gives up the CPU, or None where WRITE prints locally (core 0, qemu-virt).
fn forward_write(k: &mut Kernel, cur: usize, ptr: usize, len: usize) -> Option<bool> {
    #[cfg(feature = "esp32p4")]
    if <crate::sched::Sup as crate::sched::Supervise>::forwards(k) {
        return Some(crate::forward::write(k, cur, ptr, len));
    }
    let _ = (k, cur, ptr, len);
    None
}

/// What a handler did: a result for a0, or the caller gave up the CPU (it set a0 itself, or never returns).
enum Out {
    Ret(isize),
    /// A u64 in a0 (low) and a1 (high): `calls::Ret::Pair`, and `Ret::AddrLen`'s address and length.
    Pair(u64),
    /// The caller waits on an object (#625): it does not run until kcore wakes it.
    Block,
    GaveUp,
    Stays,
}

/// Returns true when the caller gives up the CPU.
pub fn dispatch(k: &mut Kernel, cur: usize) -> bool {
    let r = k.procs[cur].ctx.regs;
    let a = [r[10], r[11], r[12], r[13], r[14], r[15]];
    let out = match gate(r[17], a, &k.handles, cur) {
        Err(e) => Out::Ret(e),
        Ok(c) => handle(k, cur, c),
    };
    match out {
        Out::Ret(v) => {
            // a0 only, except TIME_MONO (`Ret::Pair`) and SHM_MAP's success (`Ret::AddrLen`), which return as `Pair`
            // (kcore `only_time_mono_and_shm_map_write_a1`)
            k.procs[cur].ctx.regs[10] = v as usize;
            false
        }
        Out::Pair(v) => {
            k.procs[cur].ctx.regs[10] = v as u32 as usize;
            k.procs[cur].ctx.regs[11] = (v >> 32) as u32 as usize;
            false
        }
        Out::Block => {
            // woken by kcore (`objects::Mach::wake`) with its result in a0
            k.procs[cur].state = State::Blocked;
            true
        }
        Out::GaveUp => true,
        Out::Stays => false,
    }
}

/// The handler of a call `gate` passed.
fn handle(k: &mut Kernel, cur: usize, c: Checked) -> Out {
    let [a0, a1, ..] = c.a;
    if let Some(done) = crate::ipc::syscall(k, cur, c.call.nr, c.a, c.obj) {
        return match done {
            crate::ipc::Done::Now(v) => Out::Ret(v),
            // the answer may have come already (the direct way): then a0 is set and the caller runs on
            crate::ipc::Done::Parked if k.procs[cur].state == State::Blocked => Out::GaveUp,
            crate::ipc::Done::Parked => Out::Stays,
        };
    }
    if let Some(step) = crate::objects::call(k, cur, c.call.nr, c.a, c.obj) {
        return match step {
            // SHM_MAP's success is the address in a0 and the object's length in a1 (#626, sdk.md gap 8)
            Step::Done(v) if c.call.ret == Ret::AddrLen && !err::is_code(v) => {
                Out::Pair((c.obj.map_or(0, |o| k.objects.shm.len_of(o)) as u64) << 32 | v as u32 as u64)
            }
            Step::Done(v) => Out::Ret(v),
            Step::Block => Out::Block,
        };
    }
    Out::Ret(match c.call.nr {
        sys::EXIT => {
            end_proc(k, cur, End::Exit(a0 as isize));
            return Out::GaveUp;
        }
        sys::WRITE => return write(k, cur, a0, a1),
        sys::YIELD => {
            k.procs[cur].ctx.regs[10] = 0;
            return Out::GaveUp;
        }
        sys::TICKS => k.ticks as isize,
        sys::SBRK => sbrk(&mut k.procs[cur], a0 as isize),
        sys::HANDLE_OPEN => k.handles.open(cur),
        sys::HANDLE_USE => 0,
        sys::TIME_MONO => return Out::Pair(crate::objects::now_us()),
        sys::ABI_QUERY => abi_query(a0, a1),
        sys::PROC_INFO => proc_info(k, cur, a0, a1),
        sys::MEMINFO => meminfo(k, cur, a0, a1),
        // `gate` passes only wired calls; a wired call without a handler here would be a kernel bug
        _ => err::ENOSYS,
    })
}

fn write(k: &mut Kernel, cur: usize, ptr: usize, len: usize) -> Out {
    if len > WRITE_MAX {
        return Out::Ret(err::EINVAL);
    }
    if len == 0 {
        return Out::Ret(0); // nothing to print; the pointer of an empty buffer is never checked (abi.md)
    }
    if !user_buf(&k.procs[cur].slot, ptr, len, Dir::In) {
        return Out::Ret(err::EFAULT);
    }
    match forward_write(k, cur, ptr, len) {
        Some(true) => Out::GaveUp,
        Some(false) => Out::Stays,
        None => {
            let mut buf = [0u8; WRITE_MAX];
            // SAFETY: len > 0 (an empty WRITE returned above), and [ptr, ptr+len) lies inside the caller's own slot
            // (checked above), which is mapped RAM; so `ptr` is a valid, non-null source.
            unsafe { core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), len) };
            kprint!("[{}] ", k.procs[cur].name);
            for &b in &buf[..len] {
                if b == b'\n' || (0x20..0x7F).contains(&b) {
                    kprint!("{}", b as char);
                }
            }
            Out::Ret(len as isize)
        }
    }
}

fn sbrk(t: &mut Pcb, incr: isize) -> isize {
    let limit = t.slot.data + t.slot.len - STACK_RESERVE;
    match t.brk.checked_add_signed(incr) {
        Some(nb) if nb < t.heap_start => err::EINVAL,
        Some(nb) if nb <= limit => {
            let old = t.brk;
            t.brk = nb;
            old as isize
        }
        Some(_) => err::ENOMEM,
        None => err::EINVAL,
    }
}

/// Copy-out (#624 decision 3): min(len, SIZE) bytes of `bytes` to [ptr, ...), which must be the caller's writable
/// data; returns SIZE (`kobj::copy_out_len`), or EFAULT with nothing written. A length of 0 writes nothing and its
/// pointer is never checked (abi.md, rev-625 L1): it asks only for SIZE.
fn copy_out(p: &Pcb, ptr: usize, len: usize, bytes: &[u8]) -> isize {
    let n = copy_out_len(len, bytes.len());
    if n == 0 {
        // nothing to write, and the pointer may be anything (0 included): copy_nonoverlapping wants a valid, non-null
        // pointer even for zero bytes, so it is never called with it (security review of rev-625 L1)
        return bytes.len() as isize;
    }
    if !user_buf(&p.slot, ptr, n, Dir::Out) {
        return err::EFAULT;
    }
    // SAFETY: [ptr, ptr+n) lies inside the caller's own data region (checked above), mapped RAM the kernel may write;
    // `bytes` is a kernel buffer, so the two never overlap.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, n) };
    bytes.len() as isize
}

fn proc_info(k: &Kernel, cur: usize, ptr: usize, len: usize) -> isize {
    let p = &k.procs[cur];
    let info = ProcInfo {
        pid: p.pid,
        parent: lichen_abi::kobj::PID_NONE, // every process today is the kernel's
        abi: p.abi,
        core: hart() as u8,
        name: ProcInfo::name_field(p.name).unwrap_or([0; ProcInfo::NAME_LEN]),
    };
    let mut b = [0u8; ProcInfo::SIZE];
    if info.encode(&mut b).is_err() {
        return err::EINVAL;
    }
    copy_out(p, ptr, len, &b)
}

fn meminfo(k: &Kernel, cur: usize, ptr: usize, len: usize) -> isize {
    let p = &k.procs[cur];
    let info = MemInfo {
        heap_start: p.heap_start as u32,
        brk: p.brk as u32,
        heap_limit: (p.slot.data + p.slot.len - STACK_RESERVE) as u32,
        stack_reserve: STACK_RESERVE as u32,
        // bytes of shared memory it has mapped now, and what it may create (#626)
        shm_mapped: crate::shm::mapped(k, cur),
        shm_quota: p.grant.limits.shm_max,
        psram_free: 0,
    };
    let mut b = [0u8; MemInfo::SIZE];
    // all u32 words: a 32-byte buffer cannot be short
    let _ = info.encode(&mut b);
    copy_out(p, ptr, len, &b)
}

fn hart() -> usize {
    #[cfg(feature = "esp32p4")]
    return crate::smp::hartid();
    #[cfg(not(feature = "esp32p4"))]
    0
}
