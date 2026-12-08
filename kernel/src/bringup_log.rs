//! The `log.stamp` row (#779): the log timeline is monotonic across the SYSTIMER -> mtime hand-over at `boot()` and the
//! #655 clock switch, and what one record's prefix costs. The bench compares the cost with the issue's expected
//! (< 5 us, a stack buffer of at most 256 B; this prefix needs `PREFIX_MAX`).
use crate::bringup::record;
use crate::console::{log_us, prefix};
use boot_core::logstamp::PREFIX_MAX;
use lichen_kcore::check::Tally;

/// Prefixes timed into a sink (no UART: the number is the formatting and the clock read, not the baud rate).
const SAMPLES: u32 = 1024;

/// Stamps taken at the three points the preamble passes: before the rate measurement (SYSTIMER only), after it (the
/// first epoch), after the clock switch (the next epoch). Each must be at least the one before.
pub struct Marks(pub u64, pub u64, pub u64);

pub fn row(t: &mut Tally, m: Marks) {
    crate::bringup::begin("log.stamp");
    let mut sink = 0u32;
    let (c0, t0) = (crate::smp::cycles(), crate::timebase::now_us());
    for _ in 0..SAMPLES {
        prefix(|b| sink = sink.wrapping_add(u32::from(b)));
    }
    let cycles = crate::smp::cycles().wrapping_sub(c0);
    core::hint::black_box(sink);
    let us = crate::timebase::now_us().saturating_sub(t0);
    let (per_record_ns, per_record_cycles) = (us * 1000 / u64::from(SAMPLES), cycles / SAMPLES);
    let Marks(a, b, c) = m;
    let now = log_us();
    let ok = a <= b && b <= c && c <= now;
    record(
        t,
        "log.stamp",
        Some(ok),
        format_args!(
            "pre_boot_us={a} after_boot_us={b} after_switch_us={c} now_us={now} cost_ns={per_record_ns} cost_cycles={per_record_cycles} buf_b={PREFIX_MAX}"
        ),
    );
}
