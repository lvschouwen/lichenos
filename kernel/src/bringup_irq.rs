//! Peripheral interrupts on core 0 (#628, check-a, after the gate rows): real sources through the interrupt matrix to
//! a CLIC line of core 0, delivered by `irq::poll` to a service (the bench owner, `irq::BENCH`) the way prod's serve
//! loop delivers them: `wfi` with MIE clear, a dispatch after the wake, the service clears its peripheral and acks.
//! - `irq.sweep`: `irq::init` leaves no source routed but the doorbells, and core 1's matrix only its own;
//! - `irq.timer`: SYSTIMER comparator 2, `ALARMS` one-shot alarms, each delivered once, the line held masked while the
//!   cause stood and the service had not acked; raise-to-poll p50 / p99 / max and the worst wake pass (#628);
//! - `irq.gpio`: real pad edges on GPIO23 from its own pull flipping, both directions. Nothing is driven, and the pad
//!   is free: the M.2 module's PCB netlist marks it `unconnected-(U2A-GPIO23-Pad25)` (why2025-badge-hardware,
//!   M2/badgeM2Card.kicad_pcb), and no v2 or v3 driver names it;
//! - `irq.spurious`: a line routed and enabled behind the table's back is masked and counted, and wakes core 0 no more;
//! - `irq.storm`: an owner that acks without clearing its cause gets at most `STORM_LIMIT` + 1 deliveries a window;
//! - `irq.clean`: after the rows nothing is routed but the doorbells and no peripheral line is enabled.
//!
//! A 1 ms CLINT backstop wakes every `wfi`, so a line that never fires costs a row its deadline, not the run.
use crate::bringup::{begin, record};
use crate::irq::{self, BENCH};
use crate::platform::{self, hw};
use core::sync::atomic::{AtomicU32, Ordering};
use hw::gpio::{self, IntType, Pad};
use hw::intmtx::{self, src, Core};
use hw::systimer_alarm as alarm;
use lichen_kcore::check::Tally;
use lichen_kcore::irq::{self as k, Latency, Summary, Trigger, EXT_BASE, STORM_LIMIT};

/// GPIO23: not connected on the module (see the module doc); IO_MUX function 1 is GPIO.
const PIN: u32 = 23;
const PRIO: u8 = 3;
/// How long a row waits for one delivery.
const WAIT_US: u64 = 20_000;
/// The alarm's distance from now: 200 us at 16 MHz.
const ALARM_TICKS: u64 = 200 * 16;
/// Alarms and pad flips per row: enough for a p99 that is not the maximum.
const ALARMS: usize = 128;
const FLIPS: usize = 128;
/// Latency bounds of the timer and pad rows (rev-628d L2), in SYSTIMER ticks: p99 within 200 us (the path measured
/// 6.6 to 8.1 us at d152e397, a tick rescue is ~1 ms), and a delivery slower than 50 us whose wake had the tick
/// pending was the backstop's, not the line's.
const P99_MAX_TICKS: u32 = 200 * 16;
const SLOW_TICKS: u32 = 50 * 16;
/// At least this long between pad flips: 125 us, at most 8 a millisecond, under `STORM_LIMIT` (16), so the latency
/// rows measure delivery and never the storm throttle.
const FLIP_GAP_TICKS: u64 = 125 * 16;
/// The production clock the check image switches to before these rows (`bringup::clock`).
const CPU_MHZ: u32 = 360;
/// The line the spurious row routes behind the table's back: external 31, which the table hands out last.
const STRAY_ID: usize = EXT_BASE + 31;

pub fn run(t: &mut Tally) {
    begin("irq");
    let line7 = hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize);
    platform::timer_init();
    sweep(t);
    timer(t);
    gpio_row(t);
    spurious(t);
    storm(t);
    // The backstop off again unless the tick was on before (a check build's mtrap tick owns line 7 otherwise).
    hw::clic::set_enabled(lichen_kcore::trap::IRQ_MTIMER as usize, line7[1] & 1 != 0);
    if line7[1] & 1 == 0 {
        hw::clint::disarm();
    }
    clean(t);
}

/// Sources routed in `core`'s matrix other than `doorbell`.
fn foreign(core: Core, doorbell: u8) -> u32 {
    let mut m = intmtx::routed(core);
    m[doorbell as usize / 32] &= !(1 << (doorbell % 32));
    m.iter().map(|w| w.count_ones()).sum()
}

fn sweep(t: &mut Tally) {
    let Ok(s) = irq::init() else {
        return record(t, "irq.sweep", Some(false), format_args!("init refused: a line was claimed before it"));
    };
    let (c0, c1) = (foreign(Core::C0, src::FROM_CPU0), foreign(Core::C1, src::FROM_CPU1));
    let bell1 = intmtx::map(Core::C1, src::FROM_CPU1 as usize);
    // rev-628 L3: a second sweep with a line claimed is refused and leaves the route alone.
    let refused = match irq::claim(src::SYSTIMER_TARGET2, BENCH, Trigger::Level, PRIO) {
        Ok(id) => {
            let r = irq::init().is_err() && intmtx::map(Core::C0, src::SYSTIMER_TARGET2 as usize) == id as u32;
            r & irq::release(id, BENCH).is_ok()
        }
        Err(_) => false,
    };
    record(
        t,
        "irq.sweep",
        Some(c0 == 0 && c1 == 0 && bell1 == hw::core1::DOORBELL_LINE as u32 && refused),
        format_args!(
            "stale routes before: core 0 {}, core 1 {}; after: {c0} / {c1} besides the doorbells; core 1's doorbell on \
             id {bell1}: core 1 has no peripheral line; a sweep with a line claimed refused: {refused}",
            s.stale[0], s.stale[1]
        ),
    );
}

/// The wake loop's own cost: the longest pass from a `wfi` return to the next `wfi` (poll, take, rearm), in cycles.
/// In prod the serve loop's pass adds every service's poll to it (docs/irq.md).
static WORST_PASS: AtomicU32 = AtomicU32::new(0);

/// Wake by wake until `id` is delivered to the bench owner or the deadline passes. Returns the SYSTIMER stamp taken
/// right after the `poll` that delivered it (a row's raise-to-poll latency is that stamp minus the raise) and whether
/// the backstop tick was pending at that wake, read before the rearm drops it, as `serve` reads it for `idle_wake`.
fn wait_for(id: usize) -> Option<(u64, bool)> {
    let t0 = crate::timebase::now_us();
    loop {
        hw::trap::wfi();
        let c0 = crate::csr::mcycle() as u32;
        let tick = hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize)[0] & 1 != 0;
        irq::poll();
        let at = alarm::now();
        let got = irq::take(BENCH) & (1 << (id - EXT_BASE)) != 0;
        platform::timer_rearm();
        WORST_PASS.fetch_max((crate::csr::mcycle() as u32).wrapping_sub(c0), Ordering::Relaxed);
        if got {
            return at.map(|a| (a, tick));
        }
        if crate::timebase::now_us() - t0 > WAIT_US {
            return None;
        }
    }
}

/// SYSTIMER ticks (16 MHz) to nanoseconds.
const fn ns(ticks: u32) -> u64 {
    ticks as u64 * 125 / 2
}

/// "p50 .. ns p99 .. ns max .. ns (n ..)" of raise-to-poll samples in SYSTIMER ticks, and the worst wake pass.
struct Lat(Option<Summary>);
impl core::fmt::Display for Lat {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let w = WORST_PASS.load(Ordering::Relaxed);
        match self.0 {
            Some(s) => {
                write!(f, "raise to poll p50 {} ns p99 {} ns max {} ns (n {})", ns(s.p50), ns(s.p99), ns(s.max), s.n)?
            }
            None => write!(f, "raise to poll: no samples")?,
        }
        write!(f, "; worst wake pass {w} cycles ({} ns at {CPU_MHZ} MHz)", w as u64 * 1000 / CPU_MHZ as u64)
    }
}

/// The line is masked in the CLIC and in the table.
fn masked(id: usize) -> bool {
    hw::clic::line(id)[1] & 1 == 0 && irq::route(id).is_some_and(|r| !r.enabled)
}

fn timer(t: &mut Tally) {
    let id = match irq::claim(src::SYSTIMER_TARGET2, BENCH, Trigger::Level, PRIO) {
        Ok(id) => id,
        Err(e) => return record(t, "irq.timer", Some(false), format_args!("claim refused: {e:?}")),
    };
    WORST_PASS.store(0, Ordering::Relaxed);
    let storms0 = irq::stats().storms;
    let (mut got, mut held, mut lat, mut rescued) = (0u32, true, Latency::<ALARMS>::new(), 0u32);
    for _ in 0..ALARMS {
        let Some(now) = alarm::now() else { break };
        let target = now + ALARM_TICKS;
        alarm::arm(target);
        let _ = irq::ack(id, BENCH);
        let Some((at, tick)) = wait_for(id) else { break };
        let l = at.saturating_sub(target).min(u32::MAX as u64) as u32;
        rescued += k::rescued(tick, l, SLOW_TICKS) as u32;
        lat.push(l);
        // Before the clear the source still stands: the line must stay masked, and a poll must not deliver it again.
        held &= alarm::fired() && masked(id) && irq::poll() == 0 && irq::take(BENCH) == 0;
        alarm::clear();
        got += 1;
    }
    alarm::disarm();
    let storms = irq::stats().storms - storms0;
    let freed = irq::release(id, BENCH).is_ok() && intmtx::map(Core::C0, src::SYSTIMER_TARGET2 as usize) == 0;
    let sum = lat.summary();
    let fast = k::latency_ok(sum, rescued, P99_MAX_TICKS);
    record(
        t,
        "irq.timer",
        Some(got == ALARMS as u32 && held && storms == 0 && fast && freed),
        format_args!(
            "source {} on id {id}: {got} of {ALARMS} alarms delivered, {}; {rescued} rescued by the tick, p99 within \
             {} us: {fast}; held masked until acked: {held}; storm windows {storms}; released: {freed}",
            src::SYSTIMER_TARGET2,
            Lat(sum),
            P99_MAX_TICKS / 16
        ),
    );
}

fn pad(pull: gpio::Pull) {
    let _ = gpio::configure_pad(PIN, Pad { input: true, pull, drive: gpio::Drive::Cap2 });
}

fn gpio_row(t: &mut Tally) {
    let Ok(mux0) = gpio::pad_raw(PIN) else {
        return record(t, "irq.gpio", Some(false), format_args!("GPIO{PIN} is not routable"));
    };
    pad(gpio::Pull::Down);
    hw::uart::spin(200_000); // the pad settles at its pull before the interrupt is armed
    let level0 = gpio::level_in(PIN);
    let _ = gpio::set_irq(PIN, IntType::AnyEdge);
    let id = match irq::claim(src::GPIO_INTR0, BENCH, Trigger::Level, PRIO) {
        Ok(id) => id,
        Err(e) => {
            let _ = gpio::set_irq(PIN, IntType::Off);
            let _ = gpio::set_pad_raw(PIN, mux0);
            return record(t, "irq.gpio", Some(false), format_args!("claim refused: {e:?}"));
        }
    };
    let _ = irq::ack(id, BENCH);
    WORST_PASS.store(0, Ordering::Relaxed);
    let storms0 = irq::stats().storms;
    let (mut got, mut levels, mut lat, mut rescued) = ([0u32; 2], [0u32; 2], Latency::<FLIPS>::new(), 0u32);
    for i in 0..FLIPS {
        let up = i % 2 == 0;
        // Paced under the storm limit (bench d152e397: back-to-back flips ran ~60 per ms, the line was throttled and
        // those samples measured the window, ~984 us, not the delivery path).
        let since = alarm::now().unwrap_or(0);
        while alarm::now().is_some_and(|n| n.saturating_sub(since) < FLIP_GAP_TICKS) {}
        let raised = alarm::now().unwrap_or(0);
        pad(if up { gpio::Pull::Up } else { gpio::Pull::Down });
        let at = wait_for(id);
        // The service: which pin, then clear it at the GPIO block, then ack the line.
        if let Some((at, tick)) = at.filter(|_| gpio::irq_pending(PIN)) {
            got[up as usize] += 1;
            levels[up as usize] += (gpio::level_in(PIN) == up) as u32;
            let l = at.saturating_sub(raised).min(u32::MAX as u64) as u32;
            rescued += k::rescued(tick, l, SLOW_TICKS) as u32;
            lat.push(l);
        }
        // Past the edge (a pull flip settles in well under 1 us) before the clear, so one flip is one delivery.
        hw::uart::spin(2_000);
        gpio::irq_clear(PIN);
        let _ = irq::ack(id, BENCH);
    }
    let _ = gpio::set_irq(PIN, IntType::Off);
    let freed = irq::release(id, BENCH).is_ok();
    let _ = gpio::set_pad_raw(PIN, mux0);
    let half = FLIPS as u32 / 2;
    let storms = irq::stats().storms - storms0;
    let sum = lat.summary();
    let fast = k::latency_ok(sum, rescued, P99_MAX_TICKS);
    let ok = got == [half, half] && levels == [half, half] && storms == 0 && fast && freed;
    record(
        t,
        "irq.gpio",
        Some(ok),
        format_args!(
            "GPIO{PIN} pull flips, source {} on id {id}: level at pull-down {}; delivered {} of {half} rising, {} of \
             {half} falling, pad level as pulled {} / {}; {} (raise = the pull write); {rescued} rescued by the \
             tick, p99 within {} us: {fast}; storm windows {storms}; released: {freed}",
            src::GPIO_INTR0,
            level0 as u8,
            got[1],
            got[0],
            levels[1],
            levels[0],
            Lat(sum),
            P99_MAX_TICKS / 16
        ),
    );
}

fn spurious(t: &mut Tally) {
    let before = irq::stats().spurious;
    hw::clic::configure(STRAY_ID, hw::clic::ATTR_M_LEVEL, lichen_kcore::irq::ctl(PRIO));
    let routed = intmtx::route(src::FROM_CPU2 as usize, STRAY_ID);
    let raised = intmtx::soft_source(true);
    hw::clic::set_enabled(STRAY_ID, true);
    let t0 = crate::timebase::now_us();
    let mut wakes = 0;
    while irq::stats().spurious == before && crate::timebase::now_us() - t0 < WAIT_US {
        hw::trap::wfi();
        irq::poll();
        platform::timer_rearm();
        wakes += 1;
    }
    let counted = irq::stats().spurious - before;
    // Still up at the source, but masked: the next waits end on the 1 ms backstop, not at once.
    let w0 = crate::timebase::now_us();
    for _ in 0..3 {
        hw::trap::wfi();
        irq::poll();
        platform::timer_rearm();
    }
    let quiet_us = crate::timebase::now_us() - w0;
    let still = hw::clic::line(STRAY_ID);
    let _ = intmtx::soft_source(false);
    intmtx::unroute(src::FROM_CPU2 as usize);
    hw::clic::clear_pending(STRAY_ID);
    record(
        t,
        "irq.spurious",
        Some(routed && raised && counted == 1 && still[0] & 1 == 1 && still[1] & 1 == 0 && quiet_us >= 1500),
        format_args!(
            "FROM_CPU2 on id {STRAY_ID}, no owner: {counted} spurious after {wakes} wakes; then ip {} ie {} and three \
             waits took {quiet_us} us (the 1 ms backstop, no wake storm)",
            still[0] & 1,
            still[1] & 1
        ),
    );
}

fn storm(t: &mut Tally) {
    let id = match irq::claim(src::SYSTIMER_TARGET2, BENCH, Trigger::Level, PRIO) {
        Ok(id) => id,
        Err(e) => return record(t, "irq.storm", Some(false), format_args!("claim refused: {e:?}")),
    };
    let storms0 = irq::stats().storms;
    alarm::arm(alarm::now().unwrap_or(0) + ALARM_TICKS);
    let _ = irq::ack(id, BENCH);
    // A broken owner: acks every delivery and never clears the alarm. Spin (no wfi) for 3.5 ms of windows.
    let (t0, mut got) = (crate::timebase::now_us(), 0u32);
    while crate::timebase::now_us() - t0 < 3_500 {
        irq::poll();
        if irq::take(BENCH) != 0 {
            got += 1;
            let _ = irq::ack(id, BENCH);
        }
    }
    alarm::disarm();
    let storms = irq::stats().storms - storms0;
    let freed = irq::release(id, BENCH).is_ok();
    // 3.5 ms touch at most 5 windows (a partial one at each end).
    let cap = 5 * (STORM_LIMIT as u32 + 1);
    record(
        t,
        "irq.storm",
        Some(got > STORM_LIMIT as u32 && got <= cap && storms >= 3 && freed),
        format_args!(
            "a cause never cleared, acked every time: {got} deliveries in 3.5 ms (cap {cap}: {} a 1 ms window), {storms} \
             windows held masked",
            STORM_LIMIT + 1
        ),
    );
}

fn clean(t: &mut Tally) {
    let (c0, c1) = (foreign(Core::C0, src::FROM_CPU0), foreign(Core::C1, src::FROM_CPU1));
    let enabled = (EXT_BASE..hw::clic::LINES)
        .filter(|&id| id != hw::core1::DOORBELL_LINE && hw::clic::line(id)[1] & 1 != 0)
        .count();
    let s = irq::stats();
    record(
        t,
        "irq.clean",
        Some(c0 == 0 && c1 == 0 && enabled == 0),
        format_args!(
            "routes left {c0} / {c1} besides the doorbells, {enabled} peripheral lines enabled; delivered {} \
             spurious {} storms {}",
            s.delivered, s.spurious, s.storms
        ),
    );
}
