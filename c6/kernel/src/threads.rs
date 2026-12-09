//! Threads on the C6 (#735): the stacks, the first frame of a new thread, the trap handler that drives
//! lichen_c6_sched, and the calls threads make (yield, sleep, exit by `ecall`). Single HP core, M-mode only: all
//! scheduler state is touched in trap context (interrupts off) or before the first thread starts, so `K` needs no
//! lock; threads read it only inside `irq_off`.
use crate::{hw, tick};
use lichen_c6_sched::guard::{self, Entry, GUARD};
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
    /// Each thread's name, for the stack-overflow line.
    names: [&'static str; MAX_THREADS],
    /// The installed guards (#754): one per thread stack in slot order, then the kernel stack's; `n_guards` used.
    guards: [Entry; MAX_THREADS + 1],
    n_guards: usize,
    /// Why no guard went in, for the diag line (rev-754 L2).
    guard_error: Option<guard::PlanError>,
    /// The locked no-access entry over SPI1 (rev-735x M1), for the fault report.
    spi1: Option<Entry>,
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
    names: [""; MAX_THREADS],
    guards: [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; MAX_THREADS + 1],
    n_guards: 0,
    guard_error: None,
    spi1: None,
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
pub unsafe fn spawn(stack: &'static mut [u32], name: &'static str, entry: fn() -> !, prio: Option<u8>) -> Option<Tid> {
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
    // the high-water scan starts above the guard: a read of the guard faults once it is installed (#754)
    let g = GUARD as usize;
    k.stacks[t.0 as usize] = (lo + g, stack.len() - g / 4);
    k.names[t.0 as usize] = name;
    Some(t)
}

unsafe extern "C" {
    fn k_resume(frame: usize) -> !;
    /// link.ld: the kernel stack's low end (256-aligned, 16 KB).
    static _stack_bottom: u8;
}

/// The kernel stack's size (link.ld `. += 16K`).
const KSTACK: u32 = 16 * 1024;

/// What `install_guards` found and did, for the kernel's line.
pub struct GuardReport {
    pub cfg_found: [u32; 4],
    pub installed: usize,
    pub first: usize,
    /// The PMP entry that locks SPI1 (`guard::SPI1`), when it was planned and installed.
    pub spi1: Option<usize>,
    /// Why the stack guards were refused (none are installed then).
    pub error: Option<guard::PlanError>,
    /// Why the SPI1 lock was refused.
    pub spi1_error: Option<guard::PlanError>,
}

/// One locked no-access PMP entry over the lowest `GUARD` bytes of every thread stack and of the kernel stack (#754,
/// lichen_c6_sched::guard). After every `spawn` (which fills the stacks, guards included) and before `start`; the
/// entries hold until the next reset. Entries the ROM left in use are skipped. One more locked no-access entry covers
/// the SPI1 register block (`guard::SPI1`, rev-735x M1): the kernel runs from flash (XIP) and must never drive the
/// flash itself, so any SPI1 access faults. The two plans are independent and the SPI1 lock is planned first: a
/// shortage of entries drops the stack guards, never the flash lock; each outcome is in the report.
///
/// # Safety
/// Before `start`, interrupts off; nothing reads or writes the guard words afterwards (the high-water scan starts
/// above them).
pub unsafe fn install_guards() -> GuardReport {
    // SAFETY: as the caller promises.
    let k = unsafe { k() };
    let cfg_found = [pmpcfg_read(0), pmpcfg_read(1), pmpcfg_read(2), pmpcfg_read(3)];
    let mut cfg = [0u8; guard::PMP_ENTRIES];
    for (i, b) in cfg.iter_mut().enumerate() {
        *b = (cfg_found[i / 4] >> ((i % 4) * 8)) as u8;
    }
    let mut stacks = [(0u32, 0u32); MAX_THREADS + 1];
    let mut n = 0;
    for i in 0..MAX_THREADS {
        let (above, words) = k.stacks[i];
        if words > 0 {
            stacks[n] = ((above - GUARD as usize) as u32, (words * 4) as u32 + GUARD);
            n += 1;
        }
    }
    stacks[n] = (&raw const _stack_bottom as u32, KSTACK);
    n += 1;
    let addr: [u32; guard::PMP_ENTRIES] = core::array::from_fn(pmpaddr_read);
    // the SPI1 lock is planned first: a shortage of entries drops stack guards, never the flash lock (rev-736 M4)
    let mut plan = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; MAX_THREADS + 1];
    let plans = guard::plan_all(&stacks[..n], &cfg, &addr, &mut plan);
    let (spi1_plan, stacks_plan) = (plans.spi1, plans.stacks);
    let mut report = GuardReport {
        cfg_found,
        installed: 0,
        first: 0,
        spi1: spi1_plan.as_ref().ok().map(|e| e.index),
        error: stacks_plan.err(),
        spi1_error: spi1_plan.as_ref().err().copied(),
    };
    let chosen = stacks_plan.ok().map(|_| &plan[..n]).unwrap_or(&[]);
    for e in chosen.iter().chain(spi1_plan.as_ref().ok()) {
        pmpaddr_write(e.index, e.pmpaddr);
        let w = e.index / 4;
        pmpcfg_write(w, guard::cfg_word_with(pmpcfg_read(w), e.index, guard::CFG_GUARD));
    }
    k.guard_error = report.error;
    k.spi1 = spi1_plan.ok();
    if report.error.is_none() {
        k.guards = plan;
        k.n_guards = n;
        report.installed = n;
        report.first = plan[0].index;
    }
    report
}

/// Whether the SPI1 lock is installed.
pub fn spi1_locked() -> bool {
    irq_off(|| {
        // SAFETY: interrupts are off (irq_off).
        unsafe { k() }.spi1.is_some()
    })
}

/// What the guards came to, for the diag line: how many are in, or why none is (rev-754 L2).
pub fn guards() -> lichen_c6_diag::Guards {
    use lichen_c6_diag::Guards;
    irq_off(|| {
        // SAFETY: interrupts are off (irq_off).
        let k = unsafe { k() };
        match k.guard_error {
            None => Guards::Installed(k.n_guards as u32),
            Some(guard::PlanError::Layout(_) | guard::PlanError::Region) => Guards::Layout,
            Some(guard::PlanError::Overlap(_)) => Guards::Overlap,
            Some(guard::PlanError::Entries) => Guards::Entries,
            Some(guard::PlanError::Shadowed(_)) => Guards::Shadowed,
        }
    })
}

fn pmpcfg_read(w: usize) -> u32 {
    let v: u32;
    // SAFETY: reads a pmpcfg CSR (0x3A0..0x3A3).
    unsafe {
        match w {
            0 => core::arch::asm!("csrr {0}, 0x3a0", out(reg) v, options(nomem, nostack)),
            1 => core::arch::asm!("csrr {0}, 0x3a1", out(reg) v, options(nomem, nostack)),
            2 => core::arch::asm!("csrr {0}, 0x3a2", out(reg) v, options(nomem, nostack)),
            _ => core::arch::asm!("csrr {0}, 0x3a3", out(reg) v, options(nomem, nostack)),
        }
    }
    v
}

fn pmpcfg_write(w: usize, v: u32) {
    // SAFETY: writes a pmpcfg CSR; only the guard entries' bytes change (cfg_word_with keeps the others).
    unsafe {
        match w {
            0 => core::arch::asm!("csrw 0x3a0, {0}", in(reg) v, options(nostack)),
            1 => core::arch::asm!("csrw 0x3a1, {0}", in(reg) v, options(nostack)),
            2 => core::arch::asm!("csrw 0x3a2, {0}", in(reg) v, options(nostack)),
            _ => core::arch::asm!("csrw 0x3a3, {0}", in(reg) v, options(nostack)),
        }
    }
}

/// pmpaddr0..15 are CSRs 0x3B0..0x3BF; the CSR number is an immediate, hence one arm per entry.
fn pmpaddr_read(i: usize) -> u32 {
    let mut v = 0;
    macro_rules! r {
        ($($n:literal => $csr:literal),*) => {
            match i {
                $($n => core::arch::asm!(concat!("csrr {0}, ", $csr), out(reg) v, options(nomem, nostack)),)*
                _ => {}
            }
        };
    }
    // SAFETY: reads the address of one PMP entry.
    unsafe {
        r!(0 => "0x3b0", 1 => "0x3b1", 2 => "0x3b2", 3 => "0x3b3", 4 => "0x3b4", 5 => "0x3b5", 6 => "0x3b6",
           7 => "0x3b7", 8 => "0x3b8", 9 => "0x3b9", 10 => "0x3ba", 11 => "0x3bb", 12 => "0x3bc", 13 => "0x3bd",
           14 => "0x3be", 15 => "0x3bf")
    }
    v
}

fn pmpaddr_write(i: usize, v: u32) {
    macro_rules! w {
        ($($n:literal => $csr:literal),*) => {
            match i {
                $($n => core::arch::asm!(concat!("csrw ", $csr, ", {0}"), in(reg) v, options(nostack)),)*
                _ => {}
            }
        };
    }
    // SAFETY: writes the address of one PMP entry before its cfg byte enables (and locks) it.
    unsafe {
        w!(0 => "0x3b0", 1 => "0x3b1", 2 => "0x3b2", 3 => "0x3b3", 4 => "0x3b4", 5 => "0x3b5", 6 => "0x3b6",
           7 => "0x3b7", 8 => "0x3b8", 9 => "0x3b9", 10 => "0x3ba", 11 => "0x3bb", 12 => "0x3bc", 13 => "0x3bd",
           14 => "0x3be", 15 => "0x3bf")
    }
}

/// A load or store access fault (start.S's fast path: it never pushes a frame, since the faulting thread's `sp` may
/// sit in its guard): name the stack whose guard was hit, or report the access. Then stop with interrupts off: the
/// tick stops feeding the 1 s RWDT and the chip resets, the stage counting it as a watchdog reset (crash-loop record).
#[no_mangle]
#[link_section = ".rwtext.k_access_fault"]
extern "C" fn k_access_fault(cause: u32, sp: u32) -> ! {
    use boot_core::console::Console;
    let (mepc, mtval): (u32, u32);
    // SAFETY: reads mepc and mtval of this trap (nothing nests).
    unsafe {
        core::arch::asm!("csrr {0}, mepc", "csrr {1}, mtval", out(reg) mepc, out(reg) mtval, options(nomem, nostack))
    };
    // Raw copies, never a reference (rev-754 L3): the fault may hit while k_trap holds `&mut Kernel` (an overflow of
    // the kernel stack into its guard), and a second reference to it would alias that one.
    let kp = K.0.get();
    // SAFETY: plain reads of Copy fields through a raw pointer; one core, interrupts off, nothing writes them now.
    let (guards, n_guards, stacks, names, spi1) = unsafe {
        (
            (&raw const (*kp).guards).read(),
            (&raw const (*kp).n_guards).read(),
            (&raw const (*kp).stacks).read(),
            (&raw const (*kp).names).read(),
            (&raw const (*kp).spi1).read(),
        )
    };
    // SAFETY: as above; reads only the scheduler's `current` field (a Tid at Sched::CURRENT_OFFSET), no copy of the rest.
    let current: Tid = unsafe { (&raw const (*kp).sched).cast::<u8>().add(Sched::CURRENT_OFFSET).cast::<Tid>().read() };
    let mut con = hw::Uart;
    con.puts("\nc6 FAULT ");
    if spi1.is_some_and(|e| guard::guard_of(&[e], mtval).is_some()) {
        con.puts("spi1 access (XIP: the C6 never drives its own flash) ");
    }
    match guard::guard_of(&guards[..n_guards.min(guards.len())], mtval) {
        Some(g) => {
            con.puts("stack overflow thread=");
            // the guards are in slot order of the live threads, then the kernel stack
            let live: [usize; MAX_THREADS] = core::array::from_fn(|i| i);
            let mut seen = 0;
            let mut name = "kernel";
            for i in live {
                if stacks[i].1 > 0 {
                    if seen == g {
                        name = names[i];
                        break;
                    }
                    seen += 1;
                }
            }
            con.puts(name);
        }
        None => con.puts(if cause == 7 { "store access" } else { "load access" }),
    }
    con.puts(" addr ");
    con.hex32(mtval);
    con.puts(" mepc ");
    con.hex32(mepc);
    con.puts(" sp ");
    con.hex32(sp);
    con.puts(" thread ");
    con.dec(current.0 as u32);
    con.put(b'\n');
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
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

/// The 1 kHz tick: ack, count, arm and feed the watchdogs, then let the scheduler rotate.
#[inline(always)]
fn tick_irq(k: &mut Kernel) {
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
}

/// The trap handler (start.S): `frame` is the interrupted context's saved frame; returns the frame to resume.
#[no_mangle]
#[link_section = ".rwtext.k_trap"]
extern "C" fn k_trap(cause: u32, frame: usize) -> usize {
    // SAFETY: trap context, interrupts off.
    let k = unsafe { k() };
    k.sp[k.sched.current().0 as usize] = frame;
    let f = frame as *mut u32;
    let preempt = if cause & MCAUSE_IRQ != 0 {
        if cause & 0x1F == crate::sdio::LINE {
            // the SDIO slave: latch and clear its status, wake its thread (it preempts at once: priority 4)
            crate::sdio::isr();
            let _ = k.sched.notify(crate::sdio::Q_SDIO);
        } else if cause & 0x1F != tick::LINE {
            // a line nobody enabled: mask it, or a level source re-traps forever and starves everything
            tick::mask(cause & 0x1F);
            k.stray = k.stray.saturating_add(1);
            return frame;
        } else {
            tick_irq(k);
        }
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
