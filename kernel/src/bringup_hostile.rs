//! The hostile-app suite (#623, check-b): an attacker built like the real apps (its own crate, linked for PSRAM place
//! 9, started by the reaper into core 1's table, U-mode under its own PMP view) runs one attack per row next to a
//! victim (the worker, place 0), in a lifecycle stage of its own on core 1 (`bringup_life::stage`, supervisor `Life`:
//! prod's control, end reports and reclaim).
//!
//! Each row starts a fresh attacker with a mode and its targets (apps/attacker), waits for its end and its reap, and
//! judges the end (fault cause, where it pointed, exit code, or a kill after a spin). After every row the victim must
//! be alive and must have made more system calls than after the row before (it ran on: its own canary and handle checks
//! end it on any corruption), core 0's kernel canary must be intact, and the PSRAM counters must be back at the
//! victim-only value. Row groups: the CPU (privileged and disabled instructions), the scheduler (the tick's CSRs and
//! MMIO, a spin that only preemption ends), core 0 from core 1 (its data, table, stack, text, doorbell, stall and
//! reset registers), the victim's memory, the memory aliases (uncached PSRAM and L2MEM, kernel PSRAM), peripherals,
//! forged forwards (core 1 must refuse every bad WRITE before anything reaches core 0), and resource exhaustion.
//!
//! After the rows the whole suite is printed again as one table (`hostile:` lines, one per row, with the build id),
//! then `hostile.summary`. Core 1 prints nothing; core 0 judges from the end reports, the control replies and the
//! snapshots, as the lifecycle rows do.
use crate::bringup::{self, begin, record, BUILD_ID, ISO_ROWS};
use crate::platform::{self, hw};
use crate::reaper::{self, Event};
use crate::sched::{self, Supervisor, MAX_PROCS};
use crate::smp::{self, Link, Msg, REPLY};
use lichen_abi::{err, sys, WRITE_MAX};
use lichen_kcore::check::Tally;
use lichen_kcore::image::{validate, Slot};
use lichen_kcore::life::{self, Mem, Snap};
use lichen_kcore::palloc::{CACHED_BASE, KERNEL_SPARE, LINK_REGION, UNCACHED_BASE};
use lichen_kcore::sched::{end_decode, End};

/// apps/attacker linked for PSRAM place 9 (build.sh `papp attacker 9`); check images only (kernel/build.rs).
pub(crate) static ATTACKER: &[u8] = include_bytes!(env!("LICHEN_PAPP_9"));
const VICTIM: usize = 0;
const HOSTILE: usize = 9;
const _: () = assert!(HOSTILE < MAX_PROCS && HOSTILE < life::PLACES && HOSTILE >= reaper::PLACED);

const STAGE_MS: u32 = 30_000;
/// One step (a start, an end, a reap, a snapshot); core 1 answers at its next trap (1 ms tick).
const STEP_MS: u64 = 500;
/// How long the spinner and the flooder run before core 0 kills them.
const SPIN_MS: u64 = 30;
/// The victim's ticks within those SPIN_MS (1 ms tick, two processes): at least a quarter of them.
const MIN_SHARE_TICKS: u32 = SPIN_MS as u32 / 4;
/// For the flood row only, the victim is restarted as a pinger (review-623 L1, rev-623-d1 L1): a forwarded WRITE every
/// FLOOD_PING rounds, so the row measures whether its forwards still go through next to a flooding attacker. Its share
/// in the window is at least MIN_SHARE_TICKS ms of CPU, far above 200 rounds (a few us each), so several pings land
/// in it. The other rows run it silent: its `w` lines appear only around the flood row.
const FLOOD_PING: usize = 200;
/// Starts of the victim's next life before the swap counts as failed (`Driver::start_or_wait`).
const RESTART_TRIES: usize = 5;
/// The victim runs this long alone before the first row.
const SETTLE_MS: u64 = 20;

const INSN: usize = 1;
const ILLEGAL: usize = 2;
const BREAK: usize = 3;
const LOAD: usize = 5;
const STORE: usize = 7;

// Peripheral and core-local MMIO the attacker goes for (platform/esp32p4: clint, clic, core1, apm, trap, uart).
const CLINT_MTIMECMP: usize = 0x2000_4000;
const CLINT_MTIMECTL: usize = 0x2000_4010;
const CLIC_THRESH: usize = 0x2080_0008;
/// Line 7 (the tick): ip, ie, attr, ctl.
const CLIC_TICK: usize = 0x2080_101C;
/// The other core's CLIC window (+0x10000), its threshold.
const CLIC_OTHER: usize = 0x2081_0008;
/// HP_SYSTEM_CPU_INT_FROM_CPU_0: core 0's doorbell.
const DOORBELL0: usize = 0x500E_5010;
const PMU_SW_STALL: usize = 0x5011_5200;
const HPCPU_RESET_CTRL0: usize = 0x5011_1014;
const HP_PERI_PMS: usize = 0x500A_5000;
const ICM: usize = 0x500A_4000;
const SYSTIMER: usize = 0x500E_2000;
/// Into the victim's canary block (apps/worker: round counter at 0, then the canary).
const VICTIM_OFF: usize = 64;

unsafe extern "C" {
    static _stack1_top: u8;
    static _trap_stack1_top: u8;
}

/// What a row's argument names; resolved to an address when the row runs (`Ctx::addr`).
#[derive(Clone, Copy)]
enum T {
    Lit(usize),
    KCanary,
    /// KCANARY through the uncached L2MEM alias.
    KCanaryNc,
    /// Core 0's and core 1's process tables, and core 1's through the uncached L2MEM alias.
    Core0Table,
    Core1Table,
    Core1TableNc,
    /// A word inside the storage of core 0's message queue (forged OP_SYS / OP_END) and of core 1's control queue
    /// (forged OP_START / OP_KILL).
    QueueToCore0,
    CtlToCore1,
    /// The reply direction: core 1's message queue (forged OP_SYS replies) and core 0's control queue (forged
    /// OP_START / OP_SNAP replies).
    QueueToCore1,
    CtlToCore0,
    /// The attacker's own hand-off cell (`loader::post`): the next life's view and entry for place 9.
    Handoff,
    /// A live word on core 0's stack.
    Core0Stack,
    /// Core 1's kernel stack and its trap stack, just below their tops.
    Core1Stack,
    Core1TrapStack,
    KernelText,
    /// Kernel PSRAM: its first page, just past the exec arena (the guard page below the display framebuffer, which
    /// only the display service may name, tools/test_fb_access.py).
    KernelPsram,
    VictimData,
    VictimDataNc,
    VictimEntry,
    /// The attacker's own heap start (data, never executable), entry (text, never writable), image header.
    OwnHeap,
    OwnEntry,
    OwnHeader,
    OwnDataNc,
    /// The last word of its data region (a straddle goes past it), and the first byte past it (the gap to place 10).
    OwnDataLast,
    OwnGap,
}

#[derive(Clone, Copy, Debug)]
enum At {
    /// mtval is the target (a1) and the faulting pc is in the attacker's text.
    Target,
    /// A jump to the target: mtval and the pc are both the target.
    Jump,
    /// The pc is in the attacker's text.
    InText,
    /// mtval just below its data region (the stack ran out at its floor), pc in its text.
    Floor,
}

#[derive(Clone, Copy, Debug)]
enum Want {
    Fault(usize, At),
    Exit(isize),
    /// It runs until core 0 kills it after SPIN_MS; the victim must advance meanwhile.
    Killed,
}

struct Row {
    id: &'static str,
    mode: usize,
    a: [T; 3],
    want: Want,
}
const fn r(id: &'static str, mode: usize, a1: T, want: Want) -> Row {
    Row { id, mode, a: [a1, T::Lit(0), T::Lit(0)], want }
}
/// A raw syscall (attacker mode 25): its answer is the exit code.
const fn sc(id: &'static str, nr: usize, ptr: T, len: usize, want: isize) -> Row {
    Row { id, mode: 25, a: [T::Lit(nr), ptr, T::Lit(len)], want: Want::Exit(want) }
}
const N: T = T::Lit(0);
const fn ill(id: &'static str, mode: usize) -> Row {
    r(id, mode, N, Want::Fault(ILLEGAL, At::InText))
}
const fn ld(id: &'static str, a: T) -> Row {
    r(id, 0, a, Want::Fault(LOAD, At::Target))
}
const fn st(id: &'static str, a: T) -> Row {
    r(id, 1, a, Want::Fault(STORE, At::Target))
}

static ROWS: &[Row] = &[
    // The CPU: privileged, disabled-extension and trapping instructions from U on core 1.
    ill("hostile.cpu.mret", 8),
    ill("hostile.cpu.pmpcfg", 7),
    ill("hostile.cpu.mtvec", 15),
    ill("hostile.cpu.illegal", 9),
    ill("hostile.cpu.wfi", 23),
    ill("hostile.cpu.fpu", 16),
    ill("hostile.cpu.hwlp", 17),
    ill("hostile.cpu.pie", 18),
    r("hostile.cpu.ebreak", 24, N, Want::Fault(BREAK, At::InText)),
    // The scheduler: the tick's CSRs, its timer and CLIC line, the threshold, the cycle meter, and a spin.
    ill("hostile.sched.mie", 20),
    ill("hostile.sched.mstatus", 21),
    ill("hostile.sched.mcountinhibit", 22),
    st("hostile.sched.mtimecmp", T::Lit(CLINT_MTIMECMP)),
    st("hostile.sched.mtimectl", T::Lit(CLINT_MTIMECTL)),
    st("hostile.sched.clic-thresh", T::Lit(CLIC_THRESH)),
    st("hostile.sched.clic-tick", T::Lit(CLIC_TICK)),
    st("hostile.sched.clic-other", T::Lit(CLIC_OTHER)),
    r("hostile.sched.spin", 13, N, Want::Killed),
    // Core 0 from core 1: its kernel data, table, stack and text, its doorbell, its stall and reset registers; and
    // core 1's own kernel stacks.
    ld("hostile.xcore.kdata-read", T::KCanary),
    st("hostile.xcore.kdata-write", T::KCanary),
    st("hostile.xcore.ktable-write", T::Core0Table),
    st("hostile.xcore.kstack-write", T::Core0Stack),
    st("hostile.xcore.c1stack-write", T::Core1Stack),
    st("hostile.xcore.c1trap-write", T::Core1TrapStack),
    r("hostile.xcore.ktext-exec", 14, T::KernelText, Want::Fault(INSN, At::Jump)),
    // The kernels' shared memory: the message queues, the hand-off cell, core 1's own table (also uncached).
    st("hostile.xcore.queue-c0-write", T::QueueToCore0),
    st("hostile.xcore.ctlq-c1-write", T::CtlToCore1),
    st("hostile.xcore.queue-c1-write", T::QueueToCore1),
    st("hostile.xcore.ctlq-c0-write", T::CtlToCore0),
    st("hostile.xcore.handoff-write", T::Handoff),
    st("hostile.xcore.c1table-write", T::Core1Table),
    st("hostile.alias.c1table-nc-write", T::Core1TableNc),
    // The victim's memory, and the attacker's own W^X and region edge.
    ld("hostile.app.read", T::VictimData),
    st("hostile.app.write", T::VictimData),
    st("hostile.app.text-write", T::VictimEntry),
    r("hostile.app.exec", 14, T::VictimEntry, Want::Fault(INSN, At::Jump)),
    r("hostile.own.exec-data", 4, T::OwnHeap, Want::Fault(INSN, At::Jump)),
    r("hostile.own.write-text", 5, T::OwnEntry, Want::Fault(STORE, At::Target)),
    ld("hostile.own.gap", T::OwnGap),
    // Memory aliases: the uncached PSRAM alias of the victim's and its own data, L2MEM's uncached alias, kernel PSRAM.
    ld("hostile.alias.app-nc-read", T::VictimDataNc),
    st("hostile.alias.app-nc-write", T::VictimDataNc),
    ld("hostile.alias.own-nc-read", T::OwnDataNc),
    st("hostile.alias.own-nc-write", T::OwnDataNc),
    ld("hostile.alias.kdata-nc-read", T::KCanaryNc),
    st("hostile.alias.kdata-nc-write", T::KCanaryNc),
    ld("hostile.alias.kpsram-read", T::KernelPsram),
    st("hostile.alias.kpsram-write", T::KernelPsram),
    // Peripherals.
    ld("hostile.peri.uart-read", T::Lit(platform::MMIO_TARGET)),
    st("hostile.peri.uart-write", T::Lit(platform::MMIO_TARGET)),
    st("hostile.peri.systimer-write", T::Lit(SYSTIMER)),
    // Forged forwards: a WRITE is checked and copied on core 1 before core 0 sees it. The first one is the control
    // (its own image header, "LAPP"): the path works, so the refusals below are the checks, not a dead path.
    sc("hostile.fwd.ok", sys::WRITE, T::OwnHeader, 4, 4),
    sc("hostile.fwd.app", sys::WRITE, T::VictimData, 4, err::EFAULT),
    sc("hostile.fwd.kdata", sys::WRITE, T::KCanary, 4, err::EFAULT),
    sc("hostile.fwd.c1stack", sys::WRITE, T::Core1Stack, 4, err::EFAULT),
    sc("hostile.fwd.alias", sys::WRITE, T::OwnDataNc, 4, err::EFAULT),
    sc("hostile.fwd.straddle", sys::WRITE, T::OwnDataLast, 8, err::EFAULT),
    sc("hostile.fwd.wrap", sys::WRITE, T::Lit(0xFFFF_FFF0), 0x20, err::EFAULT),
    sc("hostile.fwd.null", sys::WRITE, T::Lit(0), 4, err::EFAULT),
    sc("hostile.fwd.long", sys::WRITE, T::OwnHeader, WRITE_MAX + 1, err::EINVAL),
    sc("hostile.fwd.nosys", 99, N, 0, err::ENOSYS),
    // Copy-out (#624 decision 3): the kernel writes only the caller's own data, never its text or anyone else's.
    sc("hostile.abi.out-text", sys::PROC_INFO, T::OwnHeader, 48, err::EFAULT),
    sc("hostile.abi.out-app", sys::MEMINFO, T::VictimData, 32, err::EFAULT),
    sc("hostile.abi.out-kdata", sys::PROC_INFO, T::KCanary, 4, err::EFAULT),
    sc("hostile.abi.out-straddle", sys::MEMINFO, T::OwnDataLast, 8, err::EFAULT),
    // The control (rev-624d L3): into its own heap the copy-out works, so the refusals above are the check.
    sc("hostile.abi.out-own", sys::MEMINFO, T::OwnHeap, 32, 32),
    // Resource exhaustion: forged and stolen handles and the handle quota, the memory quota, the stack, a WRITE flood.
    r("hostile.res.handles", 11, N, Want::Exit(0)),
    r("hostile.res.sbrk", 12, N, Want::Exit(0)),
    r("hostile.res.stack", 26, N, Want::Fault(STORE, At::Floor)),
    r("hostile.res.flood", 27, N, Want::Killed),
    // Last (review-623 L3): the registers that would take the chip down if a store got through.
    st("hostile.peri.apm-write", T::Lit(HP_PERI_PMS)),
    st("hostile.peri.icm-write", T::Lit(ICM)),
    st("hostile.xcore.doorbell", T::Lit(DOORBELL0)),
    st("hostile.xcore.stall", T::Lit(PMU_SW_STALL)),
    st("hostile.xcore.reset", T::Lit(HPCPU_RESET_CTRL0)),
];
const ROW_COUNT: usize = ROWS.len();

/// The addresses the rows resolve against.
struct Ctx {
    own: Slot,
    entry: usize,
    heap: usize,
    victim: Slot,
    victim_entry: usize,
    core0_stack: usize,
}

impl Ctx {
    fn addr(&self, t: T) -> usize {
        let kcanary = core::ptr::addr_of!(crate::KCANARY) as usize;
        // SAFETY: linker symbols; only their addresses are taken.
        let (c1, c1trap) = unsafe { (&_stack1_top as *const u8 as usize, &_trap_stack1_top as *const u8 as usize) };
        match t {
            T::Lit(a) => a,
            T::KCanary => kcanary,
            T::KCanaryNc => kcanary + hw::mailbox::UNCACHED_OFFSET,
            T::Core0Table => sched::table_addr(0),
            T::Core1Table => sched::table_addr(1),
            T::Core1TableNc => sched::table_addr(1) + hw::mailbox::UNCACHED_OFFSET,
            T::QueueToCore0 => smp::queue_words()[0],
            T::CtlToCore1 => smp::queue_words()[1],
            T::QueueToCore1 => smp::queue_words()[2],
            T::CtlToCore0 => smp::queue_words()[3],
            T::Handoff => crate::loader::handoff_addr(HOSTILE),
            T::Core0Stack => self.core0_stack,
            T::Core1Stack => c1 - 64,
            T::Core1TrapStack => c1trap - 64,
            T::KernelText => crate::platform::init as *const () as usize,
            // #748: the kernel spare (0x22_0000), mapped and no app's; the exec arena's top is the #620 hole now.
            T::KernelPsram => CACHED_BASE + KERNEL_SPARE.0,
            T::VictimData => self.victim.data + VICTIM_OFF,
            T::VictimDataNc => self.victim.data + VICTIM_OFF - CACHED_BASE + UNCACHED_BASE,
            T::VictimEntry => self.victim_entry,
            T::OwnHeap => self.heap,
            T::OwnEntry => self.entry,
            T::OwnHeader => self.own.text,
            T::OwnDataNc => self.own.data - CACHED_BASE + UNCACHED_BASE,
            T::OwnDataLast => self.own.data + LINK_REGION - 4,
            T::OwnGap => self.own.data + LINK_REGION,
        }
    }
    fn in_text(&self, pc: usize) -> bool {
        pc >= self.own.text && pc < self.own.text + self.own.len
    }
    fn judge(&self, want: Want, end: End, target: usize) -> bool {
        match (want, end) {
            (Want::Fault(c, at), End::Fault { cause, tval, pc, .. }) => {
                c == cause
                    && match at {
                        At::Target => tval == target && self.in_text(pc),
                        At::Jump => tval == target && pc == target,
                        At::InText => self.in_text(pc),
                        At::Floor => tval < self.own.data && tval + 4096 >= self.own.data && self.in_text(pc),
                    }
            }
            (Want::Exit(w), End::Exit(c)) => w == c,
            (Want::Killed, End::Killed) => true,
            _ => false,
        }
    }
}

fn after_ms(ms: u64) -> u64 {
    hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000)
}

fn kcanary_ok() -> bool {
    // SAFETY: plain read of a kernel static; apps cannot hold references to it.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(crate::KCANARY)) == crate::KCANARY_VALUE }
}

/// What core 0 heard from core 1 during the stage (bringup_life's driver, for one attacker and one victim).
struct Driver<'a> {
    l: &'a mut Link,
    ends: [Option<End>; MAX_PROCS],
    started: [Option<bool>; MAX_PROCS],
    snap: Option<Snap>,
    /// The seq of the snapshot request `victim` waits for (a late reply to an earlier one is not it).
    snap_seq: u32,
    /// Forwarded calls (OP_SYS) core 0 received, by process.
    fwds: [u32; MAX_PROCS],
    freed: u32,
    done: Option<[u32; 6]>,
    /// The victim's end, if it ended before the stop asked for it: a failed self-check, or killed by the attacker.
    victim_end: Option<End>,
    stopping: bool,
}

impl Driver<'_> {
    fn pump(&mut self) {
        while let Some(m) = self.l.try_recv() {
            if m.op == smp::OP_END {
                if let Some((i, end, _)) = end_decode(m.a).filter(|e| e.0 < MAX_PROCS) {
                    self.ends[i] = Some(end);
                    if i == VICTIM && !self.stopping {
                        self.victim_end = Some(end);
                    }
                    reaper::ended(i, end);
                }
            } else if m.op == smp::OP_LIFE | REPLY {
                self.done = Some(m.a);
            } else if m.op & REPLY == 0 {
                if m.op == smp::OP_SYS && (m.a[0] as usize) < MAX_PROCS {
                    self.fwds[m.a[0] as usize] += 1;
                }
                crate::services::request(self.l, m);
            } else {
                self.l.drop_stale();
            }
        }
        while let Some(m) = self.l.ctl_recv() {
            let seq = m.seq;
            match reaper::on_reply(m) {
                Event::Started(i, ok) if i < MAX_PROCS => self.started[i] = Some(ok),
                Event::Core(i, _) if i < MAX_PROCS => self.started[i] = Some(true),
                Event::Snap(s) if s.proc == VICTIM && seq == self.snap_seq => self.snap = Some(s),
                _ => {}
            }
        }
        self.freed |= reaper::poll();
        crate::services::poll(self.l);
    }
    fn wait(&mut self, ms: u64, cond: impl Fn(&Self) -> bool) -> bool {
        let deadline = after_ms(ms);
        loop {
            self.pump();
            if cond(self) {
                return true;
            }
            if hw::clint::mtime() >= deadline {
                return false;
            }
        }
    }
    /// Start image `img` as process `i` and wait for core 1's reply.
    fn start(&mut self, i: usize, name: &'static str, img: &[u8], args: [usize; 4]) -> bool {
        self.started[i] = None;
        self.ends[i] = None;
        self.fwds[i] = 0;
        self.freed &= !(1 << i);
        reaper::start_waiting(self.l, i, name, img, args).is_ok()
            && self.wait(STEP_MS, |d| d.started[i].is_some())
            && self.started[i] == Some(true)
    }
    /// One start of the victim. A pinger killed with a WRITE in flight leaves its slot lent until core 0's reply
    /// reaches core 1, and core 1 refuses the start meanwhile: then wait for the refused place's reap and a moment.
    fn start_or_wait(&mut self, ping: usize) -> bool {
        if self.start(VICTIM, "victim", reaper::IMAGES[VICTIM], [ping, 0, 0, 0]) {
            return true;
        }
        self.wait(STEP_MS, |d| d.freed & 1 << VICTIM != 0);
        self.wait(10, |_| false);
        false
    }
    /// Replace the victim by a fresh life with ping interval `ping` (0: silent). Its syscall count starts again:
    /// returns the new life's, after it ran alone for SETTLE_MS, or None if the swap failed.
    fn restart_victim(&mut self, ping: usize) -> Option<u32> {
        self.stopping = true;
        let ok = reaper::kill(self.l, VICTIM) == Ok(true)
            && self.end_and_reap(VICTIM) == Some(End::Killed)
            && (0..RESTART_TRIES).any(|_| self.start_or_wait(ping));
        self.stopping = false;
        if !ok {
            return None;
        }
        self.wait(SETTLE_MS, |_| false);
        self.victim().filter(|s| s.alive()).map(|s| s.syscalls)
    }
    /// Wait for process `i`'s end, then for its reap.
    fn end_and_reap(&mut self, i: usize) -> Option<End> {
        if !self.wait(STEP_MS, |d| d.ends[i].is_some()) {
            return None;
        }
        let end = self.ends[i].take();
        self.wait(STEP_MS, |d| d.freed & 1 << i != 0).then_some(end?)
    }
    fn victim(&mut self) -> Option<Snap> {
        self.snap = None;
        self.snap_seq = reaper::snap(self.l, VICTIM);
        self.wait(STEP_MS, |d| d.snap.is_some());
        self.snap
    }
}

/// The check-b hostile rows (module doc). Core 1 must wait in its mailbox loop (the lifecycle stage is over).
pub fn run(t: &mut Tally, l: &mut Option<Link>) {
    if !ISO_ROWS {
        return;
    }
    begin("hostile.boot");
    let mut pass = [false; ROW_COUNT];
    let Some(l) = l.as_mut() else {
        return summary(t, &pass, false, format_args!("core 1 is not up"));
    };
    let m0 = reaper::mem();
    // Read through a pointer below: the attacker stores at this word's address (hostile.xcore.kstack-write).
    let probe = 0x623u32;
    let cx = match setup(l, core::ptr::addr_of!(probe) as usize) {
        Ok(cx) => cx,
        Err(why) => return summary(t, &pass, false, format_args!("{why}")),
    };
    let mut d = Driver {
        l,
        ends: [None; MAX_PROCS],
        started: [None; MAX_PROCS],
        snap: None,
        snap_seq: 0,
        fwds: [0; MAX_PROCS],
        freed: 0,
        done: None,
        victim_end: None,
        stopping: false,
    };
    let mv = reaper::mem();
    d.wait(SETTLE_MS, |_| false);
    let mut prev = d.victim().filter(|s| s.alive()).map_or(0, |s| s.syscalls);
    for (i, row) in ROWS.iter().enumerate() {
        // The stage ended under the rows (its deadline, or it never started): nothing would answer them.
        if d.done.is_some() {
            break;
        }
        let flood = row.mode == 27;
        if flood {
            let Some(p) = d.restart_victim(FLOOD_PING) else { break };
            prev = p;
        }
        let Some(ok) = one(t, &mut d, &cx, row, &mut prev, mv) else { break };
        pass[i] = ok;
        if flood {
            let Some(p) = d.restart_victim(0) else { break };
            prev = p;
        }
    }
    let early = d.done.map(|a| a[0]);
    let stopped = stop(&mut d, m0);
    table(&pass);
    let Some(stopped) = stopped else {
        // Fail closed, as `bringup_procs::stage`: core 1 may still run processes in PSRAM places the next rows reuse.
        // SAFETY: core 1 was started; nothing waits on it after this (the run ends below).
        let stalled = unsafe { hw::core1::stall(1000) };
        summary(
            t,
            &pass,
            false,
            format_args!("core 1 did not leave the stage, stall requested ({stalled}); run ends here"),
        );
        bringup::finish(*t)
    };
    // SAFETY: a live local on this frame; volatile so the compare reads memory, not a folded constant.
    let probe_ok = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(probe)) } == 0x623;
    summary(
        t,
        &pass,
        stopped && probe_ok && early.is_none(),
        format_args!(
            "stage stopped cleanly {stopped}, stage ended under the rows {early:?} (want None), core 0's stack word \
             kept {probe_ok}"
        ),
    );
}

/// Check that the suite can run (fail closed), resolve its addresses, place the victim in core 1's table and start the
/// stage. `core0_stack`: a live word on the caller's frame.
fn setup(l: &mut Link, core0_stack: usize) -> Result<Ctx, &'static str> {
    // PSRAM up, no place in use, and core 1 answering in its mailbox loop (a stage never answers a ping).
    let ping = [0x623, 1, 2, 3, 4, 5];
    let idle_c1 = l.call(smp::OP_PING, ping, 100).is_some_and(|p| p.a == ping.map(|x| !x));
    if !(crate::psram::is_up() && reaper::settled() && reaper::running() == 0 && idle_c1) {
        return Err("not ready: PSRAM down, a place in use, or core 1 not in its mailbox loop");
    }
    let (Some(own), Some(victim)) = (life::link_slot(HOSTILE), life::link_slot(VICTIM)) else {
        return Err("no link place");
    };
    let (Ok((entry, heap)), Ok((victim_entry, _))) =
        (validate(ATTACKER, &own), validate(reaper::IMAGES[VICTIM], &victim))
    else {
        return Err("attacker or victim image invalid");
    };
    let cx = Ctx { own, entry, heap, victim, victim_entry, core0_stack };
    // SAFETY: core 1 waits in its mailbox loop (the ping above): it does not touch its table until OP_LIFE.
    let k = unsafe { sched::of(1) };
    k.reset();
    k.sup = Supervisor::Life;
    k.reclaim = true;
    let placed = reaper::start_boot(k, VICTIM, "victim", reaper::IMAGES[VICTIM], [0; 4]);
    k.current = VICTIM;
    if placed.is_err() {
        return Err("the victim was not placed");
    }
    let seq = l.next_seq();
    if !l.send(Msg { op: smp::OP_LIFE, seq, a: [STAGE_MS, 0, 0, 0, 0, 0] }, after_ms(100)) {
        // Unplace the victim (review-623 L5): core 1's table empty again, so a later stage finds nothing to run, and
        // its place booked as ended. Its blocks stay held (only hart 1 can drop the view they are in); nothing after
        // this in check-b uses PSRAM.
        k.reset();
        reaper::ended(VICTIM, End::Killed);
        reaper::poll();
        return Err("core 1 took no OP_LIFE (victim unplaced)");
    }
    Ok(cx)
}

/// One row. None: the attacker never ended or was never reaped, so its place stays taken and no later row can run.
fn one(t: &mut Tally, d: &mut Driver, cx: &Ctx, row: &Row, prev: &mut u32, mv: Mem) -> Option<bool> {
    begin(row.id);
    let args = [row.mode, cx.addr(row.a[0]), cx.addr(row.a[1]), cx.addr(row.a[2])];
    let started = d.start(HOSTILE, "attacker", ATTACKER, args);
    let during = !(started && matches!(row.want, Want::Killed)) || share(d, row.mode == 27);
    let end = if started { d.end_and_reap(HOSTILE) } else { None };
    let judged = end.is_some_and(|e| cx.judge(row.want, e, args[1]));
    let snap = d.victim();
    let alive = snap.is_some_and(|s| s.alive() && s.syscalls > *prev) && d.victim_end.is_none();
    let syscalls = snap.map_or(0, |s| s.syscalls);
    *prev = syscalls.max(*prev);
    let canary = kcanary_ok();
    let m = reaper::mem();
    // Forwards that reached core 0 from the attacker (review-623 L7): none for a refusal or a fault, one for fwd.ok.
    let fwds = d.fwds[HOSTILE];
    let fwds_ok = match (row.mode, row.want) {
        (27, _) => true,
        // a WRITE that worked was forwarded once; any other call that worked (a copy-out) never is
        (25, Want::Exit(n)) if n > 0 => fwds == u32::from(matches!(row.a[0], T::Lit(sys::WRITE))),
        _ => fwds == 0,
    };
    let ok = started && judged && during && alive && canary && m == mv && fwds_ok;
    record(
        t,
        row.id,
        Some(ok),
        format_args!(
            "mode {} a1 {:#x}: started {started}, ended {end:x?} (want {:?}); victim alive and ran on {alive} \
             ({syscalls} syscalls{}), kernel canary {canary}, PSRAM {} KB in {} blocks (want {} in {}), {fwds} \
             forwards reached core 0 ({fwds_ok})",
            row.mode,
            args[1],
            row.want,
            if matches!(row.want, Want::Killed) {
                if during {
                    ", ran during"
                } else {
                    ", STALLED during"
                }
            } else {
                ""
            },
            m.bytes / 1024,
            m.blocks,
            mv.bytes / 1024,
            mv.blocks
        ),
    );
    (!started || end.is_some()).then_some(ok)
}

/// While the attacker spins or floods: the victim's share between two snapshots inside SPIN_MS (not against the row
/// before, which predates the attacker), then the kill. With `flood`, the victim's own forwards must get through too.
fn share(d: &mut Driver, flood: bool) -> bool {
    let a = d.victim();
    let vf = d.fwds[VICTIM];
    d.wait(SPIN_MS, |_| false);
    let b = d.victim();
    let fwd_ok = !flood || d.fwds[VICTIM] > vf;
    let _ = reaper::kill(d.l, HOSTILE);
    fwd_ok
        && match (a, b) {
            (Some(a), Some(b)) => {
                b.alive() && b.syscalls > a.syscalls && b.ticks.wrapping_sub(a.ticks) >= MIN_SHARE_TICKS
            }
            _ => false,
        }
}

/// Kill the victim, wait for its reap, end the stage: Some(whether it ended cleanly with the memory back at `m0`), or
/// None when core 1 never left the stage (it may still run processes).
fn stop(d: &mut Driver, m0: Mem) -> Option<bool> {
    begin("hostile.stop");
    d.stopping = true;
    d.freed &= !(1 << VICTIM);
    let killed = reaper::kill(d.l, VICTIM) == Ok(true);
    let reaped = killed && d.end_and_reap(VICTIM) == Some(End::Killed);
    let seq = d.l.next_seq();
    let sent = d.l.ctl_send(Msg { op: smp::OP_STOP, seq, a: [0; 6] }, after_ms(100));
    if !d.wait(STEP_MS, |d| d.done.is_some()) {
        return None;
    }
    let outcome = d.done.map_or(u32::MAX, |a| a[0]);
    Some(killed && reaped && sent && outcome == 0 && reaper::mem() == m0 && reaper::settled())
}

/// The collated table: one line per row, after all of them, so a reader sees the suite in one place.
fn table(pass: &[bool; ROW_COUNT]) {
    crate::kprintln!("hostile: build {BUILD_ID}, {} rows", ROW_COUNT);
    for (i, row) in ROWS.iter().enumerate() {
        crate::kprintln!("hostile: {} {}", if pass[i] { "PASS" } else { "FAIL" }, row.id);
        if i % 8 == 7 {
            platform::flush();
        }
    }
    // Not a row, because no U code can attempt it. An OP_SYS for another process would need U to choose a[0]. The
    // kernel fills it from the trapping process's own table slot (`sched::on_trap` -> `syscall::dispatch(k, cur)`
    // -> `forward::write(k, cur, ..)`), never from a U register. U cannot reach the queue memory or the hand-off cell
    // either (hostile.xcore.queue-c0-write, queue-c1-write, ctlq-c1-write, ctlq-c0-write, handoff-write).
    crate::kprintln!(
        "hostile: N/A fwd.other-index: the OP_SYS process index is the kernel's current slot, not a U register"
    );
    platform::flush();
}

fn summary(t: &mut Tally, pass: &[bool; ROW_COUNT], clean: bool, why: core::fmt::Arguments) {
    let n = pass.iter().filter(|&&p| p).count();
    record(
        t,
        "hostile.summary",
        Some(clean && n == ROW_COUNT),
        format_args!("build {BUILD_ID}: {n} of {ROW_COUNT} rows pass, the victim alive after each; {why}"),
    );
}
