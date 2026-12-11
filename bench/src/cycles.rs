//! `loop` (#661): repeated runs with a verdict per cycle, each also one line in the owner's serial log
//! (`--- lichen-bench cycle 17/100 PASS boot 412 ms`). Reboot cycles hard-reset (EN) the badge into its flashed image
//! and judge each boot like `run --reset-only`; app lifecycle cycles go through the diag console (#660). A failed
//! cycle can recover the slot to a known-good image (`--recover`, which ends the loop) or just stop it
//! (`--stop-on-fail`). Power cycles are not possible from the flash host: these are system resets, never "cold boots".
use crate::benchlog;
use crate::deploy;
use crate::diag;
use crate::error::{BenchError, Result};
use crate::logparse::{self, Report};
use crate::ops::{self, RunOpts};
use crate::report::RunEntry;
use crate::transport::Transport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopOpts {
    pub cycles: u32,
    /// Judging of each cycle (its `image` must be None: a loop never rewrites the slot except to recover).
    pub run: RunOpts,
    /// Known-good image and slot, written after the first failed cycle, which also ends the loop.
    pub recover: Option<(Vec<u8>, String)>,
    pub stop_on_fail: bool,
}

fn cycle_line(i: u32, n: u32, e: &RunEntry, boot: &str) -> String {
    if e.pass() {
        format!("cycle {i}/{n} PASS{boot}")
    } else {
        format!("cycle {i}/{n} FAIL verdict={}{boot}", logparse::verdict_code(&e.problems))
    }
}

/// The cycles a loop finished, and the bench error that ended it early (the report still covers the cycles done).
#[derive(Debug, Default)]
pub struct LoopOutcome {
    pub runs: Vec<RunEntry>,
    pub error: Option<BenchError>,
}

pub fn reboot_loop(t: &mut dyn Transport, port: &str, o: &LoopOpts) -> LoopOutcome {
    let mut out = Vec::new();
    let error = reboot_cycles(t, port, o, &mut out).err();
    LoopOutcome { runs: out, error }
}

fn reboot_cycles(t: &mut dyn Transport, port: &str, o: &LoopOpts, out: &mut Vec<RunEntry>) -> Result<()> {
    let run = RunOpts { image: None, ..o.run.clone() };
    for i in 1..=o.cycles {
        let r = ops::run(t, port, &run)?;
        let boot = r.boot_note();
        let mut e = RunEntry::from_run(&format!("cycle {i}"), &r);
        let line = cycle_line(i, o.cycles, &e, &boot);
        eprintln!("loop: {line}");
        benchlog::log(t, &line);
        if !e.pass() {
            if let Some((img, slot)) = &o.recover {
                deploy::recover_image(t, port, img, slot)?;
                e.problems.push(format!("recovered {slot} to the known-good image"));
            }
        }
        // after a recovery the slot holds the known-good image: further cycles would test that, not the image under test
        let stop = !e.pass() && (o.stop_on_fail || o.recover.is_some());
        out.push(e);
        if stop {
            break;
        }
    }
    Ok(())
}

/// One `mem` collection; a lost, refused or garbled reply gives none (never an error: the loop goes on).
fn mem_now(t: &mut dyn Transport, port: &str, what: &str) -> crate::perf::Measured {
    match diag::request(t, port, &diag::Cmd::Mem) {
        Ok(mem) if mem.err.is_none() => diag::mem_metrics(&mem),
        Ok(_) => Default::default(),
        Err(e) => {
            eprintln!("loop: {what}: no mem collected ({e})");
            Default::default()
        }
    }
}

/// The memory before the first cycle: read until two reads in a row agree (boot-time processes and one-time
/// allocations have settled), lost reads retried. `None` after `BASELINE_READS` without a single usable reading.
fn settled_baseline(t: &mut dyn Transport, port: &str) -> Option<crate::perf::Measured> {
    const BASELINE_READS: u32 = 6;
    let mut last: Option<crate::perf::Measured> = None;
    for _ in 0..BASELINE_READS {
        let m = mem_now(t, port, "baseline");
        if m.is_empty() {
            continue;
        }
        if last.as_ref() == Some(&m) {
            return Some(m);
        }
        last = Some(m);
    }
    last
}

/// `polls`: how many `ps` reads each wait for the app to appear or go may take.
pub fn lifecycle_loop(t: &mut dyn Transport, port: &str, app: &str, cycles: u32, stop_on_fail: bool) -> LoopOutcome {
    let mut out = Vec::new();
    let error = lifecycle_cycles(t, port, app, cycles, stop_on_fail, &mut out).err();
    LoopOutcome { runs: out, error }
}

fn lifecycle_cycles(
    t: &mut dyn Transport,
    port: &str,
    app: &str,
    cycles: u32,
    stop_on_fail: bool,
    out: &mut Vec<RunEntry>,
) -> Result<()> {
    let start = settled_baseline(t, port);
    for i in 1..=cycles {
        let mut r = diag::lifecycle_cycle(t, port, app, i, 10)?;
        for n in &r.notes {
            eprintln!("loop: cycle {i}/{cycles} note: {n}");
            benchlog::log(t, &format!("cycle {i}/{cycles} note: {n}"));
        }
        // the memory collection after each cycle: a pool that keeps growing over the cycles is a leak to look at
        // never fatal: a lost or garbled mem reply costs this cycle its metrics, not the cycle or the loop
        let perf = mem_now(t, port, &format!("cycle {i}"));
        // memory must be back at its starting value after every cycle (#661): the first cycle that leaks fails
        // a leak judge that cannot judge fails the cycle: 100 PASS lines must never mean "not looked at"
        match (&start, perf.is_empty()) {
            (None, _) => r.problems.push("no mem baseline: leaks are not judged".into()),
            (_, true) => r.problems.push("no mem after the cycle: leaks are not judged".into()),
            (Some(s), false) => r.problems.extend(diag::leak_problems(s, &perf)),
        }
        let e = RunEntry { label: format!("cycle {i} ({app})"), report: Report::default(), problems: r.problems, perf };
        let line = cycle_line(i, cycles, &e, "");
        eprintln!("loop: {line}");
        benchlog::log(t, &format!("{line} app {app}"));
        let stop = !e.pass() && stop_on_fail;
        out.push(e);
        if stop {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logparse::default_required;
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
    const RUN_OK: &str = include_str!("../../tools/fixtures/run-ok.log");

    fn opts(cycles: u32) -> LoopOpts {
        LoopOpts {
            cycles,
            run: RunOpts {
                image: None,
                secs: 20,
                boot_secs: 10,
                console_baud: 115200,
                follow: false,
                required: default_required(),
                prod_settle: None,
                send: Vec::new(),
                reply_secs: 3,
                upload: None,
            },
            recover: None,
            stop_on_fail: false,
        }
    }

    #[test]
    fn every_cycle_resets_gets_a_verdict_and_a_log_line() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = format!("{RUN_OK}--- capture banner_ms=412 ready_ms=-\n").into_bytes();
        let r = reboot_loop(&mut b, P, &opts(3)).runs;
        assert_eq!(r.len(), 3);
        assert!(r.iter().all(RunEntry::pass));
        assert_eq!(b.resets, 3);
        assert!(!b.wrote());
        assert_eq!(b.serial_log[2], "--- lichen-bench cycle 3/3 PASS boot 412 ms");
    }

    #[test]
    fn a_failed_cycle_recovers_and_ends_the_loop() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = b"rst:0x1\n".to_vec();
        let mut o = opts(3);
        let k = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        o.recover = Some((k.clone(), "ota_0".into()));
        let r = reboot_loop(&mut b, P, &o).runs;
        assert_eq!(r.len(), 1);
        assert!(r[0].problems.iter().any(|p| p.contains("recovered ota_0")));
        assert_eq!(&b.flash[0x20000..0x20000 + k.len()], &k[..]);
        assert_eq!(b.serial_log[0], "--- lichen-bench cycle 1/3 FAIL verdict=no_banner");
    }

    #[test]
    fn a_bench_error_mid_loop_keeps_the_finished_cycles() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = RUN_OK.as_bytes().to_vec();
        b.fail_capture_after = Some(2);
        let o = reboot_loop(&mut b, P, &opts(5));
        assert_eq!(o.runs.len(), 2);
        assert!(o.runs.iter().all(RunEntry::pass));
        assert_eq!(o.error.map(|e| e.exit_code()), Some(4));
    }

    #[test]
    fn lifecycle_cycles_are_logged() {
        let mut b = FakeBadge::new(&badge_table());
        b.console = [
            "mem pools=0 procs=1\nok",
            "mem pools=0 procs=1\nok",
            "faults count=0\nok",
            "ok",
            "err reason=bad_app_name",
        ]
        .map(String::from)
        .to_vec();
        let r = lifecycle_loop(&mut b, P, "nope", 2, true).runs;
        assert_eq!(r.len(), 1);
        assert_eq!(b.serial_log, ["--- lichen-bench cycle 1/2 FAIL verdict=fail app nope"]);
        assert!(r[0].perf.is_empty(), "no mem reply, no mem metrics");
    }

    #[test]
    fn each_lifecycle_cycle_collects_mem_and_reboot_cycles_their_boot_times() {
        let mut b = FakeBadge::new(&badge_table());
        b.console = [
            "mem pools=1 procs=1\npool name=psram total=100 used=40 peak=50\nok",
            "mem pools=1 procs=1\npool name=psram total=100 used=40 peak=50\nok",
            "faults count=0\nok",
            "ok",
            "err reason=bad_app_name",
            "mem pools=1 procs=1\npool name=psram total=100 used=40 peak=50\nok",
        ]
        .map(String::from)
        .to_vec();
        let r = lifecycle_loop(&mut b, P, "nope", 1, true).runs;
        assert_eq!(r[0].perf["mem.pool.psram"]["used"], 40.0);
        let mut b = FakeBadge::new(&badge_table());
        b.console = [
            "mem pools=1 procs=1\nok",
            "mem pools=1 procs=1\nok",
            "faults count=0\nok",
            "ok",
            "err reason=bad_app_name",
            "mem pools=1 procs=1",
        ]
        .map(String::from)
        .to_vec();
        let o = lifecycle_loop(&mut b, P, "nope", 1, true);
        assert!(o.error.is_none() && o.runs.len() == 1, "a reply without its terminator keeps the cycle");
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = format!("{RUN_OK}--- capture banner_ms=412 ready_ms=-\n").into_bytes();
        let r = reboot_loop(&mut b, P, &opts(1)).runs;
        assert_eq!(r[0].perf["bench.boot"]["banner_ms"], 412.0);
    }

    /// A recorded clean lifecycle: run, show up in ps, kill, gone, no new fault; `after` is the mem reply after it.
    fn recorded_cycle(after: &str) -> Vec<String> {
        [
            "faults count=0\nok",
            "ok",
            "run app=heartbeat state=requested\nok",
            "ps count=1\nproc pid=4 name=heartbeat state=ready cycles=0\nok",
            "kill pid=4 state=requested\nok",
            "ok",
            "faults count=0\nok",
            after,
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn a_leak_fails_the_first_cycle_that_does_not_give_the_memory_back() {
        let mem = |used: u32, procs: u32| {
            format!("mem pools=1 procs={procs}\npool name=psram total=100000 used={used} peak=90000\nok")
        };
        let mut b = FakeBadge::new(&badge_table());
        let mut script = vec![mem(4096, 1), mem(4096, 1)];
        script.extend(recorded_cycle(&mem(4096, 1)));
        script.extend(recorded_cycle(&mem(8192, 1)));
        b.console = script;
        let r = lifecycle_loop(&mut b, P, "heartbeat", 2, false).runs;
        assert_eq!(r.len(), 2);
        assert!(r[0].pass(), "{:?}", r[0].problems);
        assert_eq!(r[1].problems, ["leak: mem.pool.psram used 4096 -> 8192 (grew by 4096)"]);
        assert_eq!(b.serial_log[1], "--- lichen-bench cycle 2/2 FAIL verdict=fail app heartbeat");
    }

    /// #704: rogue ends by itself, so the kill answers not_running; `after` is the mem reply after the cycle.
    fn early_exit_cycle(after: &str) -> Vec<String> {
        [
            "faults count=0\nok",
            "ps count=0\nok",
            "run app=rogue state=requested\nok",
            "ps count=1\nproc pid=9 name=rogue state=run cycles=1\nok",
            "err reason=not_running",
            "ps count=0\nok",
            "faults count=0\nok",
            after,
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn an_early_exit_passes_with_a_logged_note_only_while_mem_is_at_the_baseline() {
        let mem = |used: u32| format!("mem pools=1 procs=1\npool name=psram total=100000 used={used} peak=90000\nok");
        let mut b = FakeBadge::new(&badge_table());
        let mut script = vec![mem(4096), mem(4096)];
        script.extend(early_exit_cycle(&mem(4096)));
        script.extend(early_exit_cycle(&mem(8192)));
        b.console = script;
        let r = lifecycle_loop(&mut b, P, "rogue", 2, false).runs;
        assert!(r[0].pass(), "{:?}", r[0].problems);
        assert_eq!(r[1].problems, ["leak: mem.pool.psram used 4096 -> 8192 (grew by 4096)"]);
        let notes: Vec<_> = b.serial_log.iter().filter(|l| l.contains("note: rogue (pid 9) ended by itself")).collect();
        assert_eq!(notes.len(), 2, "every early exit is logged, never silent: {:?}", b.serial_log);
    }

    #[test]
    fn a_lost_baseline_fails_every_cycle_instead_of_passing_unjudged() {
        let mut b = FakeBadge::new(&badge_table());
        b.console = ["err reason=busy"; 36].map(String::from).to_vec(); // 6 reads, each busy through its retries
        let mut script = b.console.clone();
        script.extend(recorded_cycle("mem pools=1 procs=1\npool name=psram total=100 used=40 peak=50\nok"));
        b.console = script;
        let r = lifecycle_loop(&mut b, P, "heartbeat", 1, false).runs;
        assert_eq!(r[0].problems, ["no mem baseline: leaks are not judged"]);
    }

    #[test]
    fn the_baseline_waits_for_two_equal_reads_and_a_lost_cycle_mem_is_a_problem() {
        let mem = |used: u32| format!("mem pools=1 procs=1\npool name=psram total=100 used={used} peak=90\nok");
        let mut b = FakeBadge::new(&badge_table());
        // still settling (48 then 40, 40): the baseline is 40, so a cycle ending at 40 passes
        let mut script = vec![mem(48), mem(40), mem(40)];
        script.extend(recorded_cycle(&mem(40)));
        script.extend(recorded_cycle("garbled"));
        b.console = script;
        let r = lifecycle_loop(&mut b, P, "heartbeat", 2, false).runs;
        assert!(r[0].pass(), "{:?}", r[0].problems);
        assert_eq!(r[1].problems, ["no mem after the cycle: leaks are not judged"]);
    }
}
