//! Threads on the C6 (#735): the stacks, the first frame of a new thread, the trap handler that drives
//! lichen_c6_sched, and the calls threads make (yield, sleep, exit by `ecall`). Single HP core, M-mode only: all
//! scheduler state is touched in trap context (interrupts off) or before the first thread starts, so `K` needs no
//! lock; threads read it only inside `irq_off`.
use crate::{hw, tick};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use lichen_c6_sched::guard::{self, Entry, GUARD};
use lichen_c6_sched::pool::{Ids, PoolError, RADIO_SLOTS, StackPool};
use lichen_c6_sched::{MAX_THREADS, STACK_FILL, Sched, SchedError, Tid, wdt::IdleWatch};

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
/// Sleep until the absolute tick a1:a0; wait on queue a0 until the absolute tick a2:a1 when a3 != 0, else without a
/// deadline (esp-radio's `usleep_until` and `wait_until`, #735).
const SYS_SLEEP_UNTIL: u32 = 5;
const SYS_WAIT_UNTIL: u32 = 6;
/// The RWDT once the tick feeds it: well under MWDT0's idle window plus timeout, so a dead tick resets through it.
const RWDT_TICK_MS: u32 = 1_000;

/// Whose stack a PMP guard sits under, for the overflow report: a static thread stack (by slot), a radio pool slot
/// (its current owner named at fault time) or the kernel stack.
#[derive(Clone, Copy)]
enum Owner {
    Thread(u8),
    Pool(u8),
    Kernel,
}

/// Guards: the static thread stacks, the radio pool slots, the kernel stack.
const GUARDS: usize = MAX_THREADS + RADIO_SLOTS + 1;

/// Usable bytes of one radio pool stack: esp-radio's Compat timer task asks 8192, the largest request (#735); the
/// bench's `largest_request` and the stacks' high-water marks size it down later.
pub const POOL_BYTES: usize = 8192;
const POOL_WORDS: usize = (POOL_BYTES + GUARD as usize) / 4;
#[repr(C, align(256))]
struct PoolStack([u32; POOL_WORDS]);
const _: () = assert!(core::mem::size_of::<PoolStack>().is_multiple_of(GUARD as usize));
static mut POOL: [PoolStack; RADIO_SLOTS] = [const { PoolStack([0; POOL_WORDS]) }; RADIO_SLOTS];
/// A copy of each pool thread's name (esp-radio passes a borrowed `&str`).
static mut POOL_NAMES: [[u8; 16]; RADIO_SLOTS] = [[0; 16]; RADIO_SLOTS];

/// Set by `k_trap` while the radio's interrupt handler runs: adapter calls then act on the scheduler directly, since an
/// `ecall` from inside the trap would re-enter `trap_common` on the live kernel stack.
static IN_ISR: AtomicBool = AtomicBool::new(false);
/// Set once the first thread runs (esp-radio's `initialized`).
static STARTED: AtomicBool = AtomicBool::new(false);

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
    /// The installed guards (#754) and whose stack each one sits under; `n_guards` used.
    guards: [Entry; GUARDS],
    owners: [Owner; GUARDS],
    n_guards: usize,
    /// The radio's stack pool (#735): which thread holds which slot.
    pub pool: StackPool<RADIO_SLOTS>,
    /// The wait-queue ids esp-radio's semaphores hold.
    pub ids: Ids,
    /// Each thread's esp-radio thread semaphore (0: none yet), created on first use.
    sem: [usize; MAX_THREADS],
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
    guards: [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; GUARDS],
    owners: [Owner::Kernel; GUARDS],
    n_guards: 0,
    pool: StackPool::new(POOL_BYTES),
    ids: Ids::new(),
    sem: [0; MAX_THREADS],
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
    // the high-water scan starts above the guard: a read of the guard faults once it is installed (#754)
    k.setup(t, &mut stack[GUARD as usize / 4..], name, entry as usize, [0, 0]);
    Some(t)
}

impl Kernel {
    /// Fill `usable` (a stack above its guard) with `STACK_FILL`, build the first frame at its top (mepc `pc`, a0 and
    /// a1 `args`), and record it for slot `t`.
    fn setup(&mut self, t: Tid, usable: &mut [u32], name: &'static str, pc: usize, args: [usize; 2]) {
        usable.fill(STACK_FILL);
        let lo = usable.as_ptr() as usize;
        let top = (lo + usable.len() * 4) & !15;
        let frame = top - FRAME;
        let f = frame as *mut u32;
        let gp: u32;
        // SAFETY: reads gp.
        unsafe { core::arch::asm!("mv {0}, gp", out(reg) gp, options(nomem, nostack)) };
        // SAFETY: `frame..top` lies inside `usable` (FRAME bytes below its aligned top).
        unsafe {
            for i in 0..FRAME / 4 {
                f.add(i).write(0);
            }
            f.write(pc as u32); // mepc
            f.add(1).write(thread_exit as *const () as usize as u32); // ra: an entry never returns, but just in case
            f.add(3).write(gp);
            f.add(10).write(args[0] as u32);
            f.add(11).write(args[1] as u32);
            f.add(MSTATUS / 4).write(MSTATUS_THREAD);
        }
        self.sp[t.0 as usize] = frame;
        self.stacks[t.0 as usize] = (lo, usable.len());
        self.names[t.0 as usize] = name;
        self.sem[t.0 as usize] = 0;
    }

    /// A thread ended (slot `t` is free in the scheduler): give its pool stack back and forget its stack and name.
    /// Its thread semaphore, if it had one, is not freed (a heap block and a queue id per ended radio thread).
    fn reap(&mut self, t: Tid) {
        let _ = self.pool.release(t.0);
        self.stacks[t.0 as usize] = (0, 0);
        self.names[t.0 as usize] = "";
        self.sem[t.0 as usize] = 0;
    }
}

/// Why `spawn_pooled` refused (the radio's task_create panics with it: the fields are read through `Debug`).
#[derive(Debug, Clone, Copy)]
pub enum SpawnError {
    Sched(#[allow(dead_code)] SchedError),
    Pool(#[allow(dead_code)] PoolError),
}

/// A thread at run time (esp-radio's `task_create`, #735) on a radio pool stack of at least `bytes`, starting at `pc`
/// with a0, a1 = `args`. From a thread only, never from the trap; switches to it at once when it outranks the caller.
pub fn spawn_pooled(name: &str, pc: usize, args: [usize; 2], prio: u8, bytes: usize) -> Result<Tid, SpawnError> {
    assert!(!in_isr(), "c6: thread created from an interrupt");
    let t = irq_off(|| {
        // SAFETY: interrupts are off (irq_off), the trap cannot run.
        let k = unsafe { k() };
        let t = k.sched.spawn(prio).map_err(SpawnError::Sched)?;
        let slot = match k.pool.take(t.0, bytes) {
            Ok(s) => s,
            Err(e) => {
                let _ = k.sched.exit(t);
                return Err(SpawnError::Pool(e));
            }
        };
        // SAFETY: pool slot `slot` belongs to `t` alone from now until `reap`; its name buffer too.
        let (usable, name) = unsafe {
            let stack = &mut (*(&raw mut POOL).cast::<PoolStack>().add(slot)).0;
            let buf = &mut *(&raw mut POOL_NAMES).cast::<[u8; 16]>().add(slot);
            let n = name.len().min(buf.len());
            buf.fill(0);
            buf[..n].copy_from_slice(&name.as_bytes()[..n]);
            let name: &'static str = core::str::from_utf8(&buf[..n]).unwrap_or("radio");
            (&mut stack[GUARD as usize / 4..], name)
        };
        k.setup(t, usable, name, pc, args);
        Ok(t)
    })?;
    yield_now(); // the scheduler decides: the new thread runs first when it outranks this one
    Ok(t)
}

/// Whether the radio's interrupt handler is running (adapter calls must not `ecall` then).
pub fn in_isr() -> bool {
    IN_ISR.load(Relaxed)
}

/// Whether the threads run (esp-radio's `initialized`).
pub fn started() -> bool {
    STARTED.load(Relaxed)
}

/// The running thread.
pub fn current() -> Tid {
    irq_off(|| {
        // SAFETY: interrupts are off (irq_off; in the trap they are off already).
        unsafe { k() }.sched.current()
    })
}

/// A thread's priority (`None`: not a live thread).
pub fn priority(t: Tid) -> Option<u8> {
    irq_off(|| {
        // SAFETY: interrupts are off.
        unsafe { k() }.sched.priority(t)
    })
}

/// Change a thread's priority; switch when that is due.
pub fn set_priority(t: Tid, prio: u8) {
    let due = irq_off(|| {
        // SAFETY: interrupts are off.
        unsafe { k() }.sched.set_priority(t, prio).unwrap_or(false)
    });
    if due && !in_isr() {
        yield_now();
    }
}

/// End thread `t` (esp-radio's `schedule_task_deletion`): the current one never returns, another one is gone at once.
pub fn delete(t: Tid) {
    if t == current() {
        thread_exit()
    }
    irq_off(|| {
        // SAFETY: interrupts are off.
        let k = unsafe { k() };
        if k.sched.exit(t).is_ok() {
            k.reap(t);
        }
    })
}

/// End the current thread.
pub fn exit_current() -> ! {
    thread_exit()
}

/// The current thread's esp-radio thread semaphore, made by `make` on first use (outside `irq_off`: it allocates and
/// creates a wait queue).
pub fn thread_semaphore(make: impl FnOnce() -> usize) -> usize {
    let t = current();
    // SAFETY (both): interrupts are off.
    let have = irq_off(|| unsafe { k() }.sem[t.0 as usize]);
    if have != 0 {
        return have;
    }
    let s = make();
    irq_off(|| unsafe { k() }.sem[t.0 as usize] = s);
    s
}

/// A wait-queue id for esp-radio (`None`: all taken).
pub fn queue_create() -> Option<u16> {
    irq_off(|| {
        // SAFETY: interrupts are off.
        unsafe { k() }.ids.take()
    })
}

/// Give a wait-queue id back; its kept notify goes with it. False when the id was not handed out.
pub fn queue_delete(q: u16) -> bool {
    irq_off(|| {
        // SAFETY: interrupts are off.
        let k = unsafe { k() };
        k.sched.forget(q);
        k.ids.release(q)
    })
}

/// The radio's pool and queue-id numbers for its status line: (slots in use, peak, largest request, queue ids in
/// use, peak).
pub fn radio_counts() -> (usize, usize, usize, u32, u32) {
    irq_off(|| {
        // SAFETY: interrupts are off.
        let k = unsafe { k() };
        (k.pool.in_use(), k.pool.in_use_peak, k.pool.largest_request, k.ids.in_use(), k.ids.peak)
    })
}

/// (tick, microseconds on SYSTIMER), read together.
pub fn now() -> (u64, u64) {
    irq_off(|| {
        // SAFETY: interrupts are off.
        (unsafe { k() }.ticks, hw::systimer() / 16)
    })
}

/// The tick at which `target_us` (SYSTIMER microseconds) has passed, never early.
pub fn tick_at_us(target_us: u64) -> u64 {
    let (t, us) = now();
    lichen_c6_sched::deadline_at_us(t, us, target_us, tick::HZ)
}

/// Trap context only (`IN_ISR`): notify `queue` from the radio's interrupt; true when the woken thread outranks the
/// interrupted one (k_trap switches at its end either way).
pub fn isr_notify(queue: u16) -> bool {
    debug_assert!(in_isr());
    // SAFETY: trap context, interrupts off, and k_trap holds no reference to the kernel while the radio handler runs.
    unsafe { k() }.sched.notify(queue) == Some(true)
}

/// Trap context only: ask for a switch at the end of the interrupt (esp-radio's `yield_task_from_isr`).
pub fn isr_yield() {
    debug_assert!(in_isr());
    // SAFETY: as `isr_notify`.
    unsafe { k() }.sched.yield_now();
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
    let mut stacks = [(0u32, 0u32); GUARDS];
    let mut owners = [Owner::Kernel; GUARDS];
    let mut n = 0;
    for (i, &(above, words)) in k.stacks.iter().enumerate().take(MAX_THREADS) {
        if words > 0 {
            stacks[n] = ((above - GUARD as usize) as u32, (words * 4) as u32 + GUARD);
            owners[n] = Owner::Thread(i as u8);
            n += 1;
        }
    }
    // the radio's pool slots, guarded now although empty: an entry is locked until reset (#735)
    for j in 0..RADIO_SLOTS {
        // SAFETY: the address of a static, no access.
        let lo = unsafe { (&raw const POOL).cast::<PoolStack>().add(j) } as u32;
        stacks[n] = (lo, core::mem::size_of::<PoolStack>() as u32);
        owners[n] = Owner::Pool(j as u8);
        n += 1;
    }
    stacks[n] = (&raw const _stack_bottom as u32, KSTACK);
    owners[n] = Owner::Kernel;
    n += 1;
    let addr: [u32; guard::PMP_ENTRIES] = core::array::from_fn(pmpaddr_read);
    // the SPI1 lock is planned first: a shortage of entries drops stack guards, never the flash lock (rev-736 M4)
    let mut plan = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; GUARDS];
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
        k.owners = owners;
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
#[unsafe(no_mangle)]
#[unsafe(link_section = ".rwtext.k_access_fault")]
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
    let (guards, n_guards, owners, names, pool, spi1) = unsafe {
        (
            (&raw const (*kp).guards).read(),
            (&raw const (*kp).n_guards).read(),
            (&raw const (*kp).owners).read(),
            (&raw const (*kp).names).read(),
            (&raw const (*kp).pool).read(),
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
            let name = match owners[g] {
                Owner::Thread(i) => names[i as usize],
                Owner::Pool(j) => pool.owner(j as usize).map_or("radio-pool", |t| names[t as usize]),
                Owner::Kernel => "kernel",
            };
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
    STARTED.store(true, Relaxed);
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

/// The radio's CPU line, and whether this build has the radio (the recovery build has none, #734).
const RADIO: bool = cfg!(feature = "radio");
#[cfg(feature = "radio")]
const RADIO_LINE: u32 = crate::radio::LINE;
#[cfg(not(feature = "radio"))]
const RADIO_LINE: u32 = 16;

/// The trap handler (start.S): `frame` is the interrupted context's saved frame; returns the frame to resume.
#[unsafe(no_mangle)]
#[unsafe(link_section = ".rwtext.k_trap")]
extern "C" fn k_trap(cause: u32, frame: usize) -> usize {
    let cur = current_in_trap();
    // SAFETY: trap context, interrupts off; this reference ends before the radio handler runs (it takes its own).
    unsafe { k() }.sp[cur.0 as usize] = frame;
    let line = cause & 0x1F;
    #[cfg(feature = "radio")]
    if cause & MCAUSE_IRQ != 0 && line == crate::radio::LINE {
        // the Wi-Fi MAC/PWR interrupt: esp-radio's handler calls back into the adapter (notify, yield, malloc), which
        // sees IN_ISR and works on the scheduler directly; no reference to the kernel is live across it
        IN_ISR.store(true, Relaxed);
        #[cfg(not(feature = "ble"))]
        crate::radio::isr();
        #[cfg(feature = "ble")]
        crate::ble::isr();
        IN_ISR.store(false, Relaxed);
    }
    // SAFETY: trap context, interrupts off; the only reference from here on.
    let k = unsafe { k() };
    let f = frame as *mut u32;
    let preempt = if cause & MCAUSE_IRQ != 0 {
        if RADIO && line == RADIO_LINE {
            // handled above
        } else if line == tick::SWI_LINE {
            // a switch a thread deferred while its interrupts were off (notify, yield, a new thread)
            tick::swi_clear();
        } else if line == crate::sdio::LINE {
            // the SDIO slave: latch and clear its status, wake its thread (it preempts at once: priority 4)
            crate::sdio::isr();
            let _ = k.sched.notify(crate::sdio::Q_SDIO);
        } else if line != tick::LINE {
            // a line nobody enabled: mask it, or a level source re-traps forever and starves everything
            tick::mask(line);
            k.stray = k.stray.saturating_add(1);
            return frame;
        } else {
            tick_irq(k);
        }
        true
    } else if cause == ECALL_M {
        // SAFETY: the frame's words (start.S layout): mepc, a0..a3 (x10..x13), a7 (x17).
        let (num, a) = unsafe {
            f.write(f.read() + 4); // resume after the ecall
            (f.add(17).read(), [f.add(10).read(), f.add(11).read(), f.add(12).read(), f.add(13).read()])
        };
        syscall(k, num, a);
        false
    } else {
        fault(cause, k.sched.current())
    };
    k.sched.schedule(preempt);
    k.sp[k.sched.current().0 as usize]
}

/// The current thread, read without keeping a reference (k_trap's first step).
#[inline(always)]
fn current_in_trap() -> Tid {
    // SAFETY: trap context, interrupts off; a short-lived shared read.
    unsafe { &*K.0.get() }.sched.current()
}

/// One `ecall` from a thread (k_trap): `a` are its a0..a3.
#[inline(always)]
fn syscall(k: &mut Kernel, num: u32, a: [u32; 4]) {
    let abs = |lo: u32, hi: u32| (hi as u64) << 32 | lo as u64;
    match num {
        SYS_YIELD => k.sched.yield_now(),
        SYS_SLEEP => k.sched.sleep_until(k.ticks, k.ticks + a[0] as u64),
        SYS_SLEEP_UNTIL => k.sched.sleep_until(k.ticks, abs(a[0], a[1])),
        SYS_EXIT => {
            let t = k.sched.current();
            if k.sched.exit(t).is_ok() {
                k.reap(t); // its stack is not in use any more: this handler runs on the kernel stack
            }
        }
        SYS_WAIT => {
            // a deadline in ms is a wait in us, never early (deadline_after_us)
            let until = (a[1] != 0).then(|| lichen_c6_sched::deadline_after_us(k.ticks, a[1] as u64 * 1000, tick::HZ));
            k.sched.wait(k.ticks, a[0] as u16, until);
        }
        SYS_WAIT_UNTIL => k.sched.wait(k.ticks, a[0] as u16, (a[3] != 0).then(|| abs(a[1], a[2]))),
        SYS_NOTIFY => {
            let _ = k.sched.notify(a[0] as u16);
        }
        _ => {}
    }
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
    ecall4(num, [arg, 0, 0, 0]);
}

fn ecall2(num: u32, arg: u32, arg1: u32) {
    ecall4(num, [arg, arg1, 0, 0]);
}

fn ecall4(num: u32, a: [u32; 4]) {
    // an ecall inside the trap would re-enter trap_common and reset sp onto the live kernel stack
    assert!(!in_isr(), "c6: blocking call from an interrupt");
    if num != SYS_EXIT && !irqs_on() {
        // Interrupts off: the caller holds a critical section (an esp-sync lock). A FreeRTOS port only pends the switch
        // then, and esp-radio relies on it: CompatSemaphore waits *inside* its lock ("the task will go to sleep when
        // the above critical section is released"). So the call changes the scheduler's state now (waiting, sleeping,
        // a woken thread) and the switch waits for the software interrupt, which fires when the caller turns
        // interrupts back on. Bench a48f2bac/d1d20c12: switching at once panicked "lock is not reentrant".
        DEFERRED.fetch_add(1, Relaxed);
        // SAFETY: interrupts are off, so the trap cannot run; the only reference to the kernel state.
        irq_off(|| syscall(unsafe { k() }, num, a));
        tick::swi_raise();
        return;
    }
    // SAFETY: an M-mode ecall into k_trap, which returns to the next instruction; a0..a3 and a7 are the arguments and
    // the thread's registers are saved and restored around it.
    unsafe {
        core::arch::asm!("ecall", in("x17") num, in("x10") a[0], in("x11") a[1], in("x12") a[2], in("x13") a[3],
            options(nostack))
    };
}

/// Sleep until the absolute tick `t` (now or earlier: a yield).
pub fn sleep_until_tick(t: u64) {
    ecall4(SYS_SLEEP_UNTIL, [t as u32, (t >> 32) as u32, 0, 0]);
}

/// Wait on `queue` until a `notify`, or until the absolute tick `until` (`None`: no deadline). A deadline not in the
/// future is a yield, never a wait without one.
pub fn wait_until_tick(queue: u16, until: Option<u64>) {
    let t = until.unwrap_or(0);
    ecall4(SYS_WAIT_UNTIL, [queue as u32, t as u32, (t >> 32) as u32, until.is_some() as u32]);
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

/// Whether mstatus.MIE is set (a thread outside any critical section).
fn irqs_on() -> bool {
    let m: usize;
    // SAFETY: reads mstatus.
    unsafe { core::arch::asm!("csrr {0}, mstatus", out(reg) m, options(nomem, nostack)) };
    m & MSTATUS_MIE != 0
}

/// Calls made with interrupts off and so deferred (`ecall4`), for the radio status line.
pub static DEFERRED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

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

/// Held while a thread prints a whole line (the heartbeat and the radio both print; a line must not interleave).
static PRINTING: AtomicBool = AtomicBool::new(false);

/// Print `bytes` on the UART as one piece. A thread that finds another printing sleeps 1 ms and tries again (the
/// tick keeps running: a line at 115200 takes ~17 ms, rev-735-r2 L1); before the threads start, at once.
pub fn print(bytes: &[u8]) {
    use boot_core::console::Console;
    let threaded = started() && !in_isr();
    while threaded && PRINTING.swap(true, core::sync::atomic::Ordering::Acquire) {
        sleep_ms(1);
    }
    let mut con = hw::Uart;
    for &c in bytes {
        con.put(c);
    }
    if threaded {
        PRINTING.store(false, core::sync::atomic::Ordering::Release);
    }
}
