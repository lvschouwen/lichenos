//! `loop` (#661): repeated runs with a verdict per cycle. Reboot cycles hard-reset (EN) the badge into its flashed
//! image and judge each boot like `run --reset-only`; app lifecycle cycles go through the diag console (#660, a stub
//! until it exists). A failed cycle can recover the slot to a known-good image (`--recover`, which ends the loop) or
//! just stop it (`--stop-on-fail`). Power cycles are not possible from the flash host: these are system resets, never "cold
//! boots".
use crate::deploy;
use crate::diag::{self, DiagConsole};
use crate::error::Result;
use crate::logparse::Report;
use crate::ops::{self, RunOpts};
use crate::perf;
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

pub fn reboot_loop(t: &mut dyn Transport, port: &str, o: &LoopOpts) -> Result<Vec<RunEntry>> {
    let run = RunOpts { image: None, ..o.run.clone() };
    let mut out = Vec::new();
    for i in 1..=o.cycles {
        let r = ops::run(t, port, &run)?;
        let mut e = RunEntry {
            label: format!("cycle {i}"),
            report: r.report,
            problems: r.problems,
            perf: perf::parse_log(&r.log).0,
        };
        eprintln!("loop: cycle {i}/{}: {}", o.cycles, if e.pass() { "PASS" } else { "FAIL" });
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
    Ok(out)
}

pub fn lifecycle_loop(c: &mut dyn DiagConsole, app: &str, cycles: u32, stop_on_fail: bool) -> Result<Vec<RunEntry>> {
    let mut seq = 0u16;
    let mut out = Vec::new();
    for i in 1..=cycles {
        let r = diag::lifecycle_cycle(c, app, i, &mut seq)?;
        let e = RunEntry {
            label: format!("cycle {i} ({app})"),
            report: Report::default(),
            problems: r.problems,
            perf: Default::default(),
        };
        let stop = !e.pass() && stop_on_fail;
        out.push(e);
        if stop {
            break;
        }
    }
    Ok(out)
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
            },
            recover: None,
            stop_on_fail: false,
        }
    }

    #[test]
    fn every_cycle_resets_and_gets_a_verdict() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = RUN_OK.as_bytes().to_vec();
        let r = reboot_loop(&mut b, P, &opts(3)).unwrap();
        assert_eq!(r.len(), 3);
        assert!(r.iter().all(RunEntry::pass));
        assert_eq!(b.resets, 3);
        assert!(!b.wrote());
    }

    #[test]
    fn a_failed_cycle_recovers_and_stop_on_fail_stops() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = b"rst:0x1\n".to_vec();
        let mut o = opts(3);
        let k = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        o.recover = Some((k.clone(), "ota_0".into()));
        let r = reboot_loop(&mut b, P, &o).unwrap();
        assert_eq!(r.len(), 1);
        assert!(r[0].problems.iter().any(|p| p.contains("recovered ota_0")));
        assert_eq!(&b.flash[0x20000..0x20000 + k.len()], &k[..]);
    }

    #[test]
    fn the_lifecycle_loop_refuses_to_pass_without_the_diag_console() {
        assert!(lifecycle_loop(&mut diag::NotBuilt, "heartbeat", 2, false).is_err());
    }
}
