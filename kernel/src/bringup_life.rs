//! The lifecycle rows (#659 W2 A): core 1's PMA read back (both halves, review-662a), and on check-b the PSRAM process
//! lifecycle with prod's own mechanics. Core 0 starts the eight workers from PSRAM into core 1's table (`reaper`), core
//! 1 runs them in the lifecycle stage (`stage`, supervisor `Life`: prod's control, end reports and `wfi` wait), and
//! core 0 drives exit, fault and kill of the rogue, then 100 kill/reap/start cycles of the workers, while core 1 runs.
//! The memory counters (`reaper::mem`) must come back to where they were after each step, and to the boot value after
//! the stop: nothing leaks. `life.group` (#749) runs a group of 8 places at place 8 next to the workers and refuses a
//! single-place image at place 9 while it lives.
//!
//! Core 1 prints nothing here (its console is raw); core 0 judges from the end reports, the control replies and the
//! snapshots.
use crate::bringup::{begin, record};
use crate::smp::{self, Link};
use lichen_kcore::check::Tally;

/// `core1.pma`: core 1 programmed `core1_entries` over the ROM table in `kmain1` and reads every one back; no entry is
/// locked and the uncached PSRAM alias is read-only for M there too (#662's alias rule). The table core 1 read before
/// programming is reported, not assumed (review-662a L2): programmable, and which entries were in use (the ROM's: 15).
pub fn core1_pma(t: &mut Tally, l: &mut Option<Link>) {
    let Some(l) = l.as_mut() else { return };
    begin("core1.pma");
    let r = l.call(smp::OP_PMA, [0; 6], 100).map(|m| m.a);
    let want = (1 << lichen_kcore::pma::core1_entries().len()) - 1;
    let ok = r.is_some_and(|a| a[0] == smp::PMA_OK && a[1] == want && a[2] == 0 && a[3] == 1 && a[4] >> 31 == 1);
    let a = r.unwrap_or([u32::MAX; 6]);
    record(
        t,
        "core1.pma",
        Some(ok),
        format_args!(
            "status {} (1 = programmed over the ROM table), entries read back {:#x} of {want:#x}, {} locked, alias rule {}; \
             before: programmable {}, entries in use {:#06x}",
            a[0],
            a[1],
            a[2],
            a[3],
            a[4] >> 31,
            a[4] & 0xFFFF
        ),
    );
}

/// The lifecycle stage is check-b's (check-a has no room for it): a check-a build has no rows here.
#[cfg(feature = "check-a")]
pub fn run(_t: &mut Tally, _l: &mut Option<Link>) {}

#[cfg(not(feature = "check-a"))]
pub use stage::{nothing_runnable, poll, run, stage};

/// check-b's lifecycle stage and its rows (see the module doc).
#[cfg(not(feature = "check-a"))]
mod stage {
    use crate::bringup::{begin, record, HEAVY_ROWS, PLATFORM_ROWS, PROCESS_ROWS};
    use crate::platform::{self, hw};
    use crate::reaper::{self, Event, IMAGES, ROGUE, WORKERS};
    use crate::sched::{self, Kernel, State, Supervisor, MAX_PROCS};
    use crate::smp::{self, Link, Msg, REPLY};
    use crate::{csr, trap};
    use lichen_abi::rogue;
    use lichen_kcore::check::Tally;
    use lichen_kcore::grant::Grant;
    use lichen_kcore::heap;
    use lichen_kcore::life::{quota, LifeError, Mem, Snap, QUOTA};
    use lichen_kcore::palloc::Error::Dirty;
    use lichen_kcore::sched::{end_decode, End};

    /// The stage's deadline: far above what the rows need (the 100 cycles take well under a second).
    const STAGE_MS: u32 = 30_000;
    const CYCLES: usize = 100;
    /// How long one step (an end, a reap, a start, a snapshot) may take; core 1 answers at its next trap (1 ms tick).
    const STEP_MS: u64 = 500;
    /// Worker names by place; they run silent here (a0 = 0: no WRITE), so the log holds only the rows.
    const NAMES: [&str; WORKERS] = ["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7"];
    /// The rogue's CRASH target: inside worker 0's data, which only worker 0's view grants.
    const CRASH_OFFSET: usize = 64;

    fn after_ms(ms: u64) -> u64 {
        hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000)
    }

    /// What core 0 heard from core 1 during the stage.
    struct Driver<'a> {
        l: &'a mut Link,
        /// The last end each process reported.
        ends: [Option<End>; MAX_PROCS],
        /// OP_START replies: installed or refused.
        started: [Option<bool>; MAX_PROCS],
        snaps: [Option<Snap>; MAX_PROCS],
        /// Places reaped since the mask was last cleared.
        freed: u32,
        /// The stage's reply (core 1 left it).
        done: Option<[u32; 6]>,
        /// Ends nobody asked for (a worker that ended by itself: its canary or handle check failed).
        stray: u32,
        /// The longest single attempt of the last `start_with` on core 0 (prepare and post, not core 1's install), µs.
        start_us: u64,
        /// The step the last `end_and_reap` gave up at ("" when it did not): the odd-run diagnostics read it.
        miss: &'static str,
    }

    impl Driver<'_> {
        /// One round: the forwarded calls and end reports, the control replies, the reaps.
        fn pump(&mut self) {
            while let Some(m) = self.l.try_recv() {
                if m.op == smp::OP_END {
                    if let Some((i, end, _)) = end_decode(m.a).filter(|e| e.0 < MAX_PROCS) {
                        self.ends[i] = Some(end);
                        // A worker ends only when killed here: any other end is its canary or handle check failing.
                        self.stray += (i < WORKERS && end != End::Killed) as u32;
                        reaper::ended(i, end);
                    }
                } else if m.op == smp::OP_LIFE | REPLY {
                    self.done = Some(m.a);
                } else if m.op & REPLY == 0 {
                    crate::services::request(self.l, m);
                } else {
                    self.l.drop_stale();
                }
            }
            while let Some(m) = self.l.ctl_recv() {
                match reaper::on_reply(m) {
                    Event::Started(i, ok) => self.started[i] = Some(ok),
                    // a System-origin start's reply carries its pid (#841): the same start
                    Event::Core(i, _) => self.started[i] = Some(true),
                    Event::Snap(s) if s.proc < MAX_PROCS => self.snaps[s.proc] = Some(s),
                    _ => {}
                }
            }
            self.freed |= reaper::poll();
            crate::services::poll(self.l);
        }
        /// Pump until `cond` or `ms` have passed; whether `cond` held.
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
        /// Start image `i` as process `i` and wait for core 1's reply.
        fn start(&mut self, i: usize, name: &'static str, args: [usize; 4]) -> bool {
            self.start_img(i, name, IMAGES[i], args, Grant::builtin())
        }
        /// `start` under `grant` (a heap grant, #750).
        fn start_with(&mut self, i: usize, name: &'static str, args: [usize; 4], grant: Grant) -> bool {
            self.start_img(i, name, IMAGES[i], args, grant)
        }
        /// Start `img` as process `i` under `grant` (a heap grant, #750) and wait for core 1's reply.
        fn start_img(&mut self, i: usize, name: &'static str, img: &[u8], args: [usize; 4], grant: Grant) -> bool {
            self.started[i] = None;
            // A heap block whose range is not zeroed yet refuses the start (`Dirty`, #750 L3): pump (the scrub passes
            // run in `poll`) and retry. start_us is the longest single attempt: what one start holds core 0 for.
            let deadline = after_ms(STEP_MS * 4);
            self.start_us = 0;
            let posted = loop {
                let t0 = hw::clint::mtime();
                let r = reaper::start_with(self.l, i, name, img, args, grant);
                self.start_us = self.start_us.max(crate::timebase::ticks_to_us(hw::clint::mtime() - t0));
                match r {
                    Err(reaper::StartError::Alloc(Dirty)) if hw::clint::mtime() < deadline => self.pump(),
                    r => break r.is_ok(),
                }
            };
            posted && self.wait(STEP_MS, |d| d.started[i].is_some()) && self.started[i] == Some(true)
        }
        /// Wait for process `i`'s end, then for its reap. Returns the end.
        fn end_and_reap(&mut self, i: usize) -> Option<End> {
            self.miss = "";
            if !self.wait(STEP_MS, |d| d.ends[i].is_some()) {
                self.miss = "no end";
                return None;
            }
            let end = self.ends[i].take();
            if !self.wait(STEP_MS, |d| d.freed & 1 << i != 0) {
                self.miss = "no reap";
                return None;
            }
            end
        }
        fn kill(&mut self, i: usize) -> bool {
            reaper::kill(self.l, i) == Ok(true)
        }
        /// Every worker's snapshot says alive (Ready or Blocked). Whether each one ran since the last call is not
        /// checked (review-659-2c L3).
        fn residents_alive(&mut self) -> bool {
            self.snaps = [None; MAX_PROCS];
            for i in 0..WORKERS {
                reaper::snap(self.l, i);
                if !self.wait(STEP_MS, |d| d.snaps[i].is_some()) {
                    return false;
                }
            }
            self.snaps[..WORKERS].iter().all(|s| s.is_some_and(|s| s.alive()))
        }
    }

    /// The check-b lifecycle rows (see the module doc). Core 1 must wait in its mailbox loop.
    pub fn run(t: &mut Tally, l: &mut Option<Link>) {
        if !PROCESS_ROWS {
            return;
        }
        let Some(l) = l.as_mut() else { return };
        begin("life.boot");
        // check-b has no PSRAM row of its own: bring it up here (check-a's PSRAM rows did, in a full check build).
        let up = PLATFORM_ROWS || crate::psram::up().is_ok();
        let m0 = reaper::mem();
        // SAFETY: core 1 waits in its mailbox loop (it does not touch its table until OP_LIFE); the only reference.
        let k = unsafe { sched::of(1) };
        k.reset();
        #[cfg(feature = "perf")]
        {
            // SAFETY: as `k`, core 1 is in its mailbox loop; the fault samples of an earlier stage are not this one's.
            unsafe { sched::perf_of(1) }.fault.n = 0;
        }
        k.sup = Supervisor::Life;
        k.reclaim = true;
        let boot = up && (0..WORKERS).all(|i| reaper::start_boot(k, i, NAMES[i], IMAGES[i], [0; 4]).is_ok());
        k.current = 0;
        let m1 = reaper::mem();
        let want = Mem { bytes: m0.bytes + WORKERS * QUOTA, blocks: m0.blocks + 2 * WORKERS };
        record(
            t,
            "life.boot",
            Some(boot && m1 == want),
            format_args!("{WORKERS} workers placed in PSRAM (up {up}): {} KB in {} blocks", m1.bytes / 1024, m1.blocks),
        );
        if !boot {
            return;
        }
        let seq = l.next_seq();
        if !l.send(Msg { op: smp::OP_LIFE, seq, a: [STAGE_MS, 0, 0, 0, 0, 0] }, after_ms(100)) {
            record(t, "life.stage", Some(false), format_args!("core 1 took no OP_LIFE"));
            return;
        }
        let mut d = Driver {
            l,
            ends: [None; MAX_PROCS],
            started: [None; MAX_PROCS],
            snaps: [None; MAX_PROCS],
            freed: 0,
            done: None,
            stray: 0,
            start_us: 0,
            miss: "",
        };
        d.wait(50, |_| false);
        begin("life.resident");
        let alive = d.residents_alive();
        record(t, "life.resident", Some(alive), format_args!("{WORKERS} PSRAM processes alive on core 1 after 50 ms"));
        rogue_rows(t, &mut d, m1);
        // The containment PERF line covers life.fault and life.fault_perf only, not the scrub A/B lives below. A plain
        // read: core 1 only appends samples, so the first n stay as they are.
        #[cfg(feature = "perf")]
        let (mut fault_n, mut under_scrub) = (0, (0, 0));
        // check-c's rows (#777): check-b keeps the rest of the stage
        if HEAVY_ROWS {
            group_row(t, &mut d, m1);
            heap_rows(t, &mut d, m1);
            shm_row(t, &mut d, m1);
            heap_sd_row(t, &mut d, m1);
            #[cfg(feature = "perf")]
            {
                fault_samples(t, &mut d, m1);
                // SAFETY: a word read of core 1's sample count while it runs; nothing is written through the reference.
                fault_n = unsafe { sched::perf_of(1) }.fault.n;
                under_scrub = fault_scrub_ab(t, &mut d, m1);
            }
        }
        begin("life.loop");
        let c0 = reaper::counters();
        let t0 = hw::clint::mtime();
        let cycles = (0..CYCLES).take_while(|&n| cycle(&mut d, n % WORKERS)).count();
        let us = crate::timebase::ticks_to_us(hw::clint::mtime() - t0);
        let c = reaper::counters();
        let alive = d.residents_alive();
        let m = reaper::mem();
        record(
            t,
            "life.loop",
            Some(cycles == CYCLES && alive && m == m1 && d.stray == 0),
            format_args!(
                "{cycles} of {CYCLES} kill/reap/start cycles in {} ms, workers alive {alive}, mem {} KB in {} blocks \
                 (before {} KB in {}), {} reap waits",
                us / 1000,
                m.bytes / 1024,
                m.blocks,
                m1.bytes / 1024,
                m1.blocks,
                c.reap_waits - c0.reap_waits
            ),
        );
        stop(t, &mut d, m0);
        // Core 1 is back in its mailbox loop (the stop reply): its samples are core 0's to read.
        #[cfg(feature = "perf")]
        if HEAVY_ROWS {
            // SAFETY: as `k` above, core 1 is done with its samples.
            let p = unsafe { sched::perf_of(1) };
            // (B)'s samples lie past fault_n: their own line first, then the containment line over the first fault_n
            scrub_line(p, under_scrub);
            p.fault.n = p.fault.n.min(fault_n);
            fault_line(p);
        }
    }

    /// Rogue faults the p95 of `kernel.fault_containment` is taken over (#663): the `life.fault` case above is the
    /// first, these are the rest of one set of `FAULTS`.
    #[cfg(feature = "perf")]
    const FAULTS: usize = 32;

    /// More rogue lives that end in the same fault as `life.fault`; core 1 stamps each (`SwitchPerf::fault`).
    #[cfg(feature = "perf")]
    fn fault_samples(t: &mut Tally, d: &mut Driver, m1: Mem) {
        begin("life.fault_perf");
        // The containment p95 measures containment alone: a fault overlapping a scrub pass costs about 12 µs more
        // (c25a1f54), so the queue drains first; life.fault_scrub B measures the cost under the scrub on its own.
        let drained = d.wait(4000, |_| crate::psram::scrub_pending() == 0);
        let good = fault_runs(d, "life.fault_perf", FAULTS - 1);
        let good = if drained { good } else { 0 };
        let m = reaper::mem();
        record(
            t,
            "life.fault_perf",
            Some(good == FAULTS - 1 && m == m1),
            format_args!(
                "{good} of {} more rogue faults ended as the first did, mem {} KB in {} blocks",
                FAULTS - 1,
                m.bytes / 1024,
                m.blocks
            ),
        );
    }

    /// `n` rogue CRASH lives; how many ended as `life.fault` did (a store fault at worker 0's data). Every other one is
    /// printed with what the driver saw (#750 L3 regression hunt: the log had nothing on the odd one): whether core 1
    /// installed it, its end, the step it stopped at, the scrub queue before and after, and the time it took.
    #[cfg(feature = "perf")]
    fn fault_runs(d: &mut Driver, id: &str, n: usize) -> usize {
        let w0 = lichen_kcore::life::link_slot(0).map_or(0, |s| s.data) + CRASH_OFFSET;
        let mut good = 0;
        // the scrub queue at each start, in run order: matched against the fault samples (#750 p95 tail hunt)
        crate::kprint!("{id}: scrub queue KB at each start:");
        for run in 0..n {
            d.freed &= !(1 << ROGUE);
            d.miss = "";
            let queued = crate::psram::scrub_pending() / 1024;
            crate::kprint!(" {queued}");
            let t0 = hw::clint::mtime();
            let started = d.start(ROGUE, "rogue", [rogue::CRASH, w0, 0, 0]);
            let end = if started { d.end_and_reap(ROGUE) } else { None };
            let us = crate::timebase::ticks_to_us(hw::clint::mtime() - t0);
            if matches!(end, Some(End::Fault { cause: 7, tval, .. }) if tval == w0) {
                good += 1;
                continue;
            }
            crate::kprintln!(
                "{id}: run {run} differs: started {started} (core 1 reply {:?}), end {end:?} (want cause 7 tval \
                 {w0:#x}), stopped at {:?}, scrub queue {queued} KB before, {} KB after, {us} us",
                d.started[ROGUE],
                d.miss,
                crate::psram::scrub_pending() / 1024
            );
        }
        crate::kprintln!("");
        good
    }

    /// The rogue CRASH lives with and without a scrub in flight (#750 L3 regression hunt, diagnostics): (A) with the
    /// queue drained first, (B) right after the largest heap's reap (HEAP_GRANT_MAX) filled it. Odd lives only in (B)
    /// point at the passes.
    #[cfg(feature = "perf")]
    /// Returns where (B)'s fault samples start and end in core 1's buffer, for their own PERF line (`scrub_line`).
    fn fault_scrub_ab(t: &mut Tally, d: &mut Driver, m1: Mem) -> (usize, usize) {
        begin("life.fault_scrub");
        let drained = d.wait(4000, |_| crate::psram::scrub_pending() == 0);
        let a = fault_runs(d, "life.fault_scrub A", FAULTS - 1);
        let max = lichen_abi::manifest::HEAP_GRANT_MAX;
        d.freed &= !(1 << ROGUE);
        let args = [rogue::HEAP, max as usize, rogue::HEAP_EXIT, 0];
        let filled = d.start_with(ROGUE, "rogue", args, heap_grant(max, lichen_abi::manifest::Origin::System))
            && d.end_and_reap(ROGUE) == Some(End::Exit(0));
        let queued = crate::psram::scrub_pending() / 1024;
        // SAFETY: word reads of core 1's sample count while it runs (it only appends); nothing written through them.
        let b0 = unsafe { sched::perf_of(1) }.fault.n;
        let bb = fault_runs(d, "life.fault_scrub B", FAULTS - 1);
        // SAFETY: as above.
        let b1 = unsafe { sched::perf_of(1) }.fault.n;
        let m = reaper::mem();
        record(
            t,
            "life.fault_scrub",
            Some(drained && filled && a == FAULTS - 1 && bb == FAULTS - 1 && m == m1),
            format_args!(
                "(A) queue drained {drained}: {a} of {n} as life.fault; (B) after the largest heap's reap (ok {filled}, \
                 {queued} KB queued): {bb} of {n}; mem {} KB in {}",
                m.bytes / 1024,
                m.blocks,
                n = FAULTS - 1
            ),
        );
        (b0, b1)
    }

    /// The containment cost under the scrub (#750, option 3): `life.fault_scrub` (B)'s samples, faults while the
    /// largest heap's queue drains in paced 32 KB passes, as their own PERF line next to `kernel.fault_containment`.
    #[cfg(feature = "perf")]
    fn scrub_line(p: &mut sched::SwitchPerf, b: (usize, usize)) {
        use lichen_kcore::perf::{self, Us100};
        let hz = crate::bringup_core1::cpu_hz().0;
        let Some(f) = p.fault.buf.get_mut(b.0..b.1.min(p.fault.n)).and_then(|s| perf::fault_stats(s, hz)) else {
            crate::kprintln!("perf: mem.fault_under_scrub: no sample, no PERF line");
            return;
        };
        crate::kprintln!(
            "PERF mem.fault_under_scrub median_us={} p95_us={} min_us={} max_us={} n={}",
            Us100(f.median_us100),
            Us100(f.p95_us100),
            Us100(f.min_us100),
            Us100(f.max_us100),
            f.n
        );
    }

    /// The PERF line of the fault samples: trap entry of a U fault to the next process scheduled, on core 1.
    #[cfg(feature = "perf")]
    fn fault_line(p: &mut sched::SwitchPerf) {
        use lichen_kcore::perf::{self, Ms3, Us100};
        // Core 1's mcycle counts CPU cycles, whatever the mtime rate is: the CPU clock, measured now (mcycle against
        // mtime). The clock cannot change during the run: `timebase::switch` halts once core 1 has started, and the
        // stage runs after it.
        let hz = crate::bringup_core1::cpu_hz().0;
        // The samples in fault order before `fault_stats` sorts them (#750 p95 tail hunt): life.fault, life.heap_fault,
        // then life.fault_perf's runs, so a slow one can be matched to its run and that run's scrub queue.
        crate::kprint!("life: fault samples (cycles, in order):");
        for c in &p.fault.buf[..p.fault.n] {
            crate::kprint!(" {c}");
        }
        crate::kprintln!("");
        let Some(f) = perf::fault_stats(&mut p.fault.buf[..p.fault.n], hz) else {
            crate::kprintln!("perf: kernel.fault_containment: no fault sample, no PERF line");
            return;
        };
        crate::kprintln!(
            "perf: kernel.fault_containment = core 1 U fault, trap entry stamp to the next process scheduled (victim \
             ended, PSRAM view dropped, PMP reloaded; restore and mret not included); cycles at the measured CPU clock"
        );
        crate::kprintln!(
            "PERF kernel.fault_containment median_us={} p95_us={} min_us={} max_us={} p95_ms={} n={} median_cycles={} \
             cpu_hz={hz}",
            Us100(f.median_us100),
            Us100(f.p95_us100),
            Us100(f.min_us100),
            Us100(f.max_us100),
            Ms3(f.p95_us),
            f.n,
            f.median_cycles
        );
    }

    /// One kill/reap/start cycle of worker `i`.
    fn cycle(d: &mut Driver, i: usize) -> bool {
        d.freed &= !(1 << i);
        d.kill(i) && d.end_and_reap(i) == Some(End::Killed) && d.start(i, NAMES[i], [0; 4])
    }

    /// The rogue at place 8, one life per end kind: exit, fault (a store into worker 0's data), kill. After each reap the
    /// memory counters are what they were with the workers alone.
    fn rogue_rows(t: &mut Tally, d: &mut Driver, m1: Mem) {
        let w0 = lichen_kcore::life::link_slot(0).map_or(0, |s| s.data) + CRASH_OFFSET;
        let cases: [(&str, usize, usize); 3] =
            [("life.exit", rogue::EXIT, 0), ("life.fault", rogue::CRASH, w0), ("life.kill", rogue::SPIN, 0)];
        for (id, mode, a1) in cases {
            begin(id);
            d.freed &= !(1 << ROGUE);
            let started = d.start(ROGUE, "rogue", [mode, a1, 0, 0]);
            if started && mode == rogue::SPIN {
                d.wait(5, |_| false);
                d.kill(ROGUE);
            }
            let end = if started { d.end_and_reap(ROGUE) } else { None };
            let want = match mode {
                rogue::EXIT => end == Some(End::Exit(rogue::EXIT_CODE)),
                rogue::CRASH => matches!(end, Some(End::Fault { cause: 7, tval, .. }) if tval == w0),
                _ => end == Some(End::Killed),
            };
            let m = reaper::mem();
            record(
                t,
                id,
                Some(started && want && m == m1),
                format_args!(
                    "rogue mode {mode}: started {started}, end {end:?}, reaped; mem {} KB in {} blocks",
                    m.bytes / 1024,
                    m.blocks
                ),
            );
        }
    }

    /// The #749 group image: the rogue linked for the group of 8 places at place 8 (build.sh `papp rogue 8 3 group8`).
    static GROUP8: &[u8] = include_bytes!(env!("LICHEN_PAPP_G8"));
    /// The group's place len: 8 places, a 512 KiB block each for text and data.
    const GROUP8_LEN: usize = 0x8_0000;

    /// `life.group` (#749): the group-8 rogue spins at place 8 next to the eight workers, holding two 512 KiB blocks;
    /// a single-place image at place 9 (the hostile suite's attacker) is refused while it lives (`Busy(8)`, nothing
    /// allocated); after its kill and reap the memory counters are the workers' alone. Place 9 runs again in the hostile
    /// suite after this stage.
    fn group_row(t: &mut Tally, d: &mut Driver, m1: Mem) {
        begin("life.group");
        d.freed &= !(1 << ROGUE);
        let started = d.start_img(ROGUE, "group8", GROUP8, [rogue::SPIN, 0, 0, 0], Grant::builtin());
        d.wait(5, |_| false);
        let alive = started && d.residents_alive();
        let held = reaper::mem();
        let want = Mem { bytes: m1.bytes + quota(GROUP8_LEN), blocks: m1.blocks + 2 };
        let nine = reaper::start(d.l, 9, "single9", crate::bringup_hostile::ATTACKER, [0; 4]);
        let refused = nine == Err(reaper::StartError::Life(LifeError::Busy(ROGUE)));
        let after_refusal = reaper::mem();
        let killed = started && d.kill(ROGUE);
        let end = if killed { d.end_and_reap(ROGUE) } else { None };
        let m = reaper::mem();
        record(
            t,
            "life.group",
            Some(alive && held == want && refused && after_refusal == held && end == Some(End::Killed) && m == m1),
            format_args!(
                "group of 8 at place 8: started {started}, workers alive {alive}, mem {} KB in {} blocks (want {} KB in \
                 {}); place 9 while it lives: {nine:?}; end {end:?}, reaped; mem {} KB in {} blocks",
                held.bytes / 1024,
                held.blocks,
                want.bytes / 1024,
                want.blocks,
                m.bytes / 1024,
                m.blocks
            ),
        );
    }

    /// A full-screen PSRAM-backed SHM surface on core 1 (#792): the rogue's `SHM` mode creates 1,036,800 bytes (a 1 MiB
    /// NAPOT block from core 0's palloc, asked through the forwarding path), maps it, checks it reads zero, fills and reads
    /// back every page, hits its quota on a second surface, revokes, and faults reading the revoked window. After the
    /// reap the block is back in palloc, once (`stats().shm` is zero again), and the process counters are as before.
    fn shm_row(t: &mut Tally, d: &mut Driver, m1: Mem) {
        begin("life.shm");
        let b = Grant::builtin();
        let grant = Grant { limits: lichen_abi::manifest::Limits { shm_max: 1 << 20, ..b.limits }, ..b };
        let shm0 = crate::psram::stats().shm;
        d.freed &= !(1 << ROGUE);
        let started = d.start_img(ROGUE, "rogue", IMAGES[ROGUE], [rogue::SHM, 0, 0, 0], grant);
        let ended = if started { d.end_and_reap(ROGUE) } else { None };
        // a revoked window's read faults (load access fault, cause 5) at an address of the 1 MiB block
        let faulted = matches!(ended, Some(End::Fault { cause: 5, tval, .. }) if tval % (1 << 20) == 0 && tval != 0);
        // the free is core 1's notice to core 0: it follows the process end within a few ticks
        let back = d.wait(2000, |_| crate::psram::stats().shm == shm0);
        let m = reaper::mem();
        record(
            t,
            "life.shm",
            Some(started && faulted && back && m == m1 && d.residents_alive()),
            format_args!(
                "rogue shm surface {} B: started {started}, end {ended:?}, block back {back} (shm {} -> {} B), mem {} KB in {}",
                rogue::SHM_SURFACE,
                shm0,
                crate::psram::stats().shm,
                m.bytes / 1024,
                m.blocks
            ),
        );
    }

    /// The rogue's heap grants (#750): above the default, so it gets a heap block. 3 MB is not a power of two, so its
    /// block (4 MB, first-fit at the band's start: the workers hold none) is larger than what SBRK gives; 8 MB is the
    /// cap (8 MB since #755), the largest block and the longest zeroing (rev-750 L3: its start and reap are timed).
    const HEAP_GRANT: u32 = 3 << 20;
    const HEAP_CASES: [(&str, u32, usize); 4] = [
        ("life.heap", HEAP_GRANT, rogue::HEAP_EXIT),
        ("life.heap_kill", HEAP_GRANT, rogue::HEAP_SPIN),
        ("life.heap_fault", HEAP_GRANT, rogue::HEAP_PAST),
        ("life.heap_cap", lichen_abi::manifest::HEAP_GRANT_MAX, rogue::HEAP_EXIT),
    ];

    /// The rogue on a heap block, one life per case (#750): its SBRK past the data place works up to the grant and no
    /// further (exit 0), it is killed holding the block, and a store at the block's end faults. While it spins the
    /// counters hold its two place blocks and the heap block (the quota); after each reap they are the workers' alone
    /// again, and the workers (resident) are alive throughout.
    fn heap_rows(t: &mut Tally, d: &mut Driver, m1: Mem) {
        for (id, heap_max, then) in HEAP_CASES {
            begin(id);
            let b = Grant::builtin();
            let grant = Grant { limits: lichen_abi::manifest::Limits { heap_max, ..b.limits }, ..b };
            let len = heap::block_len(heap_max).ok().flatten().unwrap_or(0);
            let end = heap::u_base(heap::BAND.next_multiple_of(len.max(1))) + len;
            let held = Mem { bytes: m1.bytes + QUOTA + len, blocks: m1.blocks + 3 };
            d.freed &= !(1 << ROGUE);
            let started = d.start_img(ROGUE, "rogue", IMAGES[ROGUE], [rogue::HEAP, heap_max as usize, then, 0], grant);
            let start_us = d.start_us;
            let during = reaper::mem();
            if started && then == rogue::HEAP_SPIN {
                d.wait(5, |_| false);
                d.kill(ROGUE);
            }
            let ended = if started { d.end_and_reap(ROGUE) } else { None };
            let want = match then {
                rogue::HEAP_EXIT => ended == Some(End::Exit(0)),
                rogue::HEAP_SPIN => ended == Some(End::Killed),
                _ => matches!(ended, Some(End::Fault { cause: 7, tval, .. }) if tval == end),
            };
            let m = reaper::mem();
            // only the spinning life surely still runs when the start's reply is in (the others may be reaped already)
            let booked = then != rogue::HEAP_SPIN || during == held;
            let ok = started && want && booked && m == m1 && d.residents_alive();
            record(
                t,
                id,
                Some(ok),
                format_args!(
                    "rogue heap grant {} KB (block {} KB, end {end:#x}): started {started}, end {ended:?}, reaped; \
                     mem while it ran {} KB in {} blocks, after {} KB in {}",
                    heap_max / 1024,
                    len / 1024,
                    during.bytes / 1024,
                    during.blocks,
                    m.bytes / 1024,
                    m.blocks
                ),
            );
            // core 0 is busy for each: the start's prepare (alloc and zeroing of dirty pages, load, view) and the reap
            // (release_owner: the zeroing of every block), both inside its serve loop
            crate::kprintln!(
                "PERF mem.heap_block row={id} grant_kb={} block_kb={} start_us={start_us} reap_us={} scrub_max_us={} \
                 scrub_fallbacks={} scrub_failures={}",
                heap_max / 1024,
                len / 1024,
                reaper::last_reap_us(),
                reaper::scrub_max_us(),
                crate::psram::scrub_counts().0,
                crate::psram::scrub_counts().1
            );
        }
    }

    /// A heap grant `heap_max` from `origin`.
    fn heap_grant(heap_max: u32, origin: lichen_abi::manifest::Origin) -> Grant {
        let b = Grant::builtin();
        Grant { origin, limits: lichen_abi::manifest::Limits { heap_max, ..b.limits }, ..b }
    }

    /// #755: an SD app holding the SD half of the heap band (the rogue, SD_HEAP_MAX, spinning) leaves the next SD heap
    /// grant (worker 0's image started as an SD app) no room: refused `HeapBudget` at start, nothing held. A system
    /// grant of the largest size (`SYS_HEAP_MAX`, #917) then starts in the system half. Worker 0 stops first (its place is the one the refused
    /// and the system starts use) and runs on as before afterwards.
    fn heap_sd_row(t: &mut Tally, d: &mut Driver, m1: Mem) {
        use lichen_abi::manifest::{Origin, SD_HEAP_MAX, SYS_HEAP_MAX};
        begin("life.heap_sd");
        let stop = |d: &mut Driver, i: usize| {
            d.freed &= !(1 << i);
            d.kill(i) && d.end_and_reap(i) == Some(End::Killed)
        };
        let made_room = stop(d, 0);
        let rogue_args = [rogue::HEAP, SD_HEAP_MAX as usize, rogue::HEAP_SPIN, 0];
        let sd = d.start_with(ROGUE, "rogue", rogue_args, heap_grant(SD_HEAP_MAX, Origin::Sd));
        // 4 MB: the SD half's rest (0x180_0000..0x1C0_0000) holds a 2 MB block next to the 8 MB one, but no 4 MB block
        let refused = reaper::start_with(d.l, 0, NAMES[0], IMAGES[0], [0; 4], heap_grant(4 << 20, Origin::Sd));
        let budget = refused == Err(reaper::StartError::HeapBudget);
        let sys = d.start_with(0, NAMES[0], [0; 4], heap_grant(SYS_HEAP_MAX, Origin::System));
        // while both ran: the workers (place 0 restarted), plus the rogue's two blocks and its 8 MB and the 4 MB heap block
        let during = reaper::mem();
        let held = Mem { bytes: m1.bytes + QUOTA + (SD_HEAP_MAX + SYS_HEAP_MAX) as usize, blocks: m1.blocks + 4 };
        let ended = stop(d, 0) && stop(d, ROGUE);
        let back = d.start(0, NAMES[0], [0; 4]);
        let m = reaper::mem();
        let ok = made_room && sd && budget && sys && during == held && ended && back && m == m1;
        record(
            t,
            "life.heap_sd",
            Some(ok && d.residents_alive()),
            format_args!(
                "SD rogue {} KB started {sd}; a second SD grant: {refused:?}; system {} KB grant started {sys}; mem \
                 while both ran {} KB in {} blocks; ended {ended}; workers back {back}; after {} KB in {}",
                SD_HEAP_MAX / 1024,
                SYS_HEAP_MAX / 1024,
                during.bytes / 1024,
                during.blocks,
                m.bytes / 1024,
                m.blocks
            ),
        );
    }

    /// Kill every worker, wait for their reaps, end the stage: the memory counters are back at the boot value and the book
    /// is settled (every life that began was reaped).
    fn stop(t: &mut Tally, d: &mut Driver, m0: Mem) {
        begin("life.stop");
        d.freed = 0;
        let all = (1 << WORKERS) - 1;
        let killed = (0..WORKERS).all(|i| d.kill(i));
        let reaped = d.wait(STEP_MS * 4, |d| d.freed & all == all);
        // Nothing alive on core 1 now: it sleeps in `wait_ready`, where the doorbell rows wake it (#659 phase 2e).
        if killed && reaped {
            crate::bringup_ipi::run(t, d.l);
        }
        let seq = d.l.next_seq();
        let sent = d.l.ctl_send(Msg { op: smp::OP_STOP, seq, a: [0; 6] }, after_ms(100));
        let left = d.wait(STEP_MS, |d| d.done.is_some());
        let m = reaper::mem();
        let c = reaper::counters();
        let outcome = d.done.map_or(u32::MAX, |a| a[0]);
        record(
            t,
            "life.stop",
            Some(killed && reaped && sent && left && outcome == DONE && m == m0 && reaper::settled()),
            format_args!(
                "stage {outcome} (0 = done), mem {} KB in {} blocks (boot {} KB in {}); started {} exits {} faults {} kills \
                 {} reaped {} refused {} dirty {}",
                m.bytes / 1024,
                m.blocks,
                m0.bytes / 1024,
                m0.blocks,
                c.started,
                c.exits,
                c.faults,
                c.kills,
                c.reaped,
                c.refused,
                c.dirty_reaps
            ),
        );
    }

    /// `stage` reply a[0].
    const DONE: u32 = 0;
    const TIMED_OUT: u32 = 1;
    const NOT_PREPARED: u32 = 3;

    /// Set on core 1 around `stage`'s task_run: `leave` refuses to task_leave outside it.
    static IN_LIFE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    /// Core 1, on OP_LIFE: run the table core 0 filled until OP_STOP with no process alive, or `deadline_ms`. Core 0's
    /// control requests are taken at every trap meanwhile. Reply a = [outcome, ticks, idle wakeups, 0, 0, 0].
    pub fn stage(deadline_ms: u32) -> [u32; 6] {
        if hw::trap::mintstatus() != 0 || (hw::trap::mcause() >> 16) & 0xFF != 0 {
            return [NOT_PREPARED, 0, 0, 0, 0, 0];
        }
        smp::uninhibit_mcycle();
        let (mtvec, mscratch) = (hw::trap::mtvec() as usize, csr::mscratch());
        let ctx = {
            // SAFETY: core 0 handed this table over with OP_LIFE and touches it again only after the reply; the only
            // reference on this hart. The borrow ends before task_run, whose traps take their own.
            let k = unsafe { sched::this() };
            if k.sup != Supervisor::Life || k.procs[k.current].state != State::Ready {
                return [NOT_PREPARED, 0, 0, 0, 0, 0];
            }
            k.deadline = Some(hw::clint::mtime() + crate::timebase::us_to_ticks(deadline_ms as u64 * 1000));
            // mscratch = 0 before the vector: MIE is clear here, so nothing traps in between.
            csr::clear_mscratch();
            csr::set_mtvec(trap::task_trap_entry as *const () as usize | platform::MTVEC_MODE);
            platform::timer_init();
            let ctx = sched::schedule_current(k);
            csr::mstatus_return_to_user();
            trap::check_return(k, ctx);
            ctx
        };
        IN_LIFE.store(true, core::sync::atomic::Ordering::Relaxed);
        // Code core 0 loaded since this hart last ran must be fetched fresh: fence.i on the fetching hart.
        // SAFETY: fence.i only orders this hart's instruction fetch after earlier stores.
        unsafe { core::arch::asm!(".option push", ".option arch, +zifencei", "fence.i", ".option pop") };
        let depth = crate::global::trap_depth();
        // SAFETY: ctx is process 0's context from the loader: MPP = U, its view loaded and checked, the vector and the
        // tick are this hart's. Control comes back only through task_leave (`leave`).
        let outcome = unsafe { trap::task_run(ctx) } as u32;
        crate::global::restore_trap_depth(depth);
        IN_LIFE.store(false, core::sync::atomic::Ordering::Relaxed);
        platform::timer_stop();
        csr::set_mtvec(mtvec);
        csr::set_mscratch(mscratch);
        // SAFETY: the stage is over, no trap handler borrow is live (task_leave dropped those frames).
        let k = unsafe { sched::this() };
        [outcome, k.ticks as u32, k.idle_wakeups, 0, 0, 0]
    }

    /// The stage's supervisor after every trap on core 1: prod's (control, replies, end reports), plus the stage's end.
    pub fn poll(k: &mut Kernel) {
        crate::loader::control(k);
        crate::forward::drain(k);
        let reported = sched::report_ends(k);
        if lichen_kcore::sched::past_deadline(hw::clint::mtime(), k.deadline) {
            leave(TIMED_OUT);
        }
        if k.stop && reported && !k.procs.iter().any(|p| p.state.alive()) {
            leave(DONE);
        }
    }

    /// Nothing is Ready: wait in `wfi` for core 0's next request, as prod does.
    pub fn nothing_runnable(k: &mut Kernel) {
        sched::wait_ready(k, poll);
    }

    fn leave(outcome: u32) -> ! {
        if !IN_LIFE.load(core::sync::atomic::Ordering::Relaxed) || smp::hartid() != 1 {
            platform::enter_fatal();
            crate::kprintln!("life: stage end outside core 1's stage: halting");
            platform::exit(5);
        }
        // Every view dropped so far is published before core 1 leaves: core 0 reaps after the reply.
        crate::pmp::ack_drops();
        // SAFETY: on core 1 inside `stage`'s task_run (IN_LIFE, checked above): task_kctx[1] holds `stage`'s frame.
        unsafe { trap::task_leave(outcome as usize) }
    }
}
