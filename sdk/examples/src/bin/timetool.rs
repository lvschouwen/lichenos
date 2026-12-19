//! The clock bench tool (#764): reads the wall clock and the time-sync outcome once a second and prints them, for the bench
//! owner to watch the net service's SNTP sync (#872) set the clock after the network is up. It needs no capability: any app may
//! read the clock (`TIME_GET`) and the last outcome (`TIME_SYNC`). It never sets the clock.
//!
//! Each line: `timetool: t=<s> state=<Unknown|Estimated|Trusted> source=<..> utc_s=<unix seconds|none> unc_ms=<..> sync=<..>
//! age_s=<..>`; `<s>` is the monotonic seconds since the run began. The run ends after the first line with `state` known and
//! `sync=Set` or `Kept` (`timetool: RESULT PASS`; `Kept` is a later pass over a clock that already agrees), or after 120 s
//! without (`RESULT FAIL`). A monotonic clock that goes backwards is a `RESULT FAIL` at once.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::system::{ClockState, SyncOutcome, System};
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Result, Sys};

const SPEC: Spec = Spec {
    name: "timetool",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::SYSTEM]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

const RUN_S: u64 = 120;

fn run() -> Result<bool> {
    let mut sys = System::connect(Sys)?;
    let clock = Clock(Sys);
    let start = clock.now()?.as_micros();
    let mut last_mono = start;
    loop {
        let wall = sys.time()?;
        let sync = sys.time_sync()?;
        let mono = clock.now()?.as_micros();
        let t = mono.saturating_sub(start) / 1_000_000;
        match wall.utc_us() {
            Some(u) => println!(
                "timetool: t={t} state={:?} source={:?} utc_s={} unc_ms={} sync={:?} age_s={}",
                wall.state,
                wall.source,
                u / 1_000_000,
                wall.uncertainty_us / 1000,
                sync.outcome,
                sync.age_s
            ),
            None => println!(
                "timetool: t={t} state={:?} source={:?} utc_s=none sync={:?} age_s={}",
                wall.state, wall.source, sync.outcome, sync.age_s
            ),
        }
        if mono < last_mono {
            println!("timetool: monotonic clock went backwards");
            return Ok(false);
        }
        if wall.state != ClockState::Unknown && matches!(sync.outcome, SyncOutcome::Set | SyncOutcome::Kept) {
            return Ok(true);
        }
        if t >= RUN_S {
            return Ok(false);
        }
        last_mono = mono;
        clock.sleep(Duration::from_secs(1))?;
    }
}

fn main(_: Args) -> Result<()> {
    let ok = run().unwrap_or(false);
    println!("timetool: RESULT {}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(lichen_sdk::Error::INVAL)
    }
}
entry!(main);
