//! The second HP core (#612 checkpoint 3): its start, the two mailbox queues, and the loop core 1 runs.
//!
//! Core 1 runs the same trap vector as core 0 with per-hart state (a check build: boot_check_esp32p4.S indexes k_ctx
//! and the fault stack by mhartid, `_start1` gives it its own stacks, mtrap keeps one State per hart; prod: both harts
//! on task_trap_entry). Its tick is its own
//! CLINT compare and CLIC line 7, both programmed through core 1's own view of those blocks.
//!
//! Console rule: the console ring is a single-context `Global` that only core 0 uses. Core 1 always writes straight
//! to the UART (platform `raw`), so its banner before UP and its failure paths at any time never touch the ring
//! (review M5). After UP core 1 only answers messages, and core 0 prints the results. `exit` on hart 1 posts its
//! code (`post_exit`) and parks; core 0's next mailbox wait sees it and ends the run with END fatal.
//!
//! The message set is the bench's, plus one request the other way (#619): OP_SYS, a syscall a U process on core 1
//! made, forwarded by core 1's kernel (`forward`). Core 0 answers it from inside `Link::call` (`services`), so a stage
//! that core 0 waits on can use core 0's services; the reply goes back on TO_C1, where core 1's trap path (not its
//! mailbox loop) takes it. `Link::call` matches its own replies by sequence number, dropping stale ones after a
//! timeout (review L1); core 1's loop drops any reply it finds (an answer to a call whose stage already ended).
//!
//! The doorbell (#659 phase 2e, review-659 M2): whoever pushes a message for the other hart rings that hart's doorbell
//! (`ring`) after the push, so a hart asleep in `wfi` wakes at once instead of at its next 1 ms tick. Each hart probes
//! its own doorbell at boot (`probe_doorbell`) and uses it only if the probe held; without it the tick still wakes it,
//! so a doorbell that fails costs latency, never a hang. Core 0 (prod) keeps its line enabled for good (it never sets
//! MIE, so the line only ends a `wfi`) and clears it in `Link::try_recv` when its queue is empty; core 1 enables its line
//! only around the `wfi` of `sched::wait_ready` (MIE is clear there; its U processes must never take it as an
//! interrupt) and clears it after each wake there (`idle_woke`). Both clear before they read their queues
//! (`lichen_kcore::ipi::take`).
//!
//! For #619 (review L6): the PMA is programmed on core 0 only (bringup_pmp). Core 1 still runs on the ROM PMA, which
//! is enough for L2MEM, and forwarding keeps core 1 there (the bounce buffers are kernel bss); before core 1 touches
//! flash or PSRAM, or runs U code that does, it must program its own PMA (the PMA CSRs are per hart, like the PMP).
use crate::kprintln;
#[cfg(feature = "check")]
use crate::mtrap;
use crate::platform::{self, hw};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use lichen_kcore::ipi::{self, Board, IdleStats, Probe, Taken, Wakes};
use lichen_kcore::mailbox::{Consumer, Producer, Spsc};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Msg {
    pub op: u32,
    pub seq: u32,
    pub a: [u32; 6],
}

/// Core 1 -> core 0, once: a = [mhartid, mtvec, pmpcfg0, pmpcfg1, pmpcfg2, pmpcfg3].
pub const OP_UP: u32 = 1;
/// Echo: the reply carries `!a[i]`, so it proves core 1 read the request.
#[cfg(feature = "check")]
pub const OP_PING: u32 = 2;
/// Store a[0] to `COHERE_WORD` through the cached alias, then reply.
#[cfg(feature = "check")]
pub const OP_COHERE: u32 = 3;
/// Run a[1] ticks of a[0] us on core 1's own timer. Reply a = [count, gap_min, gap_max, lat_max, missed, stray].
#[cfg(feature = "check")]
pub const OP_TICK: u32 = 4;
/// Spin a[0] iterations in U under core 1's PMP with a 100 us tick, then the illegal word.
/// Reply a = [preempts, fault code (0xFFF none), fault epc, ticks, exit a0 or 0, 1 if it exited].
#[cfg(feature = "check")]
pub const OP_USPIN: u32 = 5;
/// Reply, then park in wfi for good.
#[cfg(feature = "check")]
pub const OP_PARK: u32 = 6;
/// Run the U stub at a[0] (it must lie on the U stub page) with a0 = a[1] on core 1 under its U view, run limit a[2]
/// ms (0: run_u's own), a[3] = 1 for the #622 APM probe view (probe-622 only, else refused), a1 = a[4]. Reply a = [fault code (0xFFF none), mtval, epc, exit a0, 1 if it exited, bit 0 timed out |
/// mintstatus.mil after the run << 8]; all u32::MAX for a bad entry.
#[cfg(feature = "check")]
pub const OP_URUN: u32 = 7;
/// Core 1's U-visible boot state. Reply a = [HWLP state 0x7f1, PIE state 0x7f2, mcounteren, mstatus, 0, 0].
#[cfg(feature = "check")]
pub const OP_BOOT: u32 = 8;
/// Run the processes core 0 prepared in core 1's table. A check build runs one stage (#617, `procs::stage`): a[0]
/// deadline ms, a[1] idle ticks to wait for (0: the defaults), reply: see `procs::stage`. Prod runs them for good
/// (`prod::core1_run`) and never replies.
pub const OP_PROCS: u32 = 9;
/// Core 1 -> core 0 (#619): process a[0] on core 1 made syscall a[1]; for WRITE a[2] is the length of the bytes in
/// that process's bounce buffer (`forward`). Reply (on TO_C1) a = [process, result as isize, 0, 0, 0, 0].
pub const OP_SYS: u32 = 10;
/// Core 1 -> core 0 (#659, review H1): a process on core 1 ended; a = `lichen_kcore::sched::end_encode`. Core 0
/// prints it, hands it to the reaper and sends no reply. Prod and the check-b lifecycle stage (`bringup_life`).
pub const OP_END: u32 = 11;
/// The control requests (#659 W2 A), on their own queues (`Link::ctl_send`, `sched::control`), so they never mix with
/// the forwarded calls: core 0 -> core 1, taken in core 1's trap path while its processes run. Reply on the control
/// queue back, a[1] = `lichen_kcore::life::CTL_*`.
/// Install the process core 0 placed for slot a[0] (`loader::post`), args a[1..5].
pub const OP_START: u32 = 12;
/// End process a[0] (`End::Killed`); its end comes as OP_END like any other.
pub const OP_KILL: u32 = 13;
/// Process a[0] as core 1 sees it: reply a = `lichen_kcore::life::Snap::encode`.
pub const OP_SNAP: u32 = 14;
/// check-b (`bringup_life`): run the lifecycle stage on core 1 until OP_STOP and no process alive, or a[0] ms.
#[cfg(all(feature = "check", not(feature = "check-a")))]
pub const OP_LIFE: u32 = 15;
/// check-b: end the lifecycle stage once no process is alive.
#[cfg(feature = "check")]
pub const OP_STOP: u32 = 16;
/// check: core 1 reads its PMA back. Reply a = [`C1_PMA` status, mask of `core1_entries` that read back, entries with
/// the L bit, the alias rule (#662) holds on the table it read, `pma::core1_seen` of the table before programming
/// (review-662a L2), 0].
#[cfg(feature = "check")]
pub const OP_PMA: u32 = 17;
/// check (#793): core 1 writes PMA entry `KCOLD_INDEX` and `fence.i`s, then calls a function in KCOLD.
/// a = [cfg, addr word, function (0: none), argument, 0, 0]; reply a = [entry read back, result, 0, 0, 0, 0].
#[cfg(feature = "check")]
pub const OP_KCOLD: u32 = 21;
/// check (#976): core 1 copies words at odd addresses. a = [source, destination, words, halves, 0, 0]; reply a = [1, 0, 0, 0, 0, 0].
#[cfg(feature = "check")]
pub const OP_WORDS: u32 = 23;
/// Lock KCOLD R+X in core 1's own PMA (#793, slot-boot images with the `kcold` feature): a = [cfg, addr], reply [read back ok].
#[cfg(feature = "kcold")]
pub const OP_KLOCK: u32 = 22;
/// gfx-bench (#701 A): core 1 hammers a PSRAM block until core 0's stop, before the apps (`prod::gfxhammer`).
/// a = [cached address, bytes, mtime bound lo, hi, 0, 0]; reply a = [rounds, wrong words, first wrong address, want,
/// got, 0].
#[cfg(all(feature = "gfx-bench", not(feature = "check")))]
pub const OP_HAMMER: u32 = 18;
/// Core 1 -> core 0 (#625): an IPC notice, no reply. a = [1 cancel: place, call tag, why | 2 endpoint closed: id |
/// 3 disconnect: id | 4 a place's process ended: place, ...] (`ipc::serve::notice`).
pub const OP_IPCN: u32 = 19;
/// Core 0 -> core 1 (#625, decision 9): a service signals connection a[1] of place a[0]; no reply.
pub const OP_SIGNAL: u32 = 20;
/// Set on every reply.
pub const REPLY: u32 = 0x8000_0000;

/// 32 (#659 W2 A): up to MAX_PROCS forwarded calls and MAX_PROCS end reports can be on their way at once.
const QLEN: usize = 64;
/// What `C1Ends::notice_room` keeps free in TO_C0: one forwarded call and one OP_END per place.
const NOTICE_RESERVE: usize = 2 * crate::sched::MAX_PROCS;
const _: () = assert!(QLEN > NOTICE_RESERVE, "IPC notices need room above the calls and end reports");
/// Core 0 produces, core 1 consumes.
static TO_C1: Spsc<Msg, QLEN> = Spsc::new();
/// Core 1 produces, core 0 consumes.
static TO_C0: Spsc<Msg, QLEN> = Spsc::new();
/// The control queues (#659 W2 A): core 0 sends one request at a time and waits for its reply, so a few suffice.
const CTL_QLEN: usize = 4;
static CTL_C1: Spsc<Msg, CTL_QLEN> = Spsc::new();
static CTL_C0: Spsc<Msg, CTL_QLEN> = Spsc::new();

/// The #623 hostile rows' targets, addresses only: a word inside the storage of TO_C0, CTL_C1, TO_C1 and CTL_C0, in
/// that order. The middle word lies in the slot array, which is all but the two indices.
#[cfg(all(feature = "check", not(feature = "check-a")))]
pub fn queue_words() -> [usize; 4] {
    let mid = |base: usize, len: usize| (base + len / 2) & !3;
    [
        mid(&TO_C0 as *const _ as usize, core::mem::size_of_val(&TO_C0)),
        mid(&CTL_C1 as *const _ as usize, core::mem::size_of_val(&CTL_C1)),
        mid(&TO_C1 as *const _ as usize, core::mem::size_of_val(&TO_C1)),
        mid(&CTL_C0 as *const _ as usize, core::mem::size_of_val(&CTL_C0)),
    ]
}

/// Core 1's PMA (#659 W2 A, review-662a): what `kmain1` found and did, before UP. Core 1 runs app code and reads app
/// memory in PSRAM, so it programs the kernel's table over the ROM's itself (the PMA CSRs are per hart).
pub const PMA_UNSET: u32 = 0;
/// `core1_entries` written and every one read back (kcore `pma::Core1Pma`, host-tested there).
pub const PMA_OK: u32 = lichen_kcore::pma::Core1Pma::Ok as u32;
static C1_PMA: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(PMA_UNSET);
/// `pma::core1_seen` of the table core 1 read before it programmed (review-662a L2), for the `core1.pma` row.
#[cfg(feature = "check")]
static C1_PMA_SEEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Core 1's PMA status, from core 0 after UP (`kmain1` stores it before its UP push).
pub fn core1_pma() -> u32 {
    C1_PMA.load(core::sync::atomic::Ordering::Acquire)
}

/// Program this hart's PMA with `core1_entries` over the ROM table and read it back (core 1, before UP).
fn program_pma() -> u32 {
    use lichen_kcore::pma as ka;
    let before = pma_table();
    #[cfg(feature = "check")]
    C1_PMA_SEEN.store(ka::core1_seen(&before), core::sync::atomic::Ordering::Relaxed);
    if let Some(refused) = ka::core1_plan(&before) {
        return refused as u32;
    }
    for (i, e) in ka::core1_entries() {
        hw::pma::write(i, e.cfg, e.addr);
    }
    hw::pma::fence();
    ka::core1_outcome(&pma_table()) as u32
}

/// This hart's PMA table as it reads back.
fn pma_table() -> [lichen_kcore::pma::Entry; lichen_kcore::pma::ENTRIES] {
    core::array::from_fn(|i| {
        let (cfg, addr) = hw::pma::read(i);
        lichen_kcore::pma::Entry { cfg, addr }
    })
}
/// The word OP_COHERE stores to (bench evidence for the shared L1 DCache).
#[cfg(feature = "check")]
pub static COHERE_WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

unsafe extern "C" {
    fn _start1();
}
#[cfg(feature = "check")]
unsafe extern "C" {
    fn u_spin_illegal();
    static _utext: u8;
}

#[cfg(feature = "check")]
const UPAGE: usize = 4096;
/// How long core 0 waits for room in TO_C1 to answer a core 1 request: core 1 drains it at every trap.
const ANSWER_US: u64 = 10_000;
#[cfg(feature = "check")]
const U_TICK_US: u64 = 100;

pub fn hartid() -> usize {
    let v: usize;
    // SAFETY: mhartid is a read-only CSR with no side effects.
    unsafe { core::arch::asm!("csrr {0}, mhartid", out(reg) v, options(nomem, nostack)) };
    v
}

/// mcycle, low word (wraps every ~10 s at 400 MHz; callers time far shorter spans with wrapping_sub). Not `nomem`:
/// a timing read must stay where it is relative to the mailbox accesses it brackets.
#[cfg(feature = "check")]
pub fn cycles() -> u32 {
    let v: u32;
    // SAFETY: reading mcycle has no side effects.
    unsafe { core::arch::asm!("csrr {0}, mcycle", out(reg) v, options(nostack)) };
    v
}

/// mcountinhibit (CSR 0x320); bit 0 set means mcycle is stopped.
#[cfg(feature = "check")]
pub fn mcountinhibit() -> u32 {
    let v: u32;
    // SAFETY: reading mcountinhibit has no side effects.
    unsafe { core::arch::asm!("csrr {0}, 0x320", out(reg) v, options(nomem, nostack)) };
    v
}

/// Let mcycle count on this hart.
pub fn uninhibit_mcycle() {
    // SAFETY: clearing mcountinhibit.CY only starts this hart's cycle counter.
    unsafe { core::arch::asm!("csrci 0x320, 1", options(nomem, nostack)) };
}

/// Set by `post_exit` (hart 1's `exit`): the exit code + 1, 0 while core 1 runs.
static C1_EXIT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Core 1's ends of the two queues: written once by `kmain1`, then used by its mailbox loop and, while a process
/// stage runs (the loop waits inside `procs::stage` then), by its trap path (`forward`). Core 1 only.
pub struct C1Ends {
    pub rx: Consumer<'static, Msg, QLEN>,
    /// Private: every push for core 0 goes through `send` or `ctl_reply`, which ring its doorbell.
    tx: Producer<'static, Msg, QLEN>,
    pub ctl_rx: Consumer<'static, Msg, CTL_QLEN>,
    ctl_tx: Producer<'static, Msg, CTL_QLEN>,
}
impl C1Ends {
    /// Push a message for core 0 (forwarded calls, end reports, mailbox replies) and ring its doorbell.
    #[optimize(speed)]
    pub fn send(&mut self, m: Msg) -> Result<(), Msg> {
        self.tx.push(m)?;
        ring(0);
        Ok(())
    }
    /// Room in the queue to core 0 for IPC notices (#625): what is left above `NOTICE_RESERVE`, which keeps a forwarded
    /// call and an end report of every place able to go, so a notice never makes a call fail with EAGAIN.
    pub fn notice_room(&self) -> usize {
        self.tx.free().saturating_sub(NOTICE_RESERVE)
    }
    /// Push a control reply for core 0 and ring its doorbell.
    pub fn ctl_reply(&mut self, m: Msg) -> Result<(), Msg> {
        self.ctl_tx.push(m)?;
        ring(0);
        Ok(())
    }
}
static C1: crate::global::Global<core::mem::MaybeUninit<C1Ends>> =
    crate::global::Global::new(core::mem::MaybeUninit::uninit());

/// Core 1's queue ends.
///
/// # Safety
/// Core 1 only, after `kmain1` wrote them; no other reference from `c1` is live (the mailbox loop takes its borrow per
/// message and holds none across `procs::stage`, whose traps take their own).
pub unsafe fn c1() -> &'static mut C1Ends {
    unsafe { C1.get().assume_init_mut() }
}

/// Hart 1 is done for good with `code`; core 0 ends the run (see the console rule).
pub fn post_exit(code: u32) {
    C1_EXIT.store(code.saturating_add(1), core::sync::atomic::Ordering::Release);
    // Like a push: core 0's serve wakes now, not at its next tick (`ring` orders the store before the ring).
    ring(0);
}

/// Set by core 0's `exit` in prod: core 1 stops its processes too (`prod::ProdSup::poll`), so nothing keeps running
/// against a console nobody serves.
#[cfg(not(feature = "check"))]
static C0_STOPPED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(not(feature = "check"))]
pub fn post_stop() {
    C0_STOPPED.store(true, core::sync::atomic::Ordering::Release);
}

#[cfg(not(feature = "check"))]
pub fn core0_stopped() -> bool {
    C0_STOPPED.load(core::sync::atomic::Ordering::Acquire)
}

/// Core 0's ends of the two queues.
pub struct Link {
    tx: Producer<'static, Msg, QLEN>,
    rx: Consumer<'static, Msg, QLEN>,
    ctl_tx: Producer<'static, Msg, CTL_QLEN>,
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    ctl_rx: Consumer<'static, Msg, CTL_QLEN>,
    seq: u32,
    stale: u32,
    /// Core 0 sleeps on its doorbell (prod; a check row for its span): `try_recv` clears it when the queue is empty.
    bell: bool,
    /// Core 0's doorbell wakes as `try_recv` saw them.
    wakes: Wakes,
    /// Core 0's time in `serve`'s `wfi` (#703).
    #[cfg_attr(feature = "check", allow(dead_code))]
    idle: ipi::IdleMeter,
}

/// What core 0 found of core 1 at its first instruction (#692), before `reclaim_core1` reset it: written once by
/// core 0 in `kmain`, read by core 0 for the boot log.
static C1_FOUND: crate::global::Global<Option<hw::core1::Found>> = crate::global::Global::new(None);

/// Core 0's first act (#692): put core 1 back to its power-on state, whatever the reset before this boot left (a
/// software system reset keeps the ROM's boot word, so a core 1 out of reset would run the previous boot's code).
///
/// # Safety
/// Core 0, at the top of `kmain`, once: no reference to C1_FOUND may be live (review-692 L4).
pub unsafe fn reclaim_core1() {
    debug_assert!(hartid() == 0, "reclaim_core1 runs on core 0");
    if core1_started() {
        return;
    }
    // SAFETY: the caller's contract, and core 1 not started in this boot (checked above).
    unsafe {
        let found = hw::core1::reclaim();
        *C1_FOUND.get() = Some(found);
    }
}

/// Core 1's start registers and the ROM boot word as they are now, for the `no UP` failure line (#692).
pub struct NowLine;
impl core::fmt::Display for NowLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let r = hw::core1::regs();
        write!(
            f,
            "clk_ctrl0={:#010x} rst_en0={:#010x} pmu_sw_stall={:#010x} corestalled_st={:#010x} boot_addr={:#010x}",
            r.clk_ctrl0,
            r.rst_en0,
            r.pmu_sw_stall,
            r.corestalled_st,
            hw::core1::boot_addr()
        )
    }
}

/// The boot-log line for what `reclaim_core1` found.
pub struct FoundLine;
impl core::fmt::Display for FoundLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // SAFETY: read on core 0 after kmain's single write; no &mut is live.
        let Some(c) = (unsafe { *C1_FOUND.as_ptr() }) else { return write!(f, "not recorded") };
        let r = c.regs;
        write!(
            f,
            "clk_ctrl0={:#010x} rst_en0={:#010x} pmu_sw_stall={:#010x} corestalled_st={:#010x} boot_addr={:#010x} \
             reset_cause={:#010x} (core 1 {:#x}): {}; clock src {:#x} (0 XTAL, 1 CPLL) root0={:#010x} \
             root1={:#010x} root2={:#010x}",
            r.clk_ctrl0,
            r.rst_en0,
            r.pmu_sw_stall,
            r.corestalled_st,
            c.boot_addr,
            c.reset_cause,
            (c.reset_cause >> 14) & 0x3F,
            if c.reset { "out of reset, reset and held" } else { "held in reset (power-on state)" },
            c.clock[0] & 3,
            c.clock[1],
            c.clock[2],
            c.clock[3]
        )
    }
}

/// Set once `start` released core 1 (#655: a clock switch must come before, it cannot re-arm core 1's timer).
static C1_STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn core1_started() -> bool {
    C1_STARTED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Start core 1 at `_start1`. Core 0 must print nothing until `Link::recv` returns UP (see the console rule).
/// Returns the link and what the start saw (#692: a stall bit still set is reported, never fatal).
pub fn start() -> (Link, hw::core1::Started) {
    // Before core 1 runs: its UP rings this doorbell, which the probe would take for a line something else drives.
    probe_doorbell(0);
    C1_STARTED.store(true, core::sync::atomic::Ordering::Relaxed);
    // Everything core 0 wrote so far (bss, the console ring) is ordered before core 1 can run.
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    // SAFETY: _start1 sets up its own stacks and mtvec (boot_esp32p4.S); this is the only call (bringup runs once).
    let started = unsafe { hw::core1::start(_start1 as *const () as usize, hw::core1::UNSTALL_POLLS) };
    // SAFETY: core 0 is the only producer of TO_C1 and the only consumer of TO_C0; Link is created once.
    // SAFETY: as above, for the control queues.
    let (ctl_tx, ctl_rx) = unsafe { (CTL_C1.producer(), CTL_C0.consumer()) };
    #[cfg_attr(feature = "check", allow(unused_mut))]
    let mut l = Link {
        tx: unsafe { TO_C1.producer() },
        rx: unsafe { TO_C0.consumer() },
        ctl_tx,
        ctl_rx,
        seq: 0,
        stale: 0,
        bell: false,
        wakes: Wakes::new(),
        idle: ipi::IdleMeter::new(),
    };
    // prod: core 0 never sets MIE, so its doorbell only ends the `wfi` of `serve`. A check build takes interrupts on
    // core 0 (mtrap's wait windows), where the line would be a stray: there only `bringup_ipi` turns it on, for its span.
    #[cfg(not(feature = "check"))]
    l.sleep_on_bell(true);
    (l, started)
}

/// The boot-log line for what `start` did and saw (#692).
pub struct StartedLine(pub hw::core1::Started);
impl core::fmt::Display for StartedLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = self.0;
        write!(
            f,
            "stall code found {:#04x}, unstall {} clock_on {} release {}, {} stall-bit polls, still stalled {:#010x}",
            (s.stall_found >> 16) & 0xFF,
            s.plan.unstall,
            s.plan.clock_on,
            s.plan.release,
            s.polls,
            s.still_stalled
        )
    }
}

impl Link {
    /// Core 0, `serve`, after its `wfi` that ran from cycle count `before` to `after` (`csr::mcycle`, low word): count the
    /// idle time and, if `tick` (its tick was pending), the tick wake, and publish both. The doorbell wakes are
    /// counted in `try_recv` as before; this adds nothing to the wake path.
    #[cfg(not(feature = "check"))]
    pub fn idle_wake(&mut self, before: u32, after: u32, tick: bool) {
        self.idle.add_span(before, after);
        if tick {
            self.wakes.tick_wake();
        }
        IDLE[0].publish_idle(self.idle.kcycles(), self.wakes.tick);
    }
    /// Queue a request; waits (bounded by `deadline`, an mtime value) while the queue is full.
    #[optimize(speed)]
    pub fn send(&mut self, m: Msg, deadline: u64) -> bool {
        let mut m = m;
        loop {
            match self.tx.push(m) {
                Ok(()) => {
                    ring(1);
                    return true;
                }
                Err(back) if hw::clint::mtime() < deadline => m = back,
                Err(_) => return false,
            }
        }
    }
    /// Queue a control request (OP_START, OP_KILL, OP_SNAP; core 1 takes it at its next trap), bounded like `send`.
    pub fn ctl_send(&mut self, m: Msg, deadline: u64) -> bool {
        let mut m = m;
        loop {
            match self.ctl_tx.push(m) {
                Ok(()) => {
                    ring(1);
                    return true;
                }
                Err(back) if hw::clint::mtime() < deadline => m = back,
                Err(_) => return false,
            }
        }
    }
    /// A control reply from core 1, non-blocking.
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub fn ctl_recv(&mut self) -> Option<Msg> {
        self.ctl_rx.pop()
    }
    /// The next message from core 1, or None at `deadline`. Ends the run if core 1 has exited.
    pub fn recv(&mut self, deadline: u64) -> Option<Msg> {
        loop {
            if let Some(m) = self.try_recv() {
                return Some(m);
            }
            if hw::clint::mtime() >= deadline {
                return None;
            }
        }
    }
    /// Non-blocking. Ends the run if core 1 has exited, but only once its queue is empty: the exit flag is read
    /// before the pop, and core 1 posts it after its last push, so whatever it sent before it stopped (prod's end
    /// reports) is taken first (review-659 H1).
    ///
    /// With core 0 sleeping on its doorbell, an empty queue clears the doorbell and looks again (`ipi::recv`), so the
    /// `wfi` that follows wakes for any message pushed after that look.
    #[optimize(speed)]
    pub fn try_recv(&mut self) -> Option<Msg> {
        // The order (flag, pop, clear, pop, flag again, pop) is `lichen_kcore::ipi::recv`, host-tested there.
        let (m, ended) = ipi::recv(self);
        if ended {
            self.check_alive();
        }
        m
    }
    /// Core 0 sleeps on its doorbell, or stops (its line masked). Only with a probe that held.
    pub fn sleep_on_bell(&mut self, on: bool) {
        self.bell = on && doorbell(0) == Probe::Ok;
        hw::core1::doorbell_enable(self.bell);
    }
    /// A fresh sequence number, never reused within a run.
    pub fn next_seq(&mut self) -> u32 {
        self.reserve(1)
    }
    /// `n` consecutive fresh sequence numbers; returns the first.
    pub fn reserve(&mut self, n: u32) -> u32 {
        let first = self.seq.wrapping_add(1);
        self.seq = self.seq.wrapping_add(n);
        first
    }
    /// Count a reply that answered nobody (see `call`).
    pub fn drop_stale(&mut self) {
        self.stale += 1;
    }
    /// Replies dropped because their seq did not match the call waiting (late answers to timed-out calls).
    #[cfg(feature = "check")]
    pub fn stale(&self) -> u32 {
        self.stale
    }
    /// Send `op` and wait up to `ms` for its own reply: a reply to an earlier, timed-out call is dropped and counted,
    /// so one timeout does not shift every later answer by one (review L1). Requests from core 1 (OP_SYS, #619) that
    /// arrive meanwhile are served (`services`), and whatever the services still hold is settled before it returns.
    #[cfg(feature = "check")]
    pub fn call(&mut self, op: u32, a: [u32; 6], ms: u64) -> Option<Msg> {
        let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000);
        let seq = self.next_seq();
        if !self.send(Msg { op, seq, a }, deadline) {
            return None;
        }
        let r = loop {
            if let Some(r) = self.try_recv() {
                if r.op & REPLY == 0 {
                    crate::services::request(self, r);
                } else if r.op == op | REPLY && r.seq == seq {
                    break Some(r);
                } else {
                    self.stale += 1;
                }
                continue;
            }
            crate::services::poll(self);
            if hw::clint::mtime() >= deadline {
                break None;
            }
        };
        crate::services::settle(self);
        r
    }
    /// `call` for the boot, before any app runs (so core 1 has no requests to serve): send `op`, wait up to `ms` for its own
    /// reply, and drop any other message (a stale reply of an earlier timed-out call) rather than take it for the answer.
    #[cfg(feature = "kcold")]
    pub fn call_boot(&mut self, op: u32, a: [u32; 6], ms: u64) -> Option<Msg> {
        let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000);
        let seq = self.next_seq();
        if !self.send(Msg { op, seq, a }, deadline) {
            return None;
        }
        loop {
            match self.try_recv() {
                Some(r) if r.op == op | REPLY && r.seq == seq => return Some(r),
                Some(_) => {}
                None if hw::clint::mtime() >= deadline => return None,
                None => {}
            }
        }
    }
    /// A reply to a core 1 request (`services`), bounded like `send`. False if core 1 never made room in ANSWER_US.
    ///
    /// Lost reply (review L4): TO_C1 holds QLEN messages and core 1 has at most MAX_PROCS calls in flight, draining
    /// TO_C1 at every trap, so a full queue means core 1 has stopped taking traps (hung or parked). The reply is then
    /// dropped and counted (`services` Stats::refused); the caller stays Blocked and its slot busy until the stage
    /// ends (deadline or `procs::poll`), and the next stage starts with fresh slots (`Calls::carry`).
    pub fn answer(&mut self, m: Msg) -> bool {
        let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(ANSWER_US);
        self.send(m, deadline)
    }
    /// Core 1 posted an exit: report it and end the run here, so END is the last line.
    ///
    /// Limits (review L-g): core 0 notices only inside a mailbox wait (`recv`, `try_recv`), so core 1's exit while
    /// core 0 runs other rows shows up at core 0's next wait, or not at all after `core1.park` (core 1 is parked
    /// then and posts nothing). And a fatal path on either hart (`enter_fatal`) switches the whole console to raw
    /// output: bytes still queued in core 0's ring at that moment are not sent, so the lines just before a dump can
    /// be missing. Both are bench-only limits; #619 gets a doorbell and a per-hart fatal state.
    fn check_alive(&self) {
        let c = C1_EXIT.load(core::sync::atomic::Ordering::Acquire);
        if c != 0 {
            #[cfg(feature = "check")]
            crate::kcheck!(
                "core1.alive",
                lichen_kcore::check::Verdict::Fail,
                "core 1 exited with code {} (its dump is above)",
                c - 1
            );
            // A check run ends fatal whatever core 1's code was (END has no code); prod stops with core 1's own code
            // (review-659 L1: it printed c - 1, then stopped with c).
            #[cfg(feature = "check")]
            platform::exit(c);
            #[cfg(not(feature = "check"))]
            {
                kprintln!("kernel: core 1 stopped with code {}", c - 1);
                platform::exit(c - 1);
            }
        }
    }
}

/// Core 0's receive side for `ipi::recv`: TO_C0, core 1's exit flag, and core 0's doorbell while it sleeps on it.
impl ipi::Inbox for Link {
    type Msg = Msg;
    type Door = HwBell;
    fn exited(&self) -> bool {
        C1_EXIT.load(Ordering::Acquire) != 0
    }
    fn pop(&mut self) -> Option<Msg> {
        self.rx.pop()
    }
    fn door(&mut self) -> Option<HwBell> {
        self.bell.then_some(HwBell(0))
    }
    /// A doorbell still up after its clear with nothing queued counts toward the stuck run, which masks it (fail
    /// closed: the tick of `serve` still wakes core 0).
    fn rung(&mut self, t: Taken, empty: bool) {
        if self.wakes.note(false, Taken { bell: true, held: t.held && empty }) {
            self.sleep_on_bell(false);
            kprintln!("kernel: core 0's doorbell stays up after its clear: masked, core 0 polls on its tick");
        }
        // Core 0 meters no idle time and counts no ticks here (`serve` owns its wfi, `idle_wake`): only the wakes, and
        // of those only the words that changed (`Board::publish_wakes`; this runs between the wake and the reply's pop).
        IDLE[0].publish_wakes(&self.wakes);
    }
}

/// Every earlier access, memory and device, is performed before any later one. The doorbell needs both directions:
/// a push (memory) before the ring (device store), and a clear (device store) before the queue reads (memory). A
/// `fence rw, rw` (what `atomic::fence` emits) does not order device accesses on RISC-V. Not `nomem`: it is also a
/// compiler barrier for the accesses around it.
fn fence_io() {
    // SAFETY: a fence only orders this hart's accesses.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

/// Ring hart `hart`'s doorbell for a message just pushed for it. The fence orders the push before the ring, so the
/// woken hart's look at its queue after its clear finds the message (`lichen_kcore::ipi::take`). Harmless while that
/// hart does not sleep on it (the line stays up until its next clear).
pub fn ring(hart: usize) {
    fence_io();
    hw::core1::doorbell_ring(hart);
}

/// This hart's doorbell as `lichen_kcore::ipi` drives it; `clear` reads back and fences, so the queue reads that
/// follow come after the clear.
// `pub`, not `pub(crate)` (review-659-2e L11): it is the associated `Door` of `Link`'s impl of the public kcore trait
// `ipi::Inbox`, and rustc refuses a crate-private type there (E0446). Its field stays private: only this file builds one.
pub struct HwBell(usize);
impl ipi::Bell for HwBell {
    fn pending(&self) -> bool {
        hw::core1::doorbell_pending()
    }
    fn clear(&mut self) {
        hw::core1::doorbell_clear(self.0);
        fence_io();
    }
}

/// Each hart's probe result (`Probe` as u32), written by that hart before core 1's UP (which publishes core 1's).
static DOORBELL: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// Hart `hart`'s doorbell probe result.
pub fn doorbell(hart: usize) -> Probe {
    DOORBELL.get(hart).map_or(Probe::Unset, |d| Probe::from_u32(d.load(Ordering::Acquire)))
}

/// Probe this hart's doorbell (`hart` = its hartid), its line masked and MIE clear: route it, then the line must be
/// low, rise on a ring of its own and drop on the clear, each within the settle reads (`Probe`).
fn probe_doorbell(hart: usize) {
    hw::core1::doorbell_enable(false);
    let routed = hw::core1::doorbell_route(hart);
    hw::core1::doorbell_clear(hart);
    let settle = |up: bool| (0..ipi::SETTLE_READS).any(|_| hw::core1::doorbell_pending() == up);
    let before = !settle(false);
    hw::core1::doorbell_ring(hart);
    let rose = settle(true);
    hw::core1::doorbell_clear(hart);
    let dropped = settle(false);
    DOORBELL[hart].store(Probe::judge(routed, before, rose, dropped) as u32, Ordering::Release);
}

/// Core 1 sleeps on its doorbell in `sched::wait_ready` (its probe held, and it was not masked as stuck since).
static C1_BELL: AtomicBool = AtomicBool::new(false);

/// Each hart's idle counters (#659 review L3/L6), the read-out API for any hart: `smp::IDLE[hart].read()`. Core 1
/// publishes after every idle wake in `sched::wait_ready` (`idle_woke`): idle cycles, wakes by cause, idle ticks.
/// Core 0 publishes its doorbell wakes from `Link::try_recv`, and its idle time and tick wakes after the `wfi` of
/// `serve` (`Link::idle_wake`, #703).
pub static IDLE: [Board; 2] = [Board::new(), Board::new()];

/// Core 1, `sched::wait_ready`: the `wfi`, with its doorbell able to end it. Core 1's doorbell only (review-659-2e
/// L4): on another hart (a phase 2 process on core 0, `ProdSup::forwards`) it is a plain `wfi` on the tick, since
/// core 0's doorbell belongs to its `Link`.
pub fn idle_wfi() {
    let bell = hartid() == 1 && C1_BELL.load(Ordering::Relaxed);
    if bell {
        hw::core1::doorbell_enable(true);
    }
    hw::trap::wfi();
    if bell {
        hw::core1::doorbell_enable(false);
    }
}

/// Core 1, `sched::wait_ready`, after a wake and before the supervisor reads the queues: clear the doorbell
/// (`ipi::take`), count the wake (`tick`: the tick was pending), mask a stuck doorbell, publish the counters.
/// Core 1 only, like `idle_wfi`: another hart neither clears core 1's doorbell nor publishes as core 1.
pub fn idle_woke(k: &mut crate::sched::Kernel, tick: bool) {
    if hartid() != 1 {
        return;
    }
    let t = if C1_BELL.load(Ordering::Relaxed) { ipi::take(&mut HwBell(1)) } else { Taken::default() };
    if k.wakes.note(tick, t) {
        // Fail closed: from here core 1 waits for its tick only (its line is already masked outside `idle_wfi`).
        C1_BELL.store(false, Ordering::Relaxed);
    }
    let s = IdleStats { idle_kcycles: (k.idle_time.cycles() >> 10) as u32, wakes: k.wakes, ticks: k.ticks as u32 };
    IDLE[1].publish(&s);
}

/// Hart 1's Rust entry, from `_start1` (own stack; a check build: mtvec = trap_entry, mscratch = its trap stack top;
/// prod: mtvec = task_trap_entry, mscratch = 0).
#[unsafe(no_mangle)]
extern "C" fn kmain1() -> ! {
    let mtvec = hw::trap::mtvec();
    kprintln!("core1: up, mhartid={} mtvec={mtvec:#010x}; its own PMA and PMP follow", hartid());
    // Before anything on core 1 touches flash or PSRAM (#619 L6): the UP push below publishes it (release).
    C1_PMA.store(program_pma(), core::sync::atomic::Ordering::Relaxed);
    // Core 0 rings this doorbell only after UP, so nothing else drives it during the probe; the UP push publishes it.
    probe_doorbell(1);
    C1_BELL.store(doorbell(1) == Probe::Ok, Ordering::Relaxed);
    crate::pmp::report();
    let cfg = core::array::from_fn::<u32, 4, _>(|w| {
        (0..4).fold(0u32, |acc, b| acc | (crate::pmp::cfg_byte(w * 4 + b) as u32) << (8 * b))
    });
    // SAFETY: hart 1 is the only consumer of TO_C1 and the only producer of TO_C0; kmain1 runs once, before anything
    // on core 1 calls `c1`.
    unsafe { C1.get() }.write(C1Ends {
        rx: unsafe { TO_C1.consumer() },
        tx: unsafe { TO_C0.producer() },
        // SAFETY: as above, for the control queues.
        ctl_rx: unsafe { CTL_C1.consumer() },
        ctl_tx: unsafe { CTL_C0.producer() },
    });
    let up = Msg { op: OP_UP, seq: 0, a: [hartid() as u32, mtvec, cfg[0], cfg[1], cfg[2], cfg[3]] };
    reply(up);
    loop {
        // SAFETY: core 1, after the write above; the borrow ends with this statement.
        let Some(m) = (unsafe { c1() }).rx.pop() else {
            core::hint::spin_loop();
            continue;
        };
        if m.op & REPLY != 0 || m.op == OP_SIGNAL {
            // An answer to a forwarded call whose stage already ended (#619), or a service signal for one of its
            // connections (#625): nobody waits for it.
            continue;
        }
        let a = match m.op {
            #[cfg(not(feature = "check"))]
            OP_PROCS => crate::prod::core1_run(),
            #[cfg(all(feature = "gfx-bench", not(feature = "check")))]
            OP_HAMMER => crate::prod::hammer_core1(m.a),
            #[cfg(feature = "check")]
            OP_PING => m.a.map(|x| !x),
            #[cfg(feature = "check")]
            OP_COHERE => {
                COHERE_WORD.store(m.a[0], core::sync::atomic::Ordering::Relaxed);
                m.a
            }
            #[cfg(feature = "check")]
            OP_TICK => tick_run(m.a[0] as u64, m.a[1]),
            #[cfg(feature = "check")]
            OP_USPIN => u_spin(m.a[0] as usize),
            #[cfg(feature = "check")]
            OP_URUN => u_run(m.a[0] as usize, m.a[1] as usize, m.a[2], m.a[3], m.a[4] as usize),
            #[cfg(feature = "check")]
            OP_PROCS => crate::procs::stage(m.a[0], m.a[1]),
            #[cfg(all(feature = "check", not(feature = "check-a")))]
            OP_LIFE => crate::bringup_life::stage(m.a[0]),
            #[cfg(feature = "kcold")]
            OP_KLOCK => crate::kcold::core1_lock(m.a),
            #[cfg(feature = "check")]
            OP_KCOLD => crate::bringup_kcold::core1(m.a),
            #[cfg(feature = "check")]
            OP_WORDS => crate::bringup_words::core1(m.a),
            #[cfg(feature = "check")]
            OP_PMA => {
                use lichen_kcore::pma as ka;
                let t = pma_table();
                let locks = t.iter().filter(|e| e.cfg & ka::LOCK != 0).count() as u32;
                let read_back = ka::readback_mask(&t, &ka::core1_entries());
                let seen = C1_PMA_SEEN.load(core::sync::atomic::Ordering::Relaxed);
                [core1_pma(), read_back, locks, ka::alias_rule_ok(&t) as u32, seen, 0]
            }
            #[cfg(feature = "check")]
            OP_BOOT => {
                [hw::trap::hwlp_state(), hw::trap::pie_state(), hw::trap::mcounteren(), hw::trap::mstatus(), 0, 0]
            }
            #[cfg(feature = "check")]
            OP_PARK => {
                reply(Msg { op: m.op | REPLY, seq: m.seq, a: [0; 6] });
                park()
            }
            _ => [u32::MAX; 6],
        };
        reply(Msg { op: m.op | REPLY, seq: m.seq, a });
    }
}

/// Core 0 never has more requests outstanding than the reply queue holds, so a full queue only means core 0 is
/// slow or gone: retry.
fn reply(m: Msg) {
    // SAFETY: core 1's mailbox loop, outside any stage; the borrow ends in this call.
    let ends = unsafe { c1() };
    while ends.send(m).is_err() {
        core::hint::spin_loop();
    }
}

#[cfg(feature = "check")]
fn park() -> ! {
    loop {
        hw::trap::wfi();
    }
}

#[cfg(feature = "check")]
/// `count` ticks of `period_us` on this hart's CLINT + CLIC, taken in mtrap's wait window as on core 0.
fn tick_run(period_us: u64, count: u32) -> [u32; 6] {
    let period = crate::timebase::us_to_ticks(period_us);
    let stray0 = mtrap::stray_irqs();
    mtrap::tick_start(period, count);
    let deadline = hw::clint::mtime() + period * (count as u64 + 1000);
    while mtrap::tick_count() < count && hw::clint::mtime() < deadline {
        mtrap::wait_irq();
    }
    let Some(t) = mtrap::tick_stop() else { return [0; 6] };
    let s = t.stats;
    let stray = mtrap::stray_irqs() - stray0;
    [s.count, s.gap_min as u32, s.gap_max as u32, s.lat_max as u32, s.missed as u32, stray]
}

#[cfg(feature = "check")]
/// #609 row 3 on core 1: a U spin under core 1's own PMP view is preempted by core 1's tick, and the illegal
/// instruction at its end still arrives.
fn u_spin(spin: usize) -> [u32; 6] {
    let udata = u_view();
    mtrap::tick_start(crate::timebase::us_to_ticks(U_TICK_US), u32::MAX);
    let u = mtrap::run_u(u_spin_illegal as *const () as usize, udata + UPAGE, spin, 0);
    let ticks = mtrap::tick_stop().map_or(0, |k| k.stats.count);
    let (code, epc) = u.fault.map_or((0xFFF, 0), |f| (lichen_kcore::trap::decode(f.cause).code as u32, f.epc));
    [u.preempts, code, epc, ticks, u.exit.unwrap_or(0) as u32, u.exit.is_some() as u32]
}

#[cfg(feature = "check")]
/// Load core 1's U view into its own PMP through the planner and `pmp::load` (so `view_ok` holds): the stub text
/// (R+X), its data page (R+W), and the fixed entries every U view carries, the R-only CPU-subsystem window (entry 14,
/// #646: a PMP-denied U load there hangs the core, an allowed one is refused by the hardware check) and deny-all.
/// Core 1's data and stack page is the first page of app slot 1's data region (kcore slots), so core 0's U runs
/// (slot 0) and core 1's never share a page. Returns the data page.
fn u_view() -> usize {
    // SAFETY: a linker symbol; only its address is used.
    let utext = unsafe { &_utext as *const u8 as usize };
    let udata = platform::slot(1).data;
    crate::pmp::apply(utext, udata, UPAGE);
    udata
}

#[cfg(feature = "check")]
/// Run one U stub on core 1 (the core-local deny rows and the access shapes, review H1 on both harts). The entry must
/// lie on the U stub page, so a bad message can never make core 1 run U code anywhere else.
/// `view` 1 loads the #622 APM probe view instead (probe-622 builds only; the PMP grants MMIO, so only the APM refuses
/// U); `a1` reaches U.
fn u_run(entry: usize, a0: usize, limit_ms: u32, view: u32, a1: usize) -> [u32; 6] {
    // SAFETY: a linker symbol; only its address is used.
    let utext = unsafe { &_utext as *const u8 as usize };
    if !(utext..utext + UPAGE).contains(&entry) {
        return [u32::MAX; 6];
    }
    // The APM probe view exists only in the probe-622 bench image (review-622 A1); anything else refuses.
    let udata = match view {
        0 => u_view(),
        #[cfg(feature = "probe-622")]
        1 => crate::bringup_apm_probe::probe_view(platform::slot(1).data),
        _ => return [u32::MAX; 6],
    };
    let u = match limit_ms {
        0 => mtrap::run_u(entry, udata + UPAGE, a0, a1),
        ms => mtrap::run_u_limit(entry, udata + UPAGE, a0, a1, ms as u64 * 1000),
    };
    let (code, tval, epc) =
        u.fault.map_or((0xFFF, 0, 0), |f| (lichen_kcore::trap::decode(f.cause).code as u32, f.tval, f.epc));
    let mil = hw::trap::mintstatus() >> 24;
    [code, tval, epc, u.exit.unwrap_or(0) as u32, u.exit.is_some() as u32, u.timed_out as u32 | mil << 8]
}
