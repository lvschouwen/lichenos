//! The process side of the diagnostic console (#660 W3 D): `ps`, `mem`, `faults`, `run`, `kill`. Pure logic: the pid
//! mapping, the fault ring, the snapshot gather that `ps` runs across core 0's service rounds, the process state a
//! snapshot shows, and the console room each reply needs. The kernel (diag.rs) glues it to the reaper and the link.
use crate::console::{Command, FaultRecord, ProcState, APP_NAME_MAX};
use crate::life::{Snap, SNAP_BLOCKED, SNAP_ENDED, SNAP_FREE, SNAP_READY};

/// Console pid of process place `i`: pid 0 is the kernel (`console::parse` never accepts it), places count from 1.
pub const fn pid_of(place: usize) -> u8 {
    (place + 1) as u8
}
/// The place of console pid `pid`, if it names one of `places`.
pub fn place_of(pid: u8, places: usize) -> Option<usize> {
    let i = (pid as usize).checked_sub(1)?;
    (i < places).then_some(i)
}

/// The place `run <app>` starts: the image linked under that name (one place per image, no relocation).
pub fn place_named(name: &str, apps: &[(&str, usize)]) -> Option<usize> {
    apps.iter().position(|(n, _)| *n == name)
}

/// What `ps` shows for a process core 1 reported. Core 1 snapshots in its trap path, so no process is caught running
/// (`run` is never shown). FREE: core 0 placed it, core 1 has not installed it yet (OP_START in flight), so it is about
/// to be ready. ENDED: its end report or its reap is still on its way.
pub fn snap_state(s: &Snap) -> ProcState {
    match s.state {
        SNAP_BLOCKED => ProcState::Blocked,
        SNAP_ENDED => ProcState::Zombie,
        SNAP_READY | SNAP_FREE => ProcState::Ready,
        _ => ProcState::Zombie,
    }
}

/// The last `N` fault records, newest first.
pub struct FaultLog<const N: usize> {
    ring: [FaultRecord; N],
    /// Records ever pushed (the next one goes to `total % N`).
    total: u32,
}
impl<const N: usize> FaultLog<N> {
    pub const fn new() -> Self {
        Self { ring: [FaultRecord { pid: 0, cause: 0, pc: 0, tval: 0, cycle: 0 }; N], total: 0 }
    }
    pub fn push(&mut self, f: FaultRecord) {
        if N == 0 {
            return;
        }
        self.ring[self.total as usize % N] = f;
        self.total = self.total.wrapping_add(1);
    }
    /// Records held (at most `N`).
    pub fn len(&self) -> usize {
        (self.total as usize).min(N)
    }
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
    /// Copy the held records into `out`, newest first; returns how many.
    pub fn newest_first(&self, out: &mut [FaultRecord; N]) -> usize {
        let n = self.len();
        for (k, o) in out.iter_mut().take(n).enumerate() {
            let at = (self.total as usize + N - 1 - k) % N;
            *o = self.ring[at];
        }
        n
    }
}
impl<const N: usize> Default for FaultLog<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Where a snapshot gather stands after a service round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gather {
    Pending,
    Done,
    Timeout,
}

/// `ps`'s snapshot gather: one OP_SNAP outstanding at a time (core 1's control queue holds 4, and a full one stops
/// the kernel after 100 ms), so the snapshots of up to `N` places arrive over several service rounds. A gather that
/// does not finish within `limit` rounds times out (the console answers an error, never a partial table).
pub struct SnapGather<const N: usize> {
    want: u32,
    got: [Option<Snap>; N],
    out: Option<usize>,
    rounds: u32,
    limit: u32,
}
impl<const N: usize> SnapGather<N> {
    /// Gather the places in mask `want` (bit i = place i; places at or past `N` are ignored).
    pub const fn new(want: u32, limit: u32) -> Self {
        let keep = if N >= 32 { u32::MAX } else { (1u32 << N) - 1 };
        Self { want: want & keep, got: [None; N], out: None, rounds: 0, limit }
    }
    /// The place to ask core 1 for now: None while a request is outstanding or when every wanted place answered.
    pub fn ask(&mut self) -> Option<usize> {
        if self.out.is_some() {
            return None;
        }
        let i = (0..N).find(|&i| self.want & 1 << i != 0 && self.got[i].is_none())?;
        self.out = Some(i);
        Some(i)
    }
    /// Book a snapshot reply. Only the outstanding place's reply counts: a late reply of an earlier, timed-out gather
    /// for another place is dropped (false).
    pub fn on_snap(&mut self, s: Snap) -> bool {
        if self.out != Some(s.proc) {
            return false;
        }
        self.got[s.proc] = Some(s);
        self.out = None;
        true
    }
    /// One service round passed: Done when every wanted place answered, Timeout once `limit` rounds went by.
    pub fn round(&mut self) -> Gather {
        if (0..N).all(|i| self.want & 1 << i == 0 || self.got[i].is_some()) {
            return Gather::Done;
        }
        self.rounds += 1;
        if self.rounds >= self.limit {
            Gather::Timeout
        } else {
            Gather::Pending
        }
    }
    pub fn snap(&self, i: usize) -> Option<Snap> {
        self.got.get(i).copied().flatten()
    }
}

/// Console bytes one line of `fields` bytes takes: the console writes `\r\n` for every `\n`.
const fn line(fields: usize) -> usize {
    fields + 2
}
/// The widest terminator: `err reason=<token>` with the longest reason (`output_truncated`, 16) and slack to 24.
const TERM: usize = line(11 + 24);
/// Decimal digits of the widest u8, u32 and u64.
const U8: usize = 3;
const U32: usize = 10;
const U64: usize = 20;
const NAME: usize = APP_NAME_MAX;
/// The single-line replies (ver boot up clk ipc wdt help run kill): each line is under 128 bytes, terminator included.
pub const SIMPLE_ROOM: usize = 256;
const PS_HEAD: usize = line("ps count=".len() + U8);
const PS_ROW: usize =
    line("proc pid=".len() + U8 + " name=".len() + NAME + " state=".len() + "blocked".len() + " cycles=".len() + U64);
const MEM_HEAD: usize = line("mem pools=".len() + U8 + " procs=".len() + U8);
const MEM_POOL: usize =
    line("pool name=".len() + NAME + " total=".len() + U32 + " used=".len() + U32 + " peak=".len() + U32);
const MEM_PROC: usize = line("memproc pid=".len() + U8 + " name=".len() + NAME + " used=".len() + U32);
const FAULT_HEAD: usize = line("faults count=".len() + U8);
const FAULT_ROW: usize = line(
    "fault idx=".len()
        + U8
        + " pid=".len()
        + U8
        + " cause=0x".len()
        + 8
        + " pc=0x".len()
        + 8
        + " tval=0x".len()
        + 8
        + " cycle=".len()
        + U64,
);

/// Console room the reply to `cmd` needs, for `procs` processes, `pools` pools and `faults` fault records (names at
/// most `APP_NAME_MAX` bytes). The kernel starts a reply only with this much free in its console ring, so a reply
/// never pushes app output out (review-660b L4: one fixed room did not cover the tables, which grow with the count).
pub const fn reply_room(cmd: &Command, procs: usize, pools: usize, faults: usize) -> usize {
    match cmd {
        Command::Ps => PS_HEAD + procs * PS_ROW + TERM,
        Command::Mem => MEM_HEAD + pools * MEM_POOL + procs * MEM_PROC + TERM,
        Command::Faults => FAULT_HEAD + faults * FAULT_ROW + TERM,
        _ => SIMPLE_ROOM,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::console::{
        render_or_truncated, BootInfo, ClockInfo, IpcInfo, PoolInfo, ProcInfo, Snapshot, VersionInfo, WdtInfo,
    };
    use core::fmt::{self, Write};

    /// Counts what the kernel's console would queue: `\r\n` per `\n`.
    struct Count(usize);
    impl Write for Count {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 += s.len() + s.bytes().filter(|&b| b == b'\n').count();
            Ok(())
        }
    }

    const BIG: &str = "abcdefghijklmnop";

    fn worst(cmd: &Command, procs: &[ProcInfo], pools: &[PoolInfo], faults: &[FaultRecord]) -> usize {
        let snap = Snapshot {
            version: VersionInfo { kernel: "lichen-v3", stage: "-", build: "-" },
            boot: BootInfo { slot: 0, reset: "none", count: 0 },
            uptime_ms: 0,
            clock: ClockInfo { cpu_hz: 0, psram_hz: 0 },
            pools,
            procs,
            ipc: IpcInfo::default(),
            faults,
            wdt: WdtInfo { enabled: false, timeout_ms: 0, feeds: 0, since_feed_ms: 0 },
        };
        let mut c = Count(0);
        render_or_truncated(cmd, &snap, &mut c).unwrap();
        c.0
    }

    fn proc_row() -> ProcInfo<'static> {
        ProcInfo { pid: 255, name: BIG, state: ProcState::Blocked, cycles: u64::MAX, mem_used: u32::MAX }
    }

    #[test]
    fn the_worst_case_tables_fit_their_room() {
        let procs = [proc_row(); 10];
        let pools = [PoolInfo { name: BIG, total: u32::MAX, used: u32::MAX, peak: u32::MAX }; 3];
        let faults = [FaultRecord { pid: 255, cause: u32::MAX, pc: u32::MAX, tval: u32::MAX, cycle: u64::MAX }; 8];
        for n in 0..=10 {
            assert!(worst(&Command::Ps, &procs[..n], &[], &[]) <= reply_room(&Command::Ps, n, 0, 0), "ps {n}");
            for p in 0..=3 {
                let got = worst(&Command::Mem, &procs[..n], &pools[..p], &[]);
                assert!(got <= reply_room(&Command::Mem, n, p, 0), "mem {n} {p}");
            }
        }
        for n in 0..=8 {
            let got = worst(&Command::Faults, &[], &[], &faults[..n]);
            assert!(got <= reply_room(&Command::Faults, 0, 0, n), "faults {n}");
        }
        // Tight enough to mean something: within the terminator slack of the real worst case.
        let ps = worst(&Command::Ps, &procs, &[], &[]);
        assert!(reply_room(&Command::Ps, 10, 0, 0) - ps <= TERM);
    }

    #[test]
    fn the_tables_need_more_than_the_old_fixed_room() {
        // review-660b L4: REPLY_ROOM 256 for every command. Ten processes need far more than that.
        assert!(reply_room(&Command::Ps, 10, 0, 0) > 256);
        assert!(reply_room(&Command::Mem, 10, 1, 0) > 256);
        assert!(reply_room(&Command::Faults, 0, 0, 8) > 256);
        assert_eq!(reply_room(&Command::Ver, 10, 1, 8), SIMPLE_ROOM);
    }

    #[test]
    fn pids_are_places_plus_one() {
        assert_eq!(pid_of(0), 1);
        assert_eq!(pid_of(8), 9);
        assert_eq!(place_of(1, 9), Some(0));
        assert_eq!(place_of(9, 9), Some(8));
        assert_eq!(place_of(10, 9), None);
        assert_eq!(place_of(0, 9), None);
        for i in 0..9 {
            assert_eq!(place_of(pid_of(i), 9), Some(i));
        }
    }

    #[test]
    fn run_finds_the_place_by_name() {
        let apps = [("worker0", 1), ("worker1", 1), ("rogue", 2)];
        assert_eq!(place_named("rogue", &apps), Some(2));
        assert_eq!(place_named("worker1", &apps), Some(1));
        assert_eq!(place_named("worker", &apps), None);
        assert_eq!(place_named("", &apps), None);
    }

    #[test]
    fn snapshot_states() {
        let s = |state| Snap { proc: 0, state, ticks: 0, syscalls: 0, cycles: 0 };
        assert_eq!(snap_state(&s(SNAP_READY)), ProcState::Ready);
        assert_eq!(snap_state(&s(SNAP_BLOCKED)), ProcState::Blocked);
        assert_eq!(snap_state(&s(SNAP_ENDED)), ProcState::Zombie);
        assert_eq!(snap_state(&s(SNAP_FREE)), ProcState::Ready);
    }

    fn fault(pid: u8) -> FaultRecord {
        FaultRecord { pid, cause: 7, pc: 0x10, tval: 0x20, cycle: pid as u64 }
    }

    #[test]
    fn fault_log_keeps_the_newest_first() {
        let mut log = FaultLog::<3>::new();
        let mut out = [fault(0); 3];
        assert!(log.is_empty());
        assert_eq!(log.newest_first(&mut out), 0);
        log.push(fault(1));
        log.push(fault(2));
        assert_eq!(log.newest_first(&mut out), 2);
        assert_eq!([out[0].pid, out[1].pid], [2, 1]);
        for p in 3..=5 {
            log.push(fault(p));
        }
        assert_eq!(log.len(), 3);
        assert_eq!(log.newest_first(&mut out), 3);
        assert_eq!([out[0].pid, out[1].pid, out[2].pid], [5, 4, 3]);
    }

    fn snap(proc: usize) -> Snap {
        Snap { proc, state: SNAP_READY, ticks: 1, syscalls: 2, cycles: 100 + proc as u64 }
    }

    #[test]
    fn gather_asks_one_place_at_a_time_and_completes() {
        let mut g = SnapGather::<10>::new(0b1_0000_0101, 50);
        assert_eq!(g.ask(), Some(0));
        assert_eq!(g.ask(), None, "one outstanding");
        assert_eq!(g.round(), Gather::Pending);
        assert!(g.on_snap(snap(0)));
        assert_eq!(g.ask(), Some(2));
        assert!(g.on_snap(snap(2)));
        assert_eq!(g.round(), Gather::Pending);
        assert_eq!(g.ask(), Some(8));
        assert!(g.on_snap(snap(8)));
        assert_eq!(g.ask(), None);
        assert_eq!(g.round(), Gather::Done);
        assert_eq!(g.snap(8).map(|s| s.cycles), Some(108));
        assert_eq!(g.snap(1), None);
    }

    #[test]
    fn gather_drops_a_reply_it_did_not_ask_for() {
        let mut g = SnapGather::<10>::new(0b11, 50);
        assert!(!g.on_snap(snap(0)), "nothing outstanding");
        assert_eq!(g.ask(), Some(0));
        assert!(!g.on_snap(snap(1)), "a late reply for another place");
        assert_eq!(g.snap(1), None);
        assert!(g.on_snap(snap(0)));
    }

    #[test]
    fn gather_times_out_when_core_1_does_not_answer() {
        let mut g = SnapGather::<10>::new(0b1, 3);
        assert_eq!(g.ask(), Some(0));
        assert_eq!(g.round(), Gather::Pending);
        assert_eq!(g.round(), Gather::Pending);
        assert_eq!(g.round(), Gather::Timeout);
    }

    #[test]
    fn an_empty_gather_is_done_at_once_and_out_of_range_places_are_ignored() {
        let mut g = SnapGather::<4>::new(0, 3);
        assert_eq!(g.ask(), None);
        assert_eq!(g.round(), Gather::Done);
        let mut g = SnapGather::<4>::new(0b1_0000, 3);
        assert_eq!(g.ask(), None);
        assert_eq!(g.round(), Gather::Done);
    }
}
