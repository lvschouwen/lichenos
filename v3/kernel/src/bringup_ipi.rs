//! The doorbell rows (#659 phase 2e, review-659 M2), check-b, inside the lifecycle stage once every worker is reaped:
//! core 1 has nothing alive and sleeps in `sched::wait_ready`, as prod's core 1 does with every app blocked or ended.
//!   ipi.route  both harts' boot probes held (`smp::doorbell`): route read back, the line rose and dropped.
//!   ipi.wake   core 0 sleeps in `wfi` on its own doorbell, its 1 ms tick as the backstop, as prod's `serve` does. Each
//!              round sends OP_SNAP (core 0 rings core 1), core 1 wakes, answers and rings back, core 0 wakes. Without
//!              the doorbells each round waits for core 1's next tick (0 to 1 ms); with them it must stay far under one.
//!              Core 1's counters (`smp::IDLE`) must show the doorbell wakes, and its tick going on meanwhile
//!              (its heartbeat in prod, `health`). The detail carries both cores' idle counters over the row.
//!   PERF kernel.ipi_rtt  that round trip, both harts asleep, in mtime ticks (mtime runs at the CPU clock at 360 MHz).
//!              Not in perf/targets.toml yet (every entry there needs a target; measure first): the report lists it as
//!              ignored.
use crate::bringup::{begin, record};
use crate::platform::{self, hw};
use crate::smp::{self, Link, Msg, REPLY};
use lichen_kcore::check::Tally;
use lichen_kcore::ipi::Probe;
use lichen_kcore::perf;

const ROUNDS: usize = 64;
/// A round slower than this did not come from the doorbells: a quarter of the tick that would otherwise end it.
const BOUND_US: u64 = 250;
/// How long the row sleeps afterwards with nothing sent, so core 1's tick wakes show its heartbeat goes on.
const HOLD_MS: u64 = 5;
/// The ticks core 1 must take in HOLD_MS (5 at 1 ms; the slack covers the edges).
const HOLD_TICKS: u32 = 3;

pub fn run(t: &mut Tally, l: &mut Link) {
    begin("ipi.route");
    let (p0, p1) = (smp::doorbell(0), smp::doorbell(1));
    record(
        t,
        "ipi.route",
        Some(p0 == Probe::Ok && p1 == Probe::Ok),
        format_args!("doorbell probe core 0 {p0:?}, core 1 {p1:?} (Ok: routed, rose on a ring, dropped on the clear)"),
    );
    if p0 != Probe::Ok || p1 != Probe::Ok {
        return;
    }
    begin("ipi.wake");
    let i1 = smp::IDLE[1].read();
    let w0 = smp::IDLE[0].read().wakes;
    platform::timer_init();
    l.sleep_on_bell(true);
    let mut c0 = C0Idle::default();
    let mut rtt = [0u32; ROUNDS];
    let mut ok = 0;
    for (n, r) in rtt.iter_mut().enumerate() {
        let Some(ticks) = round(l, n, &mut c0) else { break };
        *r = u32::try_from(ticks).unwrap_or(u32::MAX);
        ok += 1;
    }
    let ticks0 = hold(l, &mut c0);
    l.sleep_on_bell(false);
    platform::timer_stop();
    let (c, w) = (smp::IDLE[1].read(), smp::IDLE[0].read().wakes);
    let c1_bell = c.wakes.bell.wrapping_sub(i1.wakes.bell);
    let c1_ticks = c.ticks.wrapping_sub(ticks0);
    let c0_bell = w.bell.wrapping_sub(w0.bell);
    let hz = crate::timebase::hz();
    let v = &mut rtt[..ok];
    let max = v.iter().copied().max().unwrap_or(u32::MAX);
    let (med, p95) = perf::median_p95(v).unwrap_or((0, 0));
    let us = |x: u32| perf::Us100(perf::cycles_to_us100(x, hz));
    let bound = crate::timebase::us_to_ticks(BOUND_US);
    record(
        t,
        "ipi.wake",
        Some(
            ok == ROUNDS
                && (max as u64) < bound
                && c1_bell >= ROUNDS as u32
                && c0_bell >= ROUNDS as u32
                && c1_ticks >= HOLD_TICKS
                && !c.wakes.masked
                && !w.masked,
        ),
        format_args!(
            "{ok} of {ROUNDS} OP_SNAP round trips with both cores in wfi: max {} us (bound {BOUND_US}), median {}; \
             doorbell wakes core 1 {c1_bell}, core 0 {c0_bell}; core 1 ticks in the last {HOLD_MS} ms idle {c1_ticks} (want \
             {HOLD_TICKS}+), held core 1 {} core 0 {}, masked {} {}; idle core 1 {} Kcycles {} wakes ({} tick, {} other), core 0 {} Kcycles {} wakes ({} tick)",
            us(max),
            us(med),
            c.wakes.held,
            w.held,
            c.wakes.masked,
            w.masked,
            c.idle_kcycles.wrapping_sub(i1.idle_kcycles),
            c.wakes.tick.wrapping_add(c.wakes.bell).wrapping_add(c.wakes.other).wrapping_sub(
                i1.wakes.tick.wrapping_add(i1.wakes.bell).wrapping_add(i1.wakes.other)
            ),
            c.wakes.tick.wrapping_sub(i1.wakes.tick),
            c.wakes.other.wrapping_sub(i1.wakes.other),
            c0.cycles >> 10,
            c0.wakes,
            c0.ticks
        ),
    );
    crate::kprintln!(
        "PERF kernel.ipi_rtt median_us={} p95_us={} max_us={} n={ok} median_ticks={med} mtime_hz={hz}",
        us(med),
        us(p95),
        us(max)
    );
}

/// One OP_SNAP round trip with core 0 asleep between looks, as `serve` sleeps: mtime ticks, or None after the
/// backstop deadline (the control queue had no room, or no reply came).
fn round(l: &mut Link, n: usize, c0: &mut C0Idle) -> Option<u64> {
    let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(20_000);
    let seq = l.next_seq();
    let t0 = hw::clint::mtime();
    if !l.ctl_send(Msg { op: smp::OP_SNAP, seq, a: [n as u32 % 8, 0, 0, 0, 0, 0] }, deadline) {
        return None;
    }
    loop {
        // `try_recv` clears core 0's doorbell (the reply queue's ring) before its last look; the control reply
        // rings the same doorbell after its push, so a reply that comes after this pass ends the wfi below.
        while let Some(m) = l.try_recv() {
            if m.op & REPLY == 0 {
                crate::services::request(l, m);
            } else {
                l.drop_stale();
            }
        }
        if let Some(m) = l.ctl_recv() {
            if m.op == smp::OP_SNAP | REPLY && m.seq == seq {
                return Some(hw::clint::mtime() - t0);
            }
            continue;
        }
        if hw::clint::mtime() >= deadline {
            return None;
        }
        sleep(c0);
    }
}

/// Core 0's side of the idle counters over the row (its doorbell wakes are `Link::wakes`).
#[derive(Default)]
struct C0Idle {
    /// mcycle in `wfi`.
    cycles: u64,
    wakes: u32,
    ticks: u32,
}

/// Core 0's wfi with its tick as the backstop (MIE is clear: nothing is taken, the pending line only ends the wait).
/// The tick keeps running and is rearmed only when it is pending, whatever else ended the wait.
fn sleep(c0: &mut C0Idle) {
    let t0 = smp::cycles();
    hw::trap::wfi();
    c0.cycles += smp::cycles().wrapping_sub(t0) as u64;
    c0.wakes += 1;
    if hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize)[0] & 1 != 0 {
        platform::timer_rearm();
        c0.ticks += 1;
    }
}

/// HOLD_MS with nothing sent, core 0 asleep as in `round`. Returns core 1's tick count before it.
fn hold(l: &mut Link, c0: &mut C0Idle) -> u32 {
    let before = smp::IDLE[1].read().ticks;
    let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(HOLD_MS * 1000);
    while hw::clint::mtime() < deadline {
        while let Some(m) = l.try_recv() {
            if m.op & REPLY == 0 {
                crate::services::request(l, m);
            }
        }
        sleep(c0);
    }
    before
}
