//! The process manager (#659): the apps prod starts at boot, their start into core 1's table, core 0's side of their
//! lifecycle (ends, reaps, control replies), and core 1's side, which runs them for good under `ProdSup`. The
//! mechanics are shared with the check-b lifecycle stage: `reaper` (core 0), `loader::control` and `sched` (core 1);
//! this file holds prod's app table and policy.
use super::stop;
use crate::platform::{self, hw};
#[cfg(feature = "test-apps")]
use crate::reaper::ROGUE;
use crate::reaper::{self, Event, IMAGES, PLACED};
use crate::sched::{self, Kernel, State, Supervise};
use crate::smp::{self, Link};
use crate::{csr, kprintln, trap};
use lichen_kcore::sched::End;

/// apps/worker's a0: a forwarded WRITE every this many rounds, so each app shows on the console that it is alive.
/// 1 << 19 was one line about every 3.5 s with two apps at CPU 360 (980d5990); with nine sharing core 1, each prints
/// about every 15 s.
#[cfg(feature = "test-apps")]
const PING_EVERY: usize = 1 << 19;
/// The apps by place = process index (name, a0), all from PSRAM (#659 W2 A): eight workers that run for good and the
/// rogue in its PING mode, which makes 100 forwarded one-byte WRITEs and a newline, exits 0 and is reaped. Only the
/// `test-apps` images (health-bench, gfx-bench) have them; prod's table is empty (#711: the flash holds the OS and
/// core apps only, and none exist yet), so core 1 idles.
#[cfg(feature = "test-apps")]
pub(super) static APPS: [(&str, usize); PLACED] = [
    ("worker0", PING_EVERY),
    ("worker1", PING_EVERY),
    ("worker2", PING_EVERY),
    ("worker3", PING_EVERY),
    ("worker4", PING_EVERY),
    ("worker5", PING_EVERY),
    ("worker6", PING_EVERY),
    ("worker7", PING_EVERY),
    ("rogue", lichen_abi::rogue::PING),
];
#[cfg(not(feature = "test-apps"))]
pub(super) static APPS: [(&str, usize); PLACED] = [];
#[cfg(feature = "test-apps")]
const _: () = assert!(ROGUE == PLACED - 1);
// The console's room per reply (`procdiag::reply_room`) counts names of at most APP_NAME_MAX bytes.
const _: () = {
    let mut i = 0;
    while i < APPS.len() {
        assert!(APPS[i].0.len() <= lichen_kcore::console::APP_NAME_MAX);
        i += 1;
    }
};

/// Core 0 fills core 1's table from PSRAM (core 1 waits in its mailbox loop and does not touch it until OP_PROCS).
/// Returns the number of apps started; a refused image stops the kernel.
pub(super) fn load_apps() -> usize {
    // Core 1 fetches and reads the apps in PSRAM: it must run on the kernel's PMA table (smp `kmain1`, review-662a).
    if smp::core1_pma() != smp::PMA_OK {
        kprintln!("kernel: core 1's PMA status {}", smp::core1_pma());
        stop("core 1 is not on the kernel's PMA table", 4);
    }
    // SAFETY: core 1 does not use its Kernel before OP_PROCS; this is the only reference to it.
    let k = unsafe { sched::of(1) };
    // An ended L2MEM process would give its slot back at once; PSRAM processes always give their view back.
    k.reclaim = true;
    for (i, (name, a0)) in APPS.iter().enumerate() {
        if let Err(e) = reaper::start_boot(k, i, name, IMAGES[i], [*a0, 0, 0, 0]) {
            kprintln!("kernel: app {name} refused: {e:?}");
            stop("an app image was refused", 2);
        }
    }
    super::svc::boot(k);
    k.current = 0;
    crate::diag::set_apps(&APPS);
    let m = reaper::mem();
    kprintln!("kernel: {} apps in PSRAM, {} KB in {} blocks", APPS.len(), m.bytes / 1024, m.blocks);
    APPS.len()
}

/// Core 0, from `serve`: core 1 reported process `i`'s end (already printed). Its place goes to the reaper.
pub(super) fn ended(i: usize, end: End) {
    crate::diag::on_end(i, end);
    super::system::note_end(&end);
    reaper::ended(i, end);
    gone(i, end);
}

/// An end (or a refused start) of process `i`: a launch-only app's goes to the proc service, anything else to the
/// supervisor.
fn gone(i: usize, end: End) {
    // first of all: the kernel reads no memory of an ended audio process (#874). Its place is freed later, by the reaper.
    super::blk::process_ended(i);
    // a question the process had asked ends with it (the place may be another app's next, #864)
    super::pkginstall::process_ended(i);
    if super::plaunch::owns(i) {
        super::plaunch::ended(i, end);
    } else {
        super::svc::on_end(i);
        // what it launched ends with it (#841): a restarted Home is a new pid and could not name its predecessor's children
        super::plaunch::parent_ended(i);
    }
}

/// Core 0, every round of `serve`: the control replies, then the reaps that can go through now, then the console's
/// process request (`diag::drive`: `ps`, `run`, `kill`).
pub(super) fn poll(l: &mut Link) {
    while let Some(m) = l.ctl_recv() {
        match reaper::on_reply(m) {
            Event::Started(i, false) => {
                kprintln!("kernel: app {} refused by core 1 (slot busy)", name(i));
                gone(i, End::Killed);
            }
            Event::Service(i, ep, pid) => super::svc::on_service(l, i, ep, pid),
            // a core app's start reply (#787): it has no endpoint, so it is not a `Service`
            Event::Started(i, true) => super::svc::on_started(i),
            // a system core app's start reply carries its pid (#841): a launch-only app's answers its SPAWN
            Event::Core(i, pid) if super::plaunch::owns(i) => super::plaunch::started(i, pid),
            Event::Core(i, _) => super::svc::on_started(i),
            Event::Unknown(m) => kprintln!("kernel: control reply {:#x} matches no request", m.op),
            Event::Snap(s) => crate::diag::on_snap(s, m.seq),
            // OP_KILL's answer: a process that was not alive any more has its end report on its way.
            Event::Kill(..) => {}
        }
    }
    let freed = reaper::poll();
    if freed != 0 {
        let m = reaper::mem();
        for i in (0..PLACED).filter(|i| freed & 1 << i != 0) {
            kprintln!("kernel: app {} reaped, PSRAM in use {} KB in {} blocks", name(i), m.bytes / 1024, m.blocks);
        }
        super::plaunch::reaped(freed, m.bytes / 1024, m.blocks);
    }
    crate::diag::drive(l);
    super::svc::poll(l);
    // The service-kill dev command (#797, `svc-kill` images only): a posted kill goes out with this round's link.
    #[cfg(feature = "svc-kill")]
    crate::svckill::drive(l);
}

fn name(i: usize) -> &'static str {
    APPS.get(i).map_or_else(|| super::plaunch::name(i), |a| a.0)
}

/// Core 1 on OP_PROCS: run the table core 0 loaded, for good. Its trap path from here on is the task vector
/// (trap.S); it never comes back to the mailbox loop (prod has no `task_leave`).
pub fn core1_run() -> ! {
    // A raised CLIC level (mintstatus.mil) or a nonzero mcause.mpil would mask the tick for good: refuse.
    if hw::trap::mintstatus() != 0 || (hw::trap::mcause() >> 16) & 0xFF != 0 {
        stop("core 1 entered its processes at a raised interrupt level", 5);
    }
    smp::uninhibit_mcycle();
    let ctx = {
        // SAFETY: core 0 handed this table over with OP_PROCS; from then on it only talks to core 1 through the mailbox
        // and control queues (an OP_START is installed by core 1's `loader::control`), never through the table. This is
        // the only reference on this hart, and it ends before task_run, whose traps take their own (also across the
        // `wait_ready` idle loop below, whose `ProdSup::poll` calls work on this same `k`).
        let k = unsafe { sched::this() };
        // mscratch = 0 before the vector: MIE is clear here, so nothing traps in between.
        csr::clear_mscratch();
        csr::set_mtvec(trap::task_trap_entry as *const () as usize | platform::MTVEC_MODE);
        platform::timer_init();
        // No app (prod since #711): core 1 idles in `wait_ready` on its tick, beating, and serves core 0's control
        // requests; it leaves the loop only when a process is Ready (an OP_START), which then runs first.
        if !k.procs.iter().any(|p| p.state == State::Ready) {
            sched::wait_ready(k, <ProdSup as Supervise>::poll);
        }
        if k.procs[k.current].state != State::Ready
            && let Some(i) = k.procs.iter().position(|p| p.state == State::Ready)
        {
            k.current = i;
        }
        let ctx = sched::schedule_current(k);
        csr::mstatus_return_to_user();
        trap::check_return(k, ctx);
        // The hardware holds what the shadow says, all 16 entries, before the first entry to U (review-617).
        if !crate::pmp::shadow_matches() {
            stop("core 1's PMP does not hold its shadow", 4);
        }
        ctx
    };
    // Code core 0 loaded since this hart last ran must be fetched fresh: fence.i on the fetching hart.
    // SAFETY: fence.i only orders this hart's instruction fetch after earlier stores.
    unsafe { core::arch::asm!(".option push", ".option arch, +zifencei", "fence.i", ".option pop") };
    // SAFETY: ctx is the context of the process `schedule_current` picked (the table's current one, or the first one
    // that became Ready while idle): MPP = U, its view loaded and checked, the vector and the tick are this hart's. Nothing calls task_leave in prod, so this does not return.
    unsafe { trap::task_run(ctx) };
    stop("core 1 left its processes", 5)
}

/// prod's supervisor: the process manager on core 1.
pub struct ProdSup;
impl Supervise for ProdSup {
    fn poll(k: &mut Kernel) {
        // Core 0's control requests (start, kill, snapshot), then the replies to forwarded calls, which wake their
        // callers (they run at their next turn), then the end reports.
        crate::loader::control(k);
        crate::forward::drain(k);
        sched::report_ends(k);
        if smp::core0_stopped() {
            // Nobody serves the console or the calls any more: stop here too rather than run blind.
            stop("core 0 stopped", 5);
        }
    }
    /// Every app is blocked on a forwarded call or ended, or none is left: core 1 sleeps in `wfi` inside the trap and
    /// takes the replies and core 0's requests until an app is Ready (`sched::wait_ready`). No app left is a state
    /// like any other: core 0 may start one (OP_START).
    fn nothing_runnable(k: &mut Kernel) {
        sched::wait_ready(k, Self::poll);
    }
    /// Only core 1 runs processes in prod, and its console is core 0's service. A process on core 0 (phase 2) would
    /// forward to itself and wait for good (review-659 L5).
    fn forwards(_k: &Kernel) -> bool {
        smp::hartid() == 1
    }
}
