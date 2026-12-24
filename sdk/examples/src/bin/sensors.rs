//! The sensor bench tool (#771): prints the air's temperature, pressure and humidity once a second for 40 s, then the
//! service's history (one sample every 5 minutes, three hours of them). It needs no capability: any app may read the sensors.
//!
//! The kernel measures every 5 s, so about five lines in a row show the same `seq`. Each line: `sensors: t=<s> seq=<n>
//! age_ms=<since the measurement began> temp_mc=<..> pa=<..> rh_pm=<tenths of a percent>`, `none` for a value that is not
//! valid. It ends `sensors: RESULT PASS` when
//! - an app without `SETTINGS_WRITE` was refused the temperature offset,
//! - 200 reads in a row gave the sample that was there (or the next one, once),
//! - at least six samples came, each with all three values, and never an older one after a newer,
//! - the history has a sample, none newer than the last one read, and each at least 290 s after the one before.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::sensor::{valid, EnvReading, Sensors};
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "sensors",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::SENSOR]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

const RUN_S: u64 = 40;
const BURST: usize = 200;
const SAMPLES_MIN: u32 = 6;
const HISTORY_GAP_US: u64 = 290_000_000;
const AIR: u32 = valid::TEMP | valid::PRESSURE | valid::HUMIDITY;

/// A value, or `none` when its valid bit is clear.
struct Shown<T>(Option<T>);
impl<T: core::fmt::Display> core::fmt::Display for Shown<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match &self.0 {
            Some(v) => write!(f, "{v}"),
            None => f.write_str("none"),
        }
    }
}

fn line(what: &str, now_us: u64, e: &EnvReading) {
    println!(
        "sensors: {what} seq={} age_ms={} temp_mc={} pa={} rh_pm={}",
        e.seq,
        now_us.saturating_sub(e.mono_us) / 1000,
        Shown(e.temp_mc_valid()),
        Shown(e.pressure_pa_valid()),
        Shown(e.humidity_pm_valid())
    );
}

/// Says what went wrong and is false.
fn fail(why: &str) -> bool {
    println!("sensors: {why}");
    false
}

fn run() -> Result<bool> {
    let mut s = Sensors::connect(Sys)?;
    let clock = Clock(Sys);
    let i = s.info()?;
    println!(
        "sensors: air {:?} every {} ms, offset {} mC; motion {:?}",
        i.env.state, i.env.min_interval_ms, i.offset_mc, i.motion.state
    );
    if s.calibrate(1000) != Err(Error::PERM) {
        return Ok(fail("the offset was not refused"));
    }
    let start = clock.now()?.as_micros();
    let (mut first, mut last) = (None::<EnvReading>, None::<EnvReading>);
    let mut ok = true;
    for t in 0..RUN_S {
        let now = clock.now()?.as_micros();
        match s.read_env() {
            Ok(e) => {
                println!("sensors: t={}", now.saturating_sub(start) / 1_000_000);
                line("now", now, &e);
                ok &= e.valid & AIR == AIR || fail("a value is missing");
                ok &= last.is_none_or(|l| if e.seq == l.seq { e == l } else { e.seq > l.seq })
                    || fail("not the same or a newer sample");
                first = first.or(Some(e));
                last = Some(e);
            }
            // the first sample comes about 10 s after the badge started
            Err(Error::AGAIN) if last.is_none() => println!("sensors: t={t} no sample yet"),
            Err(e) => return Err(e),
        }
        if t == RUN_S / 2 {
            ok &= burst(&mut s, &clock)?;
        }
        clock.sleep(Duration::from_secs(1))?;
    }
    let (Some(first), Some(last)) = (first, last) else { return Ok(fail("no sample at all")) };
    ok &= last.seq - first.seq + 1 >= SAMPLES_MIN || fail("too few samples");
    Ok(history(&mut s, &clock, &last)? && ok)
}

/// Reads as fast as it can: the service answers from memory, so the sample stays the same.
fn burst(s: &mut Sensors, clock: &Clock) -> Result<bool> {
    let t0 = clock.now()?.as_micros();
    let from = s.read_env()?.seq;
    let mut to = from;
    for _ in 0..BURST {
        to = s.read_env()?.seq;
    }
    println!("sensors: {BURST} reads in {} us, seq {from} to {to}", clock.now()?.as_micros() - t0);
    Ok(to - from <= 1 || fail("reading fast made it measure"))
}

fn history(s: &mut Sensors, clock: &Clock, last: &EnvReading) -> Result<bool> {
    let (mut before, mut n, mut ok) = (None::<EnvReading>, 0, true);
    loop {
        let page = s.history(before.map_or(0, |e| e.seq))?;
        let newest = before;
        for e in page.iter() {
            line("history", clock.now()?.as_micros(), &e);
            ok &= before.is_none_or(|b| e.mono_us >= b.mono_us + HISTORY_GAP_US);
            before = Some(e);
            n += 1;
        }
        if before == newest {
            break;
        }
    }
    println!("sensors: {n} in the history");
    // a sample may have come since the last read
    Ok((ok && before.is_some_and(|e| e.seq <= last.seq + 1)) || fail("the history is not five minutes apart"))
}

fn main(_: Args) -> Result<()> {
    let ok = run().unwrap_or_else(|e| {
        println!("sensors: {e:?}");
        false
    });
    println!("sensors: RESULT {}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::INVAL)
    }
}
entry!(main);
