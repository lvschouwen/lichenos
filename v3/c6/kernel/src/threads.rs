//! Threads on the C6 (#735): the stacks, the first frame of a new thread, the trap handler that drives
//! lichen_c6_sched, and the calls threads make (yield, sleep, exit by `ecall`). Single HP core, M-mode only: all
//! scheduler state is touched in trap context (interrupts off) or before the first thread starts, so `K` needs no
//! lock; threads read it only inside `irq_off`.
use crate::{hw, tick};
use lichen_c6_sched::{wdt::IdleWatch, Sched, Tid, MAX_THREADS, STACK_FILL};

/// The trap frame (start.S): word 0 mepc, word i register xi, `MSTATUS` mstatus; 16-byte aligned.
pub const FRAME: usize = 144;
pub const MSTATUS: usize = 128;
const _: () = assert!(FRAME.is_multiple_of(16) && MSTATUS + 4 <= FRAME && MSTATUS == 32 * 4);

core::arch::global_asm!(include_str!("start.S"), FRAME = const FRAME, MSTATUS = const MSTATUS);

/// mstatus for a new thread: MPP = M (bits 12:11), MPIE (bit 7) so `mret` enables interrupts in it.
const MSTATUS_THREAD: u32 = (3 << 11) | (1 << 7);
const MSTATUS_MIE: usize = 1 << 3;
/// mcause: interrupt flag, and the exception code of an M-mode `ecall`.
const MCAUSE_IRQ: u32 = 1 << 31;
const ECALL_M: u32 = 11;
/// `ecall` numbers (a7).
const SYS_YIELD: u32 = 0;
const SYS_SLEEP: u32 = 1;
const SYS_EXIT: u32 = 2;
/// Wait on queue a0 for at most a1 ms (0: no deadline); notify queue a0 (the esp-radio wait-queue primitives).
const SYS_WAIT: u32 = 3;
const SYS_NOTIFY: u32 = 4;
/// The RWDT once the tick feeds it: well under MWDT0's idle window plus timeout, so a dead tick resets through it.
const RWDT_TICK_MS: u32 = 1_000;

pub struct Kernel {
    pub sched: Sched,
    /// Each live thread's saved frame address (its stack pointer while it does not run).
    sp: [usize; MAX_THREADS],
    /// Where each thread's stack lies, for the high-water mark: (low address, words).
    stacks: [(usize, usize); MAX_THREADS],
    pub ticks: u64,
    pub watch: IdleWatch,
    /// Set by the idle thread, read and cleared by the tick.
    pub idle_flag: bool,
    /// Interrupts on a line nobody enabled (the line is masked at the first one).
    pub stray: u32,
    mwdt0_armed: bool,
}

struct KCell(core::cell::UnsafeCell<Kernel>);
// SAFETY: one HP core; `k()`'s callers keep every access in trap context or with interrupts off.
unsafe impl Sync for KCell {}

static K: KCell = KCell(core::cell::UnsafeCell::new(Kernel {
    sched: Sched::new(),
    sp: [0; MAX_THREADS],
    stacks: [(0, 0); MAX_THREADS],
    ticks: 0,
    watch: IdleWatch::new(),
    idle_flag: false,
    stray: 0,
    mwdt0_armed: false,
}));

/// # Safety
/// Trap context, or before the first thread starts, or inside `irq_off`: the only code running on the one core.
#[allow(clippy::mut_from_ref)]
unsafe fn k() -> &'static mut Kernel {
    // SAFETY: as the caller promises; no other reference is live while it uses this one.
    unsafe { &mut *K.0.get() }
}

/// Run `f` with interrupts off (a whole UART line, a consistent read of the kernel's counters).
pub fn irq_off<R>(f: impl FnOnce() -> R) -> R {
    let prev: usize;
    // SAFETY: clears mstatus.MIE and returns the old value; restored below.
    unsafe { core::arch::asm!("csrrci {0}, mstatus, 8", out(reg) prev, options(nomem, nostack)) };
    let r = f();
    if prev & MSTATUS_MIE != 0 {
        // SAFETY: sets mstatus.MIE back as it was.
        unsafe { core::arch::asm!("csrsi mstatus, 8", options(nomem, nostack)) };
    }
    r
}

/// A copy of the counters, the idle watch and each live thread's unused stack bytes, taken with interrupts off.
pub fn snapshot() -> (lichen_c6_sched::Stats, IdleWatch, u64, u32, [Option<usize>; MAX_THREADS]) {
    irq_off(|| {
        // SAFETY: interrupts are off (irq_off).
        let k = unsafe { k() };
        let mut unused = [None; MAX_THREADS];
        for (i, u) in unused.iter_mut().enumerate() {
            let (lo, words) = k.stacks[i];
            if k.sched.priority(Tid(i as u8)).is_some() && words > 0 {
                // SAFETY: the thread's own static stack, read only, interrupts off.
                let s = unsafe { core::slice::from_raw_parts(lo as *const u32, words) };
                *u = Some(lichen_c6_sched::stack_unused(s, STACK_FILL));
            }
        }
        (k.sched.stats, k.watch, k.ticks, k.stray, unused)
    })
}

/// Create a thread on `stack` running `entry` at `prio` (`None` for the idle thread, slot 0). The stack is filled
/// with `STACK_FILL` and gets the first frame at its top. Before `start` only.
///
/// # Safety
/// Before `start` (no thread runs, interrupts off); `stack` is used by nothing else, ever.
pub unsafe fn spawn(stack: &'static mut [u32], entry: fn() -> !, prio: Option<u8>) -> Option<Tid> {
    // SAFETY: as the caller promises.
    let k = unsafe { k() };
    let t = match prio {
        Some(p) => k.sched.spawn(p).ok()?,
        None => lichen_c6_sched::IDLE,
    };
    stack.fill(STACK_FILL);
    let lo = stack.as_ptr() as usize;
    let top = (lo + stack.len() * 4) & !15;
    let frame = top - FRAME;
    let f = frame as *mut u32;
    let gp: u32;
    // SAFETY: reads gp.
    unsafe { core::arch::asm!("mv {0}, gp", out(reg) gp, options(nomem, nostack)) };
    // SAFETY: `frame..top` lies inside `stack` (FRAME bytes below its aligned top).
    unsafe {
        for i in 0..FRAME / 4 {
            f.add(i).write(0);
        }
        f.write(entry as usize as u32); // mepc
        f.add(1).write(thread_exit as *const () as usize as u32); // ra: an entry never returns, but just in case
        f.add(3).write(gp);
        f.add(MSTATUS / 4).write(MSTATUS_THREAD);
    }
    k.sp[t.0 as usize] = frame;
    k.stacks[t.0 as usize] = (lo, stack.len());
    Some(t)
}

unsafe extern "C" {
    fn k_resume(frame: usize) -> !;
}

/// Run the threads: the scheduler picks the first one and its frame is resumed (MIE comes on with its mstatus).
///
/// # Safety
/// After every `spawn`, with the tick armed; never returns, and the caller's stack becomes the kernel stack.
pub unsafe fn start() -> ! {
    // SAFETY: as the caller promises (interrupts off).
    let k = unsafe { k() };
    k.sched.yield_now();
    k.sched.schedule(false);
    let sp = k.sp[k.sched.current().0 as usize];
    // SAFETY: a frame `spawn` built.
    unsafe { k_resume(sp) }
}

/// The trap handler (start.S): `frame` is the interrupted context's saved frame; returns the frame to resume.
#[no_mangle]
extern "C" fn k_trap(cause: u32, frame: usize) -> usize {
    // SAFETY: trap context, interrupts off.
    let k = unsafe { k() };
    k.sp[k.sched.current().0 as usize] = frame;
    let f = frame as *mut u32;
    let preempt = if cause & MCAUSE_IRQ != 0 {
        if cause & 0x1F != tick::LINE {
            // a line nobody enabled: mask it, or a level source re-traps forever and starves everything
            tick::mask(cause & 0x1F);
            k.stray = k.stray.saturating_add(1);
            return frame;
        }
        tick::ack();
        k.ticks += 1;
        if !k.mwdt0_armed {
            // armed at the first tick, not before: a tick that goes pending but never traps must end in the RWDT
            // (reason 9/16), not in an MWDT0 reset that looks like a starved idle thread (reason 7)
            tick::mwdt0_on();
            hw::rwdt_arm(RWDT_TICK_MS);
            k.mwdt0_armed = true;
        }
        hw::rwdt_feed(); // interrupts still arrive
        if core::mem::take(&mut k.idle_flag) || k.sched.current() == lichen_c6_sched::IDLE {
            k.watch.idle_ran(k.ticks);
        }
        if k.watch.feed(k.ticks) {
            tick::mwdt0_feed(); // and every thread, idle included, still gets the CPU
        }
        k.sched.tick(k.ticks);
        true
    } else if cause == ECALL_M {
        // SAFETY: the frame's words (start.S layout): mepc, a0 (x10), a1 (x11), a7 (x17).
        let (num, arg, arg1) = unsafe {
            f.write(f.read() + 4); // resume after the ecall
            (f.add(17).read(), f.add(10).read(), f.add(11).read())
        };
        match num {
            SYS_YIELD => k.sched.yield_now(),
            SYS_SLEEP => k.sched.sleep_until(k.ticks, k.ticks + arg as u64),
            SYS_EXIT => {
                let _ = k.sched.exit(k.sched.current());
            }
            SYS_WAIT => {
                // a deadline in ms is a wait in us, never early (deadline_after_us)
                let until =
                    (arg1 != 0).then(|| lichen_c6_sched::deadline_after_us(k.ticks, arg1 as u64 * 1000, tick::HZ));
                k.sched.wait(k.ticks, arg as u16, until);
            }
            SYS_NOTIFY => {
                let _ = k.sched.notify(arg as u16);
            }
            _ => {}
        }
        false
    } else {
        fault(cause, k.sched.current())
    };
    k.sched.schedule(preempt);
    k.sp[k.sched.current().0 as usize]
}

/// An exception in a thread or the kernel: report and stop. Interrupts stay off, so the tick stops feeding the RWDT
/// and MWDT0, and the chip resets within their timeouts; the P4 then sees a new ID line with the reset reason.
/// Takes the thread id, not the kernel state: k_trap's `&mut Kernel` is still live (rev-735 L8). A fault in kmain saved
/// its frame on the stack this handler now runs on, so mepc comes from the CSR, not the frame.
fn fault(cause: u32, thread: Tid) -> ! {
    use boot_core::console::Console;
    let mut con = hw::Uart;
    let (mepc, mtval): (u32, u32);
    // SAFETY: reads mepc and mtval; nothing nests (interrupts are off), so they are still this trap's.
    unsafe {
        core::arch::asm!("csrr {0}, mepc", "csrr {1}, mtval", out(reg) mepc, out(reg) mtval, options(nomem, nostack))
    };
    con.puts("\nc6 TRAP mcause ");
    con.hex32(cause);
    con.puts(" mepc ");
    con.hex32(mepc);
    con.puts(" mtval ");
    con.hex32(mtval);
    con.puts(" thread ");
    con.dec(thread.0 as u32);
    con.put(b'\n');
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
}

fn ecall(num: u32, arg: u32) {
    ecall2(num, arg, 0);
}

fn ecall2(num: u32, arg: u32, arg1: u32) {
    // SAFETY: an M-mode ecall into k_trap, which returns to the next instruction; a0, a1 and a7 are the arguments and
    // the thread's registers are saved and restored around it.
    unsafe { core::arch::asm!("ecall", in("x17") num, in("x10") arg, in("x11") arg1, options(nostack)) };
}

/// Wait on `queue` until a `notify` or `timeout_ms` (0: none). The caller re-checks its condition afterwards: a wake
/// says only that something may have changed.
pub fn wait(queue: u16, timeout_ms: u32) {
    ecall2(SYS_WAIT, queue as u32, timeout_ms);
}

/// Wake the highest-priority waiter on `queue` (none: nothing happens).
pub fn notify(queue: u16) {
    ecall(SYS_NOTIFY, queue as u32);
}

pub fn yield_now() {
    ecall(SYS_YIELD, 0);
}

/// Sleep for `ms` (1 kHz tick: one tick per ms).
pub fn sleep_ms(ms: u32) {
    ecall(SYS_SLEEP, ms);
}

fn thread_exit() -> ! {
    ecall(SYS_EXIT, 0);
    loop {
        yield_now();
    }
}

/// The idle thread's body: note that it ran, then wait for the next interrupt.
pub fn idle_mark() {
    irq_off(|| {
        // SAFETY: interrupts are off.
        unsafe { k() }.idle_flag = true;
    });
}
