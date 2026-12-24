//! The core 0 console commands (#660) on UART0, one `key=value` reply per command (the grammar is
//! `lichen_kcore::console`). Prod only: its `mod` line in main.rs is in both esp32p4 profiles, so the file gates itself.
//!
//! Core 0's `serve` loop calls `poll` once per pass (every tick at most a millisecond late). `poll` takes at most
//! `RX_BURST` bytes from the RX FIFO, never waits, and is never called from a trap. State is read by copy on core 0
//! (the RWDT registers, the service totals, the BootInfo copy, the PSRAM books), so nothing a running app does is held
//! up or raced.
//!
//! - **At once:** `ver boot up clk wdt ipc help` (`ipc` with both cores' idle counters, `smp::IDLE`), `mem` (core 0's PSRAM books, per pool and per process) and `faults`
//!   (the last `FAULTS` app faults, booked by the process manager from core 1's end reports).
//! - **Through the process manager** (#660 W3 D): `ps`, `run`, `kill` need core 1 (OP_SNAP, OP_START, OP_KILL), and only
//!   the process manager holds the control link. `poll` posts the request; `drive`, called from the process manager's
//!   round, carries it out and answers. One request is in flight at a time; any other line meanwhile gets
//!   `err reason=busy`. A request nobody takes within `UNTAKEN_ROUNDS` gets `err reason=no_procmgr`, so the host always
//!   sees a terminator.
//!
//! Pids are places + 1 (`procdiag::pid_of`): pid 0 is the kernel.
#![cfg(all(feature = "esp32p4", not(feature = "check")))]

use crate::global::Global;
use crate::platform::hw;
use crate::prod::BUILD_ID;
use crate::reaper::{self, StartError};
use crate::sched::MAX_PROCS;
use crate::smp::Link;
use crate::{kprintln, psram};
use lichen_kcore::console::{
    self as con, Action, BootInfo as BootView, ClockInfo, Command, EccInfo, FaultRecord, IpcInfo, PoolInfo, ProcInfo,
    ProcState, Snapshot, VersionInfo, WdtInfo,
};
use lichen_kcore::life::{LifeError, Snap};
use lichen_kcore::procdiag::{self as pd, FaultLog, Step};
use lichen_kcore::sched::End;

/// RX bytes taken per `poll`: bounds the time spent here when the host streams.
#[cfg(not(any(feature = "c6-dev", feature = "sys-dev", feature = "svc-kill", feature = "c6-link-bench")))]
const RX_BURST: usize = 64;
/// Production clocks (prod::boot: CPU 360 MHz, PSRAM 120 MHz).
const CPU_HZ: u32 = 360_000_000;
const PSRAM_HZ: u32 = 120_000_000;
/// Fault records `faults` keeps (the bench reads the newest one, review-661 M2).
const FAULTS: usize = 8;
/// Service rounds a posted request waits for the process manager before it is refused (it takes one every round).
const UNTAKEN_ROUNDS: u32 = 4;
/// Service rounds `ps` may take: one snapshot per process, each answered at core 1's next trap (1 ms tick).
const GATHER_ROUNDS: u32 = 200;
/// Room for the `err reason=busy` line alone (`\r\n` included).
const BUSY_ROOM: usize = 24;
/// Room for any `err reason=<token>` reply.
const ERR_ROOM: usize = 40;
const _: () = assert!("err reason=\r\n".len() + con::NO_COLD_CODE.len() <= ERR_ROOM);
const _: () = assert!(pd::reply_room(&Command::Ps, MAX_PROCS, 0, 0) <= 2048);
const _: () = assert!(pd::reply_room(&Command::Mem, MAX_PROCS, 1, 0) <= 2048);
const _: () = assert!(pd::reply_room(&Command::Faults, 0, 0, FAULTS) <= 2048);

struct Desk {
    /// The request in flight (`procdiag::Desk`: posting, aging, the `ps` gather; host-tested).
    req: pd::Desk<MAX_PROCS>,
    faults: FaultLog<FAULTS>,
    /// The process manager's apps by place: (name, a0).
    apps: &'static [(&'static str, usize)],
    /// The most PSRAM app memory held at any start (blocks are only taken by a start).
    peak: usize,
}

#[cfg(not(any(feature = "c6-dev", feature = "sys-dev", feature = "svc-kill", feature = "c6-link-bench")))]
static RX: Global<con::Rx> = Global::new(con::Rx::new());
static DESK: Global<Desk> = Global::new(Desk {
    req: pd::Desk::new(UNTAKEN_ROUNDS, GATHER_ROUNDS),
    faults: FaultLog::new(),
    apps: &[],
    peak: 0,
});

/// Core 0's console desk. Every caller is core 0's service loop outside a trap (`poll`, and the process manager's
/// round); no caller keeps the reference across a call into this file.
fn desk() -> &'static mut Desk {
    // SAFETY: see above: one thread of control, and each borrow ends before the next `desk()`.
    unsafe { DESK.get() }
}

/// Poll the console: assemble received bytes into lines and answer each complete one. Core 0, outside a trap.
pub fn poll() {
    age_posted();
    // The c6 dev image (#720) reads UART0 itself (this console's parser knows no c6 verb, and prod's must not) and
    // hands every line that is not a c6 command to `line`.
    #[cfg(any(feature = "c6-dev", feature = "c6-link-bench"))]
    crate::c6::console_poll();
    // The settings dev image (#757) does the same for its `setting` lines.
    #[cfg(feature = "sys-dev")]
    crate::sysdev::console_poll();
    // The service-kill dev image (#797) does the same for its `svckill` lines.
    #[cfg(feature = "svc-kill")]
    crate::svckill::console_poll();
    #[cfg(not(any(feature = "c6-dev", feature = "sys-dev", feature = "svc-kill", feature = "c6-link-bench")))]
    {
        // SAFETY: core 0's service loop is the only caller; the reference ends with this call and no reply path
        // re-enters.
        let rx = unsafe { RX.get() };
        rx.poll(RX_BURST, MAX_PROCS as u8, hw::uart::get_byte, act);
    }
}

/// A line (or a dropped line's reason) from the c6 (#720) or settings (#757) dev console, answered as `Rx::poll` would.
#[cfg(any(feature = "c6-dev", feature = "sys-dev", feature = "svc-kill", feature = "c6-link-bench"))]
pub fn line(l: Result<&str, &'static str>) {
    act(match l.map(|l| con::parse(l, MAX_PROCS as u8)) {
        Ok(Ok(c)) => Action::Do(c),
        Ok(Err(e)) => Action::Reject(e.reason()),
        Err(r) => Action::Reject(r),
    });
}

fn age_posted() {
    if let Some(reason) = desk().req.age() {
        late_error(reason);
    }
}

/// Whether `need` bytes of console room are free; if not, says `busy` when even that fits (else the request is
/// dropped and the host retries).
fn room(need: usize) -> bool {
    let free = crate::platform::console_free();
    if free < need {
        if free >= BUSY_ROOM {
            reply_error("busy");
        }
        return false;
    }
    true
}

// The console's command dispatch is cold code (#842), like the reply builder: a word typed by a person.
crate::kcold_fn!(5, __kcold_entry_5, act_cold(a: *const Action) -> () {
    // SAFETY: `act` hands over ownership of a live `Action` through this pointer and forgets it; it is read once.
    unsafe { act_body(core::ptr::read(a)) }
});

fn act(a: Action) {
    let a = core::mem::ManuallyDrop::new(a);
    // NotReady (no blob): the word is not acted on; its action is dropped, which owns nothing.
    if act_cold(&*a).is_err() {
        no_cold_code();
    }
}

/// A word came in and the code that answers it is not installed (a refused install, a RAM load). Resident, like every
/// late error: without it such a boot looks like a dead console (#856).
pub fn no_cold_code() {
    late_error(con::NO_COLD_CODE);
}

fn act_body(a: Action) {
    let cmd = match a {
        Action::Reject(r) => {
            if room(ERR_ROOM) {
                reply_error(r);
            }
            return;
        }
        Action::Do(c) => c,
    };
    if desk().req.busy() {
        if room(BUSY_ROOM) {
            reply_error("busy");
        }
        return;
    }
    let apps = desk().apps;
    match cmd {
        Command::Run(a) if pd::place_named(a.as_str(), apps).is_none() => {
            if room(ERR_ROOM) {
                reply_error("unknown_app");
            }
        }
        Command::Kill(p) if pd::place_of(p, apps.len()).is_none() => {
            if room(ERR_ROOM) {
                reply_error("no_process");
            }
        }
        Command::Ps | Command::Run(_) | Command::Kill(_) => {
            if let Err(reason) = desk().req.post(cmd)
                && room(ERR_ROOM)
            {
                reply_error(reason);
            }
        }
        Command::Mem => reply_mem(),
        Command::Faults => reply_faults(),
        _ => {
            // `ipc` carries the two `idle` lines too: its own room (`reply_room`), the others the single-line one.
            if room(pd::reply_room(&cmd, 0, 0, 0)) {
                reply(&cmd, &[], &[], &[]);
            }
        }
    }
}

/// The process manager's apps by place (name, a0), once they are loaded. Core 0, at boot.
pub fn set_apps(apps: &'static [(&'static str, usize)]) {
    desk().apps = apps;
    note_mem();
}

/// Book the PSRAM in use for `mem`'s peak; called after every start (the only time blocks are taken).
fn note_mem() {
    let used = reaper::mem().bytes;
    let d = desk();
    d.peak = d.peak.max(used);
}

/// The process manager booked core 1's end report of place `i`: a fault goes into `faults`. `cycle` is core 0's time
/// at the booking in CPU cycles (the timebase at `CPU_HZ`); core 1's end carries ticks only.
pub fn on_end(i: usize, end: End) {
    if let End::Fault { cause, tval, pc, .. } = end {
        let cycle = crate::timebase::now_us() * (CPU_HZ / 1_000_000) as u64;
        desk().faults.push(FaultRecord {
            pid: pd::pid_of(i),
            cause: cause as u32,
            pc: pc as u32,
            tval: tval as u32,
            cycle,
        });
    }
}

/// Core 1's OP_SNAP reply with sequence number `seq`: `ps`'s gather takes it if it is the reply to its request.
pub fn on_snap(s: Snap, seq: u32) {
    desk().req.on_snap(s, seq);
}

/// The process manager's round (core 0's service loop, outside a trap): carry out the request `poll` posted, or
/// carry `ps`'s gather one step on. At most one control message is sent per round.
pub fn drive(l: &mut Link) {
    match desk().req.step() {
        Step::Idle | Step::Wait => {}
        Step::Take(cmd) => take(l, cmd),
        Step::Ask(i) => {
            let seq = reaper::snap(l, i);
            desk().req.sent(seq);
        }
        Step::Done => reply_ps(),
        Step::Fail(reason) => late_error(reason),
    }
}

fn take(l: &mut Link, cmd: Command) {
    let apps = desk().apps;
    match cmd {
        Command::Ps => {
            let want = (0..apps.len()).filter(|&i| psram::usage(i) > 0).fold(0u32, |m, i| m | 1 << i);
            desk().req.begin_gather(want);
        }
        Command::Run(a) => {
            let Some(i) = pd::place_named(a.as_str(), apps) else { return late_error("unknown_app") };
            let (name, a0) = apps[i];
            match reaper::start(l, i, name, reaper::IMAGES[i], [a0, 0, 0, 0]) {
                Ok(()) => {
                    note_mem();
                    late_reply(&cmd);
                }
                Err(StartError::Life(LifeError::Phase(_))) => late_error("running"),
                // the heap block waits for the scrub: try again in a moment (never a busy-wait on core 0)
                Err(StartError::Alloc(lichen_kcore::palloc::Error::Dirty)) => late_error("busy_retry"),
                Err(e) => {
                    late_error("start_failed");
                    // After the terminator, so the reply window holds key=value lines only (review-660c L4).
                    kprintln!("diag: run {name} refused: {e:?}");
                }
            }
        }
        Command::Kill(p) => match pd::place_of(p, apps.len()).map(|i| reaper::kill(l, i)) {
            // Ok(false): a kill is already on its way; the request is the same.
            Some(Ok(_)) => late_reply(&cmd),
            Some(Err(StartError::Life(LifeError::Phase(_)))) => late_error("not_running"),
            Some(Err(_)) => late_error("kill_failed"),
            None => late_error("no_process"),
        },
        _ => {}
    }
}

fn reply_ps() {
    let d = desk();
    let (apps, g) = (d.apps, d.req.gather());
    let mut rows = [EMPTY; MAX_PROCS];
    let mut n = 0;
    for (i, (name, _)) in apps.iter().enumerate() {
        if let Some(s) = g.snap(i) {
            let used = psram::usage(i) as u32;
            rows[n] =
                ProcInfo { pid: pd::pid_of(i), name, state: pd::snap_state(&s), cycles: s.cycles, mem_used: used };
            n += 1;
        }
    }
    if room(pd::reply_room(&Command::Ps, n, 0, 0)) {
        reply(&Command::Ps, &[], &rows[..n], &[]);
    }
}

const EMPTY: ProcInfo<'static> = ProcInfo { pid: 0, name: "", state: ProcState::Ready, cycles: 0, mem_used: 0 };

/// `mem`: one pool (the PSRAM app arenas) and every place that holds PSRAM (a live or a not yet reaped process).
fn reply_mem() {
    let apps = desk().apps;
    let mut rows = [EMPTY; MAX_PROCS];
    let mut n = 0;
    for (i, (name, _)) in apps.iter().enumerate() {
        let used = psram::usage(i);
        if used > 0 {
            rows[n] = ProcInfo { pid: pd::pid_of(i), name, mem_used: used as u32, ..EMPTY };
            n += 1;
        }
    }
    let used = reaper::mem().bytes;
    let peak = desk().peak.max(used);
    let total = psram::EXEC_ARENA.1 + psram::DATA_ARENA.1;
    let pools = [PoolInfo { name: "psram", total: total as u32, used: used as u32, peak: peak as u32 }];
    if room(pd::reply_room(&Command::Mem, n, pools.len(), 0)) {
        reply(&Command::Mem, &pools, &rows[..n], &[]);
    }
}

fn reply_faults() {
    let mut out = [FaultRecord { pid: 0, cause: 0, pc: 0, tval: 0, cycle: 0 }; FAULTS];
    let n = desk().faults.newest_first(&mut out);
    if room(pd::reply_room(&Command::Faults, 0, 0, n)) {
        reply(&Command::Faults, &[], &[], &out[..n]);
    }
}

/// A reply the process manager's round sends, checked for room now (the console may have filled meanwhile).
fn late_reply(cmd: &Command) {
    if room(pd::SIMPLE_ROOM) {
        reply(cmd, &[], &[], &[]);
    }
}
fn late_error(reason: &str) {
    if room(ERR_ROOM) {
        reply_error(reason);
    }
}

fn reply_error(reason: &str) {
    let _ = con::render_error(&mut crate::console::Raw, reason);
}

// The console's reply builder (the snapshot of versions, boot, pools, counters, watchdog and its rendering) is cold
// code (#842): a console word, never on a trap or service path. Without the blob no word gets this far (`act`).
crate::kcold_fn!(4, __kcold_entry_4, reply_cold(cmd: *const Command, pools: *const PoolInfo, np: usize, procs: *const ProcInfo, nr: usize, faults: *const FaultRecord, nf: usize) -> () {
    // SAFETY: `reply` passes its own live slices (a pointer and the length of each), valid for this call.
    unsafe {
        reply_body(
            &*cmd,
            core::slice::from_raw_parts(pools, np),
            core::slice::from_raw_parts(procs, nr),
            core::slice::from_raw_parts(faults, nf),
        )
    }
});

fn reply(cmd: &Command, pools: &[PoolInfo], procs: &[ProcInfo], faults: &[FaultRecord]) {
    let _ = reply_cold(cmd, pools.as_ptr(), pools.len(), procs.as_ptr(), procs.len(), faults.as_ptr(), faults.len());
}

fn reply_body(cmd: &Command, pools: &[PoolInfo], procs: &[ProcInfo], faults: &[FaultRecord]) {
    let mut hex = [0u8; 8];
    let stage = con::hex_u32(crate::bootstate::booted().map_or(0, |i| i.stage_build), &mut hex);
    let booted = crate::bootstate::booted();
    let mut rbuf = [0u8; 13];
    let reset = booted.map_or("none", |i| con::reset_name(i.reset_reason[0], &mut rbuf));
    let t = crate::services::totals();
    let wd = crate::health::feed_stats();
    let snap = Snapshot {
        version: VersionInfo {
            kernel: "lichen-v3",
            stage: if booted.is_some() { stage } else { "-" },
            build: BUILD_ID,
        },
        // No BootInfo under load-ram: slot 0, count 0, reset "none".
        boot: BootView {
            slot: booted.map_or(0, |i| i.slot),
            reset,
            count: booted.map_or(0, |i| i.attempts as u32),
            degraded: crate::health::degraded().map(|d| d.token()),
        },
        uptime_ms: crate::timebase::now_us() / 1000,
        clock: ClockInfo { cpu_hz: CPU_HZ, psram_hz: PSRAM_HZ },
        #[cfg(not(feature = "check"))]
        heat: crate::prod::temp::seen(),
        #[cfg(feature = "check")]
        heat: Default::default(),
        pools,
        procs,
        // Forwarded syscalls only: core 1 serves its own without core 0.
        ipc: IpcInfo { sent: t.sent, recv: t.recv, dropped: t.dropped, syscalls: t.recv },
        // Each core's idle counters as it published them (#659 phase 2e, review-659-2e M1): plain loads, no wait.
        idle: [crate::smp::IDLE[0].read(), crate::smp::IDLE[1].read()],
        faults,
        wdt: WdtInfo {
            enabled: wd.armed && hw::rwdt::enabled(),
            timeout_ms: wd.timeout_ms.min(u32::MAX as u64) as u32,
            feeds: wd.feeds,
            since_feed_ms: wd.since_feed_ms.unwrap_or(0).min(u32::MAX as u64) as u32,
        },
        ecc: {
            let (errors, addr, bit) = psram::ecc();
            EccInfo { errors, addr, bit }
        },
    };
    let _ = con::render_or_truncated(cmd, &snap, &mut crate::console::Raw);
}
