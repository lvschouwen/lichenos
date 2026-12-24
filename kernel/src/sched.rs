//! The process model (#617): a process table per hart, the trap dispatcher, and a round-robin scheduler that switches
//! on the tick and reloads each process's precomputed PMP view. A process's identity is the index of the PCB that
//! trapped, never a value it passes.
//!
//! Each hart has its own `Kernel` (table, tick count, handles), touched only by that hart's trap handler, with one
//! hand-off: core 0 (the services core) fills core 1's table before it sends OP_PROCS, and reads it back after core 1
//! replied (`procs`). The mailbox push and pop (release, acquire) order both. Who judges the processes is the
//! supervisor (`Supervise`, chosen at build time, #659): in a check build the #607/#613 isolation harness on core 0
//! (`tests`) or the process stage on core 1 (`procs`); in prod the process manager (`prod`).
use crate::global::Global;
use crate::handles::Handles;
use crate::trap::Context;
use crate::{csr, kprintln, platform, pmp, syscall};
use core::mem::MaybeUninit;
use lichen_kcore::account::Share;
use lichen_kcore::account::{after_trap, over_cycles, reclaim_ranges, Meter};
use lichen_kcore::forward::Calls;
use lichen_kcore::grant::{Grant, Pids};
use lichen_kcore::ipc::client::Client;
use lichen_kcore::life_state::permille_for;
use lichen_kcore::objects::Objects;
use lichen_kcore::sched::{in_frame, over_budget, pick_shared};
use lichen_kcore::view::View;

/// Process slots per hart (#659 W2 A): at least 8 resident apps and room to start more (a check stage uses three: two
/// apps and an idle process).
pub const MAX_PROCS: usize = 16;
// A pid's place is the hart's base plus the index here (`grant::Pids::of_hart`): 8 bits for both harts.
const _: () = assert!(MAX_PROCS * HARTS <= 256);
// an owner id is a process index, and palloc has OWNERS of them (#782 M2 measurement, #792)
const _: () = assert!(MAX_PROCS <= lichen_kcore::palloc::OWNERS);
// The process manager's places (#634: SD apps are linked and started only below it).
const _: () = assert!(MAX_PROCS == lichen_kcore::procman::PROC_SLOTS);
const HARTS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Free,
    Ready,
    /// Waiting for the reply to a forwarded syscall (#619): never scheduled until the reply makes it Ready.
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    Blocked,
    Ended,
}
impl State {
    /// Still a live process (it may run again), whether it can run right now or waits for a reply.
    pub fn alive(self) -> bool {
        matches!(self, State::Ready | State::Blocked)
    }
}
pub use lichen_kcore::sched::End;

pub use lichen_kcore::heap::Heap;
pub use lichen_kcore::image::Slot;

/// The process control block.
pub struct Pcb {
    pub state: State,
    pub ctx: Context,
    pub name: &'static str,
    pub slot: Slot,
    /// The PMP view, planned and checked once at load; every switch to this process loads exactly this.
    pub view: Option<View>,
    /// Where SBRK's break may move (#750): in the data place, or the heap block core 0's reaper granted.
    pub heap: Heap,
    /// CPU budget in timer ticks; None = unlimited.
    pub budget: Option<u32>,
    pub ticks: u32,
    pub syscalls: u32,
    pub end: Option<End>,
    /// CPU time in cycles (#618): charged at every trap entry from the point the process was resumed.
    pub meter: Meter,
    /// CPU share (#626, `Limits::cpu_permille`): over it, the process runs only when nobody within theirs can.
    pub share: Share,
    /// End the process once its meter is past this many cycles (an SD app: the runaway watchdog, moved at every wait);
    /// None = unlimited. Unlike the tick budget, yielding
    /// before the tick does not dodge it.
    pub cycle_budget: Option<u64>,
    /// Bytes of the loaded image in the text region (what `reclaim` zeroes there).
    pub image_len: usize,
    /// The hart's tick count when the process ended.
    pub ended_tick: u64,
    /// mcycle spent giving the process's memory back at its end.
    pub reclaim_cycles: u32,
    /// The trap entry stamp of the forwarded call this process waits for, and whether its reply woke it while another
    /// process ran (the latency sample is then taken when it is resumed, `resume`).
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub call_entry: u32,
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub call_woken: bool,
    /// Forwarded calls that came back, and the longest round trip among them (cycles).
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub call_n: u32,
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub call_max: u32,
    /// prod (#659): core 0 has this process's end (OP_END), so it is reported once.
    #[cfg_attr(feature = "check", allow(dead_code))]
    pub end_reported: bool,
    /// Generation-qualified (#624 decision 6, `Kernel::pids`); PID_NONE for a free place.
    pub pid: u32,
    /// The ABI version from its image header (PROC_INFO).
    pub abi: u32,
    /// Its origin, effective caps and quotas (`lichen_kcore::grant`); the handle quota is set from it at load.
    pub grant: Grant,
    /// The process runs from PSRAM blocks core 0's reaper owns (#659 W2 A): at its end only its view is dropped here
    /// (`pmp::view_dropped`, on this hart), the zeroing is the reaper's.
    pub psram: bool,
}
impl Pcb {
    pub const EMPTY: Self = Self {
        state: State::Free,
        ctx: Context::ZERO,
        name: "",
        slot: Slot::new(0, 0, 0),
        view: None,
        heap: Heap::EMPTY,
        budget: None,
        share: Share::UNLIMITED,
        ticks: 0,
        syscalls: 0,
        end: None,
        meter: Meter::new(),
        cycle_budget: None,
        image_len: 0,
        ended_tick: 0,
        reclaim_cycles: 0,
        call_entry: 0,
        call_woken: false,
        call_n: 0,
        call_max: 0,
        end_reported: false,
        pid: lichen_abi::kobj::PID_NONE,
        abi: 0,
        grant: Grant::builtin(),
        psram: false,
    };
}

/// Who judges the processes after every trap, and what happens when nothing can run (#659: one static
/// implementation per profile, `Sup`; no indirect call on the trap path).
pub trait Supervise {
    /// After every trap's own outcome, before the next process is picked.
    fn poll(k: &mut Kernel);
    /// Nothing is Ready, not even idle. Returns once something is (prod waits in `wfi`); check builds end the run.
    fn nothing_runnable(k: &mut Kernel);
    /// Whether a WRITE from this hart's processes goes to core 0's console service (#619) instead of the local one.
    #[cfg(feature = "esp32p4")]
    fn forwards(k: &Kernel) -> bool;
}

/// Drop process `p`'s view, if it holds one (#664/#670): a view with PSRAM grants must reach `pmp::view_dropped` on
/// the hart it was built for, or its owner's blocks are never reaped. The next reload publishes the drop (`reload`).
pub fn drop_view(k: &mut Kernel, i: usize) {
    if let Some(v) = k.procs[i].view.take() {
        k.reload |= v.tag().is_some();
        pmp::view_dropped(v);
    }
}

#[cfg(feature = "check")]
pub type Sup = CheckSup;
#[cfg(not(feature = "check"))]
pub type Sup = crate::prod::ProdSup;

/// The check build's supervisor of a hart's table, picked at run time per stage: the isolation harness or the process
/// stage. `CheckSup` dispatches on it.
#[cfg(feature = "check")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Supervisor {
    Harness,
    #[cfg(feature = "esp32p4")]
    Procs,
    /// The check-b lifecycle stage (#659 W2 A, `bringup_life`): PSRAM processes started, killed and reaped while
    /// they run, with prod's control path. check-b only (check-a has no room for it).
    #[cfg(all(feature = "esp32p4", not(feature = "check-a")))]
    Life,
}

/// The check build's supervisor: whatever the hart's table names (`Kernel::sup`).
#[cfg(feature = "check")]
pub struct CheckSup;
#[cfg(feature = "check")]
impl Supervise for CheckSup {
    fn poll(k: &mut Kernel) {
        match k.sup {
            Supervisor::Harness => crate::tests::poll(k),
            #[cfg(feature = "esp32p4")]
            Supervisor::Procs => crate::procs::poll(k),
            #[cfg(all(feature = "esp32p4", not(feature = "check-a")))]
            Supervisor::Life => crate::bringup_life::poll(k),
        }
    }
    fn nothing_runnable(k: &mut Kernel) {
        #[cfg(all(feature = "esp32p4", not(feature = "check-a")))]
        if k.sup == Supervisor::Life {
            return crate::bringup_life::nothing_runnable(k);
        }
        kprintln!("sched: nothing runnable");
        match k.sup {
            Supervisor::Harness => crate::tests::finish(k),
            #[cfg(feature = "esp32p4")]
            Supervisor::Procs => crate::procs::finish(k),
            #[cfg(all(feature = "esp32p4", not(feature = "check-a")))]
            Supervisor::Life => unreachable!(),
        }
    }
    #[cfg(feature = "esp32p4")]
    fn forwards(k: &Kernel) -> bool {
        #[cfg(not(feature = "check-a"))]
        return matches!(k.sup, Supervisor::Procs | Supervisor::Life);
        #[cfg(feature = "check-a")]
        return k.sup == Supervisor::Procs;
    }
}

/// Stamp `$slot` with the low word of mcycle in a perf build; nothing at all otherwise (#659). The scheduler's
/// switch breakdown (`SwitchPerf::marks`) is made of these.
#[cfg(feature = "perf")]
macro_rules! mark {
    ($slot:expr) => {
        $slot = crate::csr::mcycle() as u32
    };
}
#[cfg(not(feature = "perf"))]
macro_rules! mark {
    ($slot:expr) => {};
}

/// Cycle samples (bss): the first `CAP` of a run are kept.
#[cfg(feature = "perf")]
pub struct Samples {
    pub buf: [u32; Samples::CAP],
    pub n: usize,
}
#[cfg(feature = "perf")]
impl Samples {
    pub const CAP: usize = 128;
    pub const fn new() -> Self {
        Self { buf: [0; Self::CAP], n: 0 }
    }
    pub fn push(&mut self, v: u32) {
        if let Some(s) = self.buf.get_mut(self.n) {
            *s = v;
            self.n += 1;
        }
    }
}

/// The switch cost (#617): tick-driven switches only.
#[cfg(feature = "perf")]
pub struct SwitchPerf {
    /// mcycle from the trap entry stamp to the end of trap_handler.
    pub switch: Samples,
    /// mcycle around `pmp::switch` alone, for the same switches.
    pub pmp: Samples,
    /// PMP registers written by the last tick-driven switch.
    pub pmp_writes: u32,
    /// (mcycle, registers written) of the last `pmp::switch`, whatever caused it.
    pub last_pmp: (u32, u32),
    /// Set by `on_trap` for trap_handler: this trap was a tick that switched processes.
    pub pending: bool,
    /// The last tick-driven switch, mcycle from the entry stamp at: on_trap's start, the tick handled (rearm and
    /// budget), the supervisor done, the next process scheduled (PMP reload included). Printed as a breakdown.
    pub marks: [u32; 4],
    /// mcycle from the trap entry stamp of a U-mode fault to the next process scheduled (#663): the victim ended
    /// (handles released, view dropped, memory reclaimed where `reclaim` is on) and the PMP loaded for its successor.
    /// The restore path and mret are not included, as for `switch`.
    pub fault: Samples,
}

/// One hart's process kernel. The switch samples live apart, in `PERF`.
pub struct Kernel {
    pub procs: [Pcb; MAX_PROCS],
    pub current: usize,
    /// The idle process: runs only when nothing else can, never ends on a budget.
    pub idle: Option<usize>,
    pub ticks: u64,
    pub handles: Handles<MAX_PROCS>,
    /// Notifications, timers, endpoints and the processes' waits on them (#625, `objects`).
    pub objects: Objects<MAX_PROCS>,
    /// The processes' calls to the IPC router in flight (#625 group b, `ipc`).
    pub ipc: Client<MAX_PROCS>,
    /// Each place's generation: never reset with a stage, so a pid is never reused within a boot (`reset`).
    pub pids: Pids<MAX_PROCS>,
    #[cfg(feature = "check")]
    pub sup: Supervisor,
    #[cfg(feature = "check")]
    pub harness: crate::tests::Harness,
    /// The whole run ends at this mtime (the supervisor checks it after every trap), so a run that keeps spinning is
    /// bounded even when no process has a budget (#612 review L-b).
    #[cfg(feature = "check")]
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub deadline: Option<u64>,
    /// An ended process gives its memory and PMP view back at once (`end_proc`). Off for the #607/#613 harness and
    /// the #617 spinner stages, whose rows read the dead processes' memory afterwards.
    pub reclaim: bool,
    /// The kernel's own time: trap entry to the resume of the next process, summed over every trap. With the meters of
    /// the processes it adds up to the stage's wall clock (`stage_cycles`).
    pub kernel_time: Meter,
    /// Core 1's time in `wfi` with nothing Ready, and how often it woke there (#659, review L3; `wait_ready`).
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub idle_time: Meter,
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub idle_wakeups: u32,
    /// What ended those `wfi`s (#659 phase 2e: tick, doorbell, neither; `smp::idle_woke`), kept across `reset` so the
    /// counters core 1 publishes only move forward.
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub wakes: lichen_kcore::ipi::Wakes,
    /// A view with PSRAM grants was dropped (`drop_view`) or a process was installed in the current slot: the next
    /// return to U goes through a real PMP reload, which publishes the drop (#664 fence) and loads the right view.
    pub reload: bool,
    /// The check-b lifecycle stage ends once this is set (OP_STOP) and no process is alive.
    #[cfg(feature = "check")]
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub stop: bool,
    /// A control reply the full queue refused, sent again before the next request is taken (`control`).
    #[cfg(feature = "esp32p4")]
    #[cfg_attr(feature = "check-a", allow(dead_code))]
    pub ctl_out: Option<crate::smp::Msg>,
    /// mcycle the stage took on its hart (set by `procs::stage`): the wall clock the meters add up to.
    #[cfg(feature = "check")]
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub stage_cycles: u64,
    /// Tick-driven switches, [from][to].
    pub preempts: [[u32; MAX_PROCS]; MAX_PROCS],
    /// Forwarded syscalls in flight, one per process at most (#619, `forward`).
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub calls: Calls<MAX_PROCS>,
    /// Forwarded calls this stage: sent, answered while the caller waited in the trap, answered later.
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub fwd: FwdCount,
}

#[derive(Clone, Copy, Default, Debug)]
#[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
pub struct FwdCount {
    pub sent: u32,
    pub fast: u32,
    pub slow: u32,
    /// Refused on core 1 before they left (the mailbox was full): the caller got EAGAIN.
    pub refused: u32,
}
impl FwdCount {
    const ZERO: Self = Self { sent: 0, fast: 0, slow: 0, refused: 0 };
}
impl Kernel {
    /// Write hart `hart`'s boot state into `p`, field by field (rev-624d H1). A whole Kernel is about 7.7 KB: built on
    /// a stack and then copied it took core 0's 16 KB stack past its end under kmain's own frames, so it never is.
    /// `fields_written` makes the build fail when a field is added and not written here.
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it. What it held is overwritten, not
    /// dropped (no field needs a drop).
    unsafe fn init_at(p: *mut Kernel, hart: usize) {
        use core::ptr::addr_of_mut as at;
        // SAFETY: every write below goes to one field of `*p` (caller's contract); the array fields are written one
        // element or row at a time, each in bounds.
        unsafe {
            let procs = at!((*p).procs).cast::<Pcb>();
            for i in 0..MAX_PROCS {
                procs.add(i).write(Pcb::EMPTY);
            }
            at!((*p).current).write(0);
            at!((*p).idle).write(None);
            at!((*p).ticks).write(0);
            Handles::init_at(at!((*p).handles));
            Objects::init_at(at!((*p).objects));
            at!((*p).ipc).write(Client::new());
            // MAX_PROCS * HARTS places fit a pid (asserted at MAX_PROCS)
            at!((*p).pids).write(Pids::of_hart(hart).expect("MAX_PROCS * HARTS places fit a pid"));
            #[cfg(feature = "check")]
            at!((*p).sup).write(Supervisor::Harness);
            #[cfg(feature = "check")]
            at!((*p).harness).write(crate::tests::Harness::new());
            #[cfg(feature = "check")]
            at!((*p).deadline).write(None);
            at!((*p).reclaim).write(false);
            at!((*p).kernel_time).write(Meter::new());
            at!((*p).idle_time).write(Meter::new());
            at!((*p).idle_wakeups).write(0);
            at!((*p).wakes).write(lichen_kcore::ipi::Wakes::new());
            at!((*p).reload).write(false);
            #[cfg(feature = "check")]
            at!((*p).stop).write(false);
            #[cfg(feature = "esp32p4")]
            at!((*p).ctl_out).write(None);
            #[cfg(feature = "check")]
            at!((*p).stage_cycles).write(0);
            let rows = at!((*p).preempts).cast::<[u32; MAX_PROCS]>();
            for i in 0..MAX_PROCS {
                rows.add(i).write([0; MAX_PROCS]);
            }
            at!((*p).calls).write(Calls::new());
            at!((*p).fwd).write(FwdCount::ZERO);
        }
    }
    /// Back to the boot state (core 0 before it fills core 1's table), in place.
    #[cfg(all(feature = "esp32p4", feature = "check"))]
    pub fn reset(&mut self) {
        let (calls, wakes, pids, badges) = (self.calls.carry(), self.wakes, self.pids, self.objects.badges());
        // SAFETY: `self` is a valid, exclusive Kernel; init_at overwrites it field by field, nothing needs a drop.
        unsafe { Self::init_at(self, 0) };
        // The pids go on (a pid is never reused within a boot) and keep this hart's numbering.
        self.pids = pids;
        // A badge is never reused within a boot either.
        self.objects.carry_badges(badges);
        // Sequence numbers go on across stages: a reply left over from the last stage can never wake this one's calls.
        self.calls = calls;
        self.wakes = wakes;
    }
}

/// Every field of Kernel, without `..`: adding one fails the build here until `init_at` writes it too.
#[allow(dead_code)]
fn fields_written(k: &Kernel) {
    let Kernel {
        procs: _,
        current: _,
        idle: _,
        ticks: _,
        handles: _,
        objects: _,
        ipc: _,
        pids: _,
        #[cfg(feature = "check")]
            sup: _,
        #[cfg(feature = "check")]
            harness: _,
        #[cfg(feature = "check")]
            deadline: _,
        reclaim: _,
        kernel_time: _,
        idle_time: _,
        idle_wakeups: _,
        wakes: _,
        reload: _,
        #[cfg(feature = "check")]
            stop: _,
        #[cfg(feature = "esp32p4")]
            ctl_out: _,
        #[cfg(feature = "check")]
            stage_cycles: _,
        preempts: _,
        calls: _,
        fwd: _,
    } = k;
}

/// Uninitialised in .bss (a const-initialised table would sit in .data, since the PCBs' None values are not all-zero
/// bytes): `init` writes both before anything else uses them.
static KERNELS: [Global<MaybeUninit<Kernel>>; HARTS] = [const { Global::new(MaybeUninit::uninit()) }; HARTS];

/// Write both harts' tables. Called once by kmain on core 0, before the first `this` / `of` and before core 1 starts.
pub fn init() {
    for (h, k) in KERNELS.iter().enumerate() {
        // SAFETY: called once at boot on core 0, before any reference into KERNELS exists and before core 1 runs; the
        // MaybeUninit's storage is valid for writes.
        unsafe { Kernel::init_at(k.get().as_mut_ptr(), h) };
    }
}
/// All zero, so in .bss: 1 KB per hart that the loaded image does not carry. Same ownership rules as KERNELS.
#[cfg(feature = "perf")]
static PERF: [Global<SwitchPerf>; HARTS] = [const {
    Global::new(SwitchPerf {
        switch: Samples::new(),
        pmp: Samples::new(),
        pmp_writes: 0,
        last_pmp: (0, 0),
        pending: false,
        marks: [0; 4],
        fault: Samples::new(),
    })
}; HARTS];

/// This hart's switch samples.
///
/// # Safety
/// As `this`, for PERF: no other live reference to this hart's instance.
#[cfg(feature = "perf")]
pub unsafe fn perf() -> &'static mut SwitchPerf {
    unsafe { PERF[hart()].get() }
}

/// Hart `h`'s switch samples, from another hart: after the OP_PROCS reply only (see `of`).
///
/// # Safety
/// As `of`.
#[cfg(all(feature = "esp32p4", feature = "check", feature = "perf"))]
pub unsafe fn perf_of(h: usize) -> &'static mut SwitchPerf {
    unsafe { PERF[h & 1].get() }
}

fn hart() -> usize {
    #[cfg(feature = "esp32p4")]
    return crate::smp::hartid() & 1;
    #[cfg(not(feature = "esp32p4"))]
    0
}

/// This hart's Kernel.
///
/// # Safety
/// As `Global::get`: no other live reference to this hart's Kernel; `init` has run.
pub unsafe fn this() -> &'static mut Kernel {
    unsafe {
        // SAFETY (init): kmain wrote both tables before any caller runs.
        KERNELS[hart()].get().assume_init_mut()
    }
}

/// Hart `h`'s Kernel's address, for the #623 hostile rows (address only, no reference into the table).
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "check-a")))]
pub fn table_addr(h: usize) -> usize {
    &KERNELS[h & 1] as *const _ as usize
}

/// Hart `h`'s Kernel, from another hart: the OP_PROCS hand-off only (see the module doc).
///
/// # Safety
/// Hart `h` must not use its Kernel meanwhile (core 1 waits in its mailbox loop), and no other reference to it exists.
#[cfg(feature = "esp32p4")]
pub unsafe fn of(h: usize) -> &'static mut Kernel {
    unsafe {
        // SAFETY (init): kmain wrote both tables before any caller runs.
        KERNELS[h & 1].get().assume_init_mut()
    }
}

/// End process `i`: it never runs again, its handles go (their generation moves on, so copies fail). With `k.reclaim`
/// its memory is zeroed and its PMP view dropped as well, so nothing of it is left for the next image in the slot.
pub fn end_proc(k: &mut Kernel, i: usize, why: End) {
    let p = &mut k.procs[i];
    p.state = State::Ended;
    p.end = Some(why);
    p.ended_tick = k.ticks;
    // A call in flight is forgotten: its late reply is stale and cannot wake the next process in this slot.
    k.calls.cancel(i);
    #[cfg(feature = "esp32p4")]
    crate::forward::note_forwards(k);
    // its waits, its handles (their generation moves on, so copies fail) and the objects they held; its callers wake
    crate::objects::ended(k, i);
    if k.procs[i].psram {
        // A PSRAM process always gives its view back: core 0's reaper frees and zeroes its blocks once this hart
        // published the drop (#664). Zeroing 128 KB here, in the trap with the tick masked, is not this hart's job.
        drop_view(k, i);
    } else if k.reclaim && Some(i) != k.idle {
        reclaim(&mut k.procs[i]);
        drop_view(k, i);
    }
}

/// Zero what the process held in its L2MEM slot. The kernel is in M mode, so the process's own view (still loaded
/// until the next switch) does not stand in the way. The idle process is never reclaimed: its "slot" is the kernel's U
/// stub page. Its view goes with `drop_view`.
fn reclaim(p: &mut Pcb) {
    let c0 = csr::mcycle() as u32;
    for (addr, len) in reclaim_ranges(&p.slot, p.image_len) {
        // SAFETY: the ranges lie inside this process's slot (reclaim_ranges, host-tested), which is NOLOAD L2MEM
        // reserved for apps; the process has ended and the kernel is the only one running on this hart, and no other
        // hart runs it.
        unsafe { core::ptr::write_bytes(addr as *mut u8, 0, len) };
    }
    p.reclaim_cycles = (csr::mcycle() as u32).wrapping_sub(c0);
}

pub fn on_trap(k: &mut Kernel, ctx: *mut Context, mcause: usize, mtval: usize) -> *mut Context {
    #[cfg(feature = "perf")]
    let mut marks = [0u32; 4];
    mark!(marks[0]);
    let cur = k.current;
    if !core::ptr::eq(ctx, &k.procs[cur].ctx) {
        kprintln!("trap: context does not belong to the current process");
        platform::exit(5);
    }
    // Charge the span that just ended (resume stamp to this trap's entry stamp) to the process that ran it.
    let entry = k.procs[cur].ctx.entry_cycle as u32;
    let spent = k.procs[cur].meter.charge(entry);
    k.kernel_time.resume(entry);
    // CLIC layout on the P4 (code = bits 11:0); a plain mcause decodes the same for every standard code.
    let cause = lichen_kcore::trap::decode(mcause as u32);
    let (irq, code) = (cause.interrupt, cause.code as usize);
    let mut switch = false;
    let mut tick = false;
    #[cfg(feature = "perf")]
    let mut faulted = false;
    if irq {
        if platform::is_timer_irq(code) {
            platform::timer_rearm();
            k.ticks += 1;
            apply_focus(k);
            // shares roll per tick (a window is far longer): one clock read, then each limited share
            let now = csr::mcycle64();
            k.procs.iter_mut().filter(|p| p.share.limited()).for_each(|p| p.share.roll(now));
            crate::objects::expire(k);
            let p = &mut k.procs[cur];
            p.ticks += 1;
            if Some(cur) != k.idle && over_budget(p.ticks, p.budget) {
                end_proc(k, cur, End::Budget);
            }
            switch = true;
            tick = true;
            mark!(marks[1]);
        } else {
            // Masked, or a level line (the P4 CLIC) would be taken again on every return and starve every process.
            kprintln!("trap: unexpected interrupt {code}, line masked");
            platform::mask_irq(code);
        }
    } else if code == 8 {
        k.procs[cur].ctx.pc += 4;
        k.procs[cur].syscalls += 1;
        switch = syscall::dispatch(k, cur);
    } else {
        let (pc, sp) = (k.procs[cur].ctx.pc, k.procs[cur].ctx.regs[2]);
        #[cfg(feature = "perf")]
        {
            faulted = true;
        }
        end_proc(k, cur, End::Fault { cause: code, tval: mtval, pc, frame: in_frame(code, mtval, sp) });
    }
    // After the trap's own outcome, so a fault or an exit keeps its cause; any trap can end a process that is over.
    // A caller that just blocked is checked too: its forwarding work was billed to it (`forward`).
    let spent = spent.max(k.procs[cur].meter.cycles());
    let p = &mut k.procs[cur];
    // the runaway watchdog (#708, `account::after_trap`): a process that waits starts its count again
    let (budget, ends) = after_trap(
        p.state.alive(),
        Some(cur) == k.idle,
        p.grant.origin,
        p.state == State::Blocked,
        spent,
        p.cycle_budget,
    );
    p.cycle_budget = budget;
    if ends {
        end_proc(k, cur, End::Budget);
    }
    account_share(k, cur);
    Sup::poll(k);
    // cancels and notices the IPC router is owed (#625); on the direct way they may wake processes now
    crate::ipc::flush(k);
    mark!(marks[2]);
    // A drop to publish or a new process in this slot (`reload`): through `schedule`, which reloads the PMP.
    if !switch && k.procs[cur].state == State::Ready && !k.reload && keep_running(k, cur) {
        return &mut k.procs[cur].ctx;
    }
    let next = schedule(k);
    #[cfg(feature = "perf")]
    if faulted {
        // SAFETY: this hart's samples; trap context, the only reference.
        unsafe { perf() }.fault.push((csr::mcycle() as u32).wrapping_sub(entry));
    }
    // A switch that ended a process zeroed its memory inside the trap: not a switch cost, so no sample.
    let ended = k.procs[cur].state == State::Ended;
    if tick && k.current != cur && !ended {
        k.preempts[cur][k.current] += 1;
        #[cfg(feature = "perf")]
        {
            mark!(marks[3]);
            // SAFETY: this hart's samples; trap context, the only reference.
            let p = unsafe { perf() };
            p.pending = true;
            p.marks = marks.map(|m| m.wrapping_sub(entry));
            p.pmp.push(p.last_pmp.0);
            p.pmp_writes = p.last_pmp.1;
        }
    }
    resume(k, k.current);
    next
}

/// Who has the keyboard focus, as a pid (the compositor's, written by core 0): None outside the product kernel.
fn focus_pid() -> Option<u32> {
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    let focus = crate::prod::dispsvc::focus();
    #[cfg(not(all(feature = "esp32p4", not(feature = "check"))))]
    let focus = None;
    focus
}

/// An app behind the focused one gets a reduced share (#880, `life_state::permille_for`): applied on the tick, so a focus
/// change takes effect within a millisecond with no message between the cores. What a process used in the window stays.
fn apply_focus(k: &mut Kernel) {
    let focus = focus_pid();
    let idle = k.idle;
    for (_, p) in k.procs.iter_mut().enumerate().filter(|(i, p)| Some(*i) != idle && p.state.alive()) {
        let l = p.grant.limits.cpu_permille;
        p.share.set_permille(permille_for(l, p.grant.origin, p.pid, focus));
    }
}

/// Everything billed to `cur`'s meter so far counts against its CPU share (#626), whoever billed it: the trap span, a
/// syscall's service time, a forwarded call. Only time another process wanted the CPU counts (`account::Share`).
fn account_share(k: &mut Kernel, cur: usize) {
    if !k.procs[cur].share.limited() {
        let total = k.procs[cur].meter.cycles();
        k.procs[cur].share.skip_to(total);
        return;
    }
    let contended = (0..MAX_PROCS).any(|i| i != cur && Some(i) != k.idle && k.procs[i].state == State::Ready);
    let total = k.procs[cur].meter.cycles();
    k.procs[cur].share.account(total, contended);
}

/// The trap returns to the same process: its service time is the process's (see `Meter::keep_running`), so the budget is
/// checked again; false when that ended it (the caller schedules another process).
fn keep_running(k: &mut Kernel, cur: usize) -> bool {
    let total = k.procs[cur].meter.keep_running(csr::mcycle() as u32);
    account_share(k, cur);
    if Some(cur) != k.idle && over_cycles(total, k.procs[cur].cycle_budget) {
        end_proc(k, cur, End::Budget);
        return false;
    }
    true
}

/// The kernel is done with this trap and hands the CPU to process `i`: the span since the trap entry is the kernel's,
/// the next one is the process's.
fn resume(k: &mut Kernel, i: usize) {
    let now = csr::mcycle() as u32;
    k.kernel_time.charge(now);
    k.procs[i].meter.resume(now);
    #[cfg(feature = "esp32p4")]
    crate::forward::resumed(k, i, now);
}

/// Load the current process's view (if the PMP does not hold it) and return its context: the first entry to U.
pub fn schedule_current(k: &mut Kernel) -> *mut Context {
    let i = k.current;
    load_view(k, i);
    k.procs[i].meter.resume(csr::mcycle() as u32);
    &mut k.procs[i].ctx
}

#[optimize(speed)]
fn load_view(k: &mut Kernel, i: usize) {
    let Some(v) = k.procs[i].view.as_ref() else {
        kprintln!("sched: process {i} has no PMP view: halting");
        platform::exit(4)
    };
    #[cfg(feature = "perf")]
    let c0 = csr::mcycle() as u32;
    let _writes = pmp::switch(v);
    k.reload = false;
    #[cfg(feature = "perf")]
    {
        let c = (csr::mcycle() as u32).wrapping_sub(c0);
        // SAFETY: this hart's samples; kernel context with MIE clear, the only reference.
        unsafe { perf() }.last_pmp = (c, _writes);
    }
}

/// Pick the next process (round robin, idle last) and load its PMP view. Only a change of process reloads the PMP.
/// With nothing Ready the supervisor decides: prod waits for a process to become Ready, a check build ends the run.
#[optimize(speed)]
pub fn schedule(k: &mut Kernel) -> *mut Context {
    let i = loop {
        let idle = k.idle.filter(|&i| k.procs[i].state == State::Ready);
        let ready = |i: usize| k.procs[i].state == State::Ready;
        let over = |i: usize| Some(i) != k.idle && k.procs[i].share.over();
        let focus = focus_pid();
        let focused = |i: usize| focus.is_some_and(|f| k.procs[i].pid == f);
        if let Some(i) = pick_shared(MAX_PROCS, k.current, idle, ready, over, focused) {
            break i;
        }
        Sup::nothing_runnable(k);
    };
    // gfx's framebuffer window follows the display service's flip state (#790): applied here, when gfx is next run
    #[cfg(all(
        feature = "esp32p4",
        not(feature = "check"),
        not(feature = "compositor-bench"),
        not(feature = "gfx-bench")
    ))]
    // (it relies on every forwarded call parking its caller and resuming it through here: prod answers IPC only through
    // the mailbox; a path that answered inside the trap would skip this, rev-790 L3)
    {
        let pid = k.procs[i].pid;
        if let Some(v) = k.procs[i].view.as_mut() {
            crate::prod::dispsvc::sync_view(pid, v);
        }
    }
    if i != k.current || k.reload || !k.procs[i].view.as_ref().is_some_and(pmp::holds) {
        load_view(k, i);
    }
    k.current = i;
    &mut k.procs[i].ctx
}

/// Hand core 0 an OP_END for every process that ended since the last call; one the full mailbox refused is tried again
/// at the next trap. True once every ended process is reported. Core 1's trap path only (prod and the lifecycle stage).
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
pub fn report_ends(k: &mut Kernel) -> bool {
    let mut all = true;
    for (i, p) in k.procs.iter_mut().enumerate() {
        if p.state != State::Ended || p.end_reported {
            continue;
        }
        let Some(end) = p.end else { continue };
        let m = crate::smp::Msg {
            op: crate::smp::OP_END,
            seq: 0,
            a: lichen_kcore::sched::end_encode(i, end, p.ended_tick),
        };
        // SAFETY: core 1's trap path; its mailbox loop holds no borrow meanwhile (it waits in the stage or never runs).
        if unsafe { crate::smp::c1() }.send(m).is_ok() {
            p.end_reported = true;
        } else {
            all = false;
        }
    }
    all
}

/// Nothing is Ready: sleep in `wfi` inside the trap (MIE is clear; the pending tick line or core 0's doorbell, #659
/// phase 2e, wakes it), count the ticks and
/// run the supervisor's `each` (control requests, replies, end reports) until a process is Ready. Every view dropped
/// meanwhile is published at once (`pmp::ack_drops`, review-664 F3): no switch may come for a while, and core 0's
/// reaper waits for it. The wait is idle time, not the kernel's (review-659 L3): each wfi is metered on its own (at
/// most one tick), so no span gets near the u32 wrap of mcycle's low word.
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
pub fn wait_ready(k: &mut Kernel, mut each: impl FnMut(&mut Kernel)) {
    use crate::platform::hw;
    let line = lichen_kcore::trap::IRQ_MTIMER as usize;
    k.kernel_time.charge(csr::mcycle() as u32);
    pmp::ack_drops();
    while !k.procs.iter().any(|p| p.state == State::Ready) {
        k.idle_time.resume(csr::mcycle() as u32);
        crate::smp::idle_wfi();
        k.idle_time.charge(csr::mcycle() as u32);
        k.idle_wakeups = k.idle_wakeups.wrapping_add(1);
        // Only a pending tick rearms (and beats, `health`): a doorbell wake leaves the tick and the heartbeat alone.
        let tick = hw::clic::line(line)[0] & 1 != 0;
        if tick {
            platform::timer_rearm();
            k.ticks += 1;
            // a process blocked on a timer or a timeout wakes here when nothing else runs (#625)
            crate::objects::expire(k);
        }
        // The doorbell is cleared before `each` reads the queues (`lichen_kcore::ipi::take`).
        crate::smp::idle_woke(k, tick);
        each(k);
        crate::ipc::flush(k);
        pmp::ack_drops();
    }
    // ack_drops loaded a view that grants nothing: the process that is Ready now gets its own (`schedule`).
    k.reload = true;
    k.kernel_time.resume(csr::mcycle() as u32);
}
