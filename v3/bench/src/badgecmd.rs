//! The badge-touching subcommands: port, lock and host first ([`badge`]), then the job between a start and an end
//! marker in the owner's serial log ([`logged`]).
use crate::benchlog::{self, file_name};
use crate::cli::{kv_report, print_perf, read_file, required, write_file};
use crate::error::{usage, BenchError, Result};
use crate::esptool::After;
use crate::lock::{self, BenchGuard};
use crate::transport::{Ssh, Transport};
use crate::{cycles, deploy, loadram, logparse, ops, port, report};
use clap::ArgMatches;
use std::path::{Path, PathBuf};

/// What every badge command needs: the validated port, the lock, the transport.
pub struct Badge {
    pub port: String,
    pub ssh: Ssh,
    _guard: BenchGuard,
}

/// Where a badge command finds the configured port, the flash host and the lock directory (tests inject their own).
#[derive(Debug, Clone)]
pub struct Env {
    pub port: Option<String>,
    pub host: Option<String>,
    pub lock_dir: PathBuf,
}

impl Env {
    pub fn from_system() -> Env {
        Env {
            port: port::read_config_line("port"),
            host: std::env::var("BADGE_HOST").ok().or_else(|| port::read_config_line("host")),
            lock_dir: lock::default_dir(),
        }
    }
}

/// Port first (no lock for a wrong port), then the lock, then the host: nothing reaches ssh before both checks.
pub fn badge(m: &ArgMatches, env: &Env) -> Result<Badge> {
    let p = m.get_one::<String>("port").cloned().unwrap_or_default();
    port::validate_port(&p, env.port.as_deref())?;
    let guard = lock::acquire(&env.lock_dir, m.get_flag("i-hold-bench"))?;
    let Some(host) = env.host.as_ref().map(|h| h.split_whitespace().collect::<String>()) else {
        return usage("no badge host: put its ssh name in ~/.config/why2025-badge/host (or BADGE_HOST)");
    };
    port::validate_host(&host)?;
    Ok(Badge { port: p, ssh: Ssh { host, live: true, helper_sent: false }, _guard: guard })
}

/// Run `job` between `--- lichen-bench <cmd> <summary> start (commit ...)` and `--- lichen-bench <cmd> end:
/// <verdict>`. An error ends as `refused` or `bench error` without its text (it can name the port).
pub fn logged(
    t: &mut dyn Transport,
    cmd: &str,
    summary: &str,
    job: impl FnOnce(&mut dyn Transport) -> Result<(i32, String)>,
) -> Result<i32> {
    benchlog::log(t, &format!("{cmd} {summary} start (commit {})", report::current_commit()));
    let r = job(t);
    let end = match &r {
        Ok((_, verdict)) => verdict.clone(),
        Err(BenchError::Refused(_)) => "refused (exit 3)".into(),
        Err(BenchError::Bench(_)) => "bench error (exit 4)".into(),
        Err(BenchError::Usage(_)) => "usage error (exit 2)".into(),
    };
    benchlog::log(t, &format!("{cmd} end: {end}"));
    r.map(|(code, _)| code)
}

/// The slot an image goes to: always named, never a default (after #616 the table names them kernel_a/kernel_b; the
/// names come from the badge's table).
fn slot_arg(m: &ArgMatches, what: &str) -> Result<String> {
    m.get_one::<String>("slot")
        .cloned()
        .ok_or_else(|| BenchError::Usage(format!("{what} needs --slot <app partition>")))
}

/// A known-good image is checked before anything touches the badge, so a recovery can never fail on its own image.
fn known_good(p: &Path) -> Result<Vec<u8>> {
    let data = read_file(p)?;
    deploy::check_known_good(&data, data.len() as u32, "the known-good image")?;
    Ok(data)
}

pub fn cmd_write_region(m: &ArgMatches, env: &Env) -> Result<i32> {
    let path = m.get_one::<PathBuf>("file").expect("required");
    let data = read_file(path)?;
    let offset = *m.get_one::<u32>("offset").expect("required");
    let boot = m.get_flag("boot-region");
    let summary =
        format!("0x{offset:x} {} {} B{}", file_name(path), data.len(), if boot { " --boot-region" } else { "" });
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    logged(&mut b.ssh, "write-region", &summary, |t| {
        let w = ops::write_region(t, &port, offset, &data, boot, After::HardReset)?;
        println!("wrote {} bytes, sha256 {}, {}; hard-reset", w.bytes, w.sha256, w.target.describe());
        Ok((0, "verified".into()))
    })
}

pub fn cmd_read_region(m: &ArgMatches, env: &Env) -> Result<i32> {
    let out = m.get_one::<PathBuf>("out").expect("required").clone();
    let (offset, len) = (*m.get_one::<u32>("offset").expect("required"), *m.get_one::<u32>("len").expect("required"));
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    logged(&mut b.ssh, "read-region", &format!("0x{offset:x} {len} B"), |t| {
        let data = ops::read_region(t, &port, offset, len)?;
        write_file(&out, &data)?;
        println!("read 0x{offset:x}+0x{len:x} into {}, sha256 {}; hard-reset", out.display(), ops::sha256_hex(&data));
        Ok((0, "read".into()))
    })
}

/// The judging options `run` and `loop` share. The boot timeout is clamped to the run timeout. `--prod` (#659): pass
/// on `kernel ready` plus `--settle` seconds; no CHECK ids are required by default then.
fn run_opts(m: &ArgMatches, image: Option<(Vec<u8>, String)>) -> ops::RunOpts {
    let secs = *m.get_one::<u32>("timeout").expect("default");
    let prod = m.get_flag("prod");
    let mut req = required(m);
    if prod && !m.get_flag("no-default-require") {
        req.retain(|id| !logparse::DEFAULT_REQUIRED.contains(&id.as_str()));
    }
    ops::RunOpts {
        image,
        secs,
        boot_secs: (*m.get_one::<u32>("boot-timeout").expect("default")).min(secs),
        console_baud: *m.get_one::<u32>("console-baud").expect("default"),
        follow: m.get_flag("follow"),
        required: req,
        prod_settle: prod.then(|| *m.get_one::<u32>("settle").expect("default")),
    }
}

fn run_summary(o: &ops::RunOpts, what: &str) -> String {
    let profile = o.prod_settle.map_or("check".to_string(), |s| format!("prod settle={s}s"));
    format!("{what} timeout={}s boot-timeout={}s profile={profile}", o.secs, o.boot_secs)
}

pub fn cmd_run(m: &ArgMatches, env: &Env) -> Result<i32> {
    let (image, what) = match (m.get_one::<PathBuf>("image"), m.get_flag("reset-only")) {
        (Some(_), true) => return usage("run: an image and --reset-only exclude each other"),
        (None, false) => return usage("run: give the slot image, or --reset-only"),
        (Some(p), false) => {
            let slot = slot_arg(m, "run <image>")?;
            let what = format!("{} slot={slot}", file_name(p));
            (Some((read_file(p)?, slot)), what)
        }
        (None, true) => (None, "--reset-only".to_string()),
    };
    let o = run_opts(m, image);
    let recover = match m.get_one::<PathBuf>("recover") {
        Some(p) => Some((known_good(p)?, slot_arg(m, "run --recover")?)),
        None => None,
    };
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    logged(&mut b.ssh, "run", &run_summary(&o, &what), |t| {
        let r = ops::run(t, &port, &o)?;
        if let Some(p) = m.get_one::<PathBuf>("log") {
            write_file(p, r.log.as_bytes())?;
        }
        println!("\n{}", logparse::render(&r.report, &r.problems));
        print_perf(&r.log);
        let mut verdict =
            format!("{} verdict={}{}", if r.pass() { "PASS" } else { "FAIL" }, r.verdict(), r.boot_note());
        if let (false, Some((img, slot))) = (r.pass(), recover) {
            let w = deploy::recover_image(t, &port, &img, &slot)?;
            println!("recovered {slot} to the known-good image ({} bytes, sha256 {}); hard-reset", w.bytes, w.sha256);
            verdict.push_str(&format!(", recovered {slot}"));
        }
        Ok((if r.pass() { 0 } else { 1 }, verdict))
    })
}

pub fn cmd_load_ram(m: &ArgMatches, env: &Env) -> Result<i32> {
    let follow = m.get_flag("follow");
    let secs = m.get_one::<u32>("timeout").copied().unwrap_or(if follow { 120 } else { 20 });
    let path = m.get_one::<PathBuf>("image").expect("required");
    let input = loadram::read_input(path)?;
    let bin = loadram::prepare(&input, loadram::elf2image_local)?;
    let o = loadram::LoadRamOpts {
        secs,
        follow,
        judge: ops::Judge {
            required: m.get_many::<String>("require").into_iter().flatten().cloned().collect(),
            follow,
            need_banner: m.get_flag("require-banner"),
            prod: false,
        },
    };
    let mut b = badge(m, env)?;
    let summary = format!("{} {} B timeout={secs}s{}", file_name(path), bin.len(), if follow { " follow" } else { "" });
    let port = b.port.clone();
    logged(&mut b.ssh, "load-ram", &summary, |t| {
        let r = loadram::load_ram(t, &port, &bin, &o)?;
        if let Some(p) = m.get_one::<PathBuf>("log") {
            write_file(p, r.log.as_bytes())?;
        }
        println!("\n{}", logparse::render(&r.report, &r.problems));
        print_perf(&r.log);
        Ok((
            if r.pass() { 0 } else { 1 },
            format!("{} verdict={}", if r.pass() { "PASS" } else { "FAIL" }, r.verdict()),
        ))
    })
}

pub fn cmd_deploy(m: &ArgMatches, env: &Env) -> Result<i32> {
    let manifest = m.get_one::<PathBuf>("manifest").expect("required").clone();
    let erase = m.get_flag("erase-all");
    let mut b = badge(m, env)?;
    let summary = format!("{}{}", file_name(&manifest), if erase { " --erase-all" } else { "" });
    let port = b.port.clone();
    logged(&mut b.ssh, "deploy", &summary, |t| {
        let done = deploy::deploy(t, &port, &manifest, erase)?;
        for w in &done {
            println!("wrote {} bytes, sha256 {}, {}", w.bytes, w.sha256, w.target.describe());
        }
        println!("deploy: {} writes verified; hard-reset", done.len());
        Ok((0, format!("{} writes verified", done.len())))
    })
}

pub fn cmd_recover(m: &ArgMatches, env: &Env) -> Result<i32> {
    match (m.get_one::<PathBuf>("image"), m.get_one::<PathBuf>("backup")) {
        (Some(p), None) => {
            let slot = slot_arg(m, "recover --image")?;
            let data = known_good(p)?;
            let mut b = badge(m, env)?;
            let port = b.port.clone();
            logged(&mut b.ssh, "recover", &format!("--image {} slot={slot}", file_name(p)), |t| {
                let w = deploy::recover_image(t, &port, &data, &slot)?;
                println!("recovered: {} bytes, sha256 {}, {}; hard-reset", w.bytes, w.sha256, w.target.describe());
                Ok((0, format!("{slot} verified")))
            })
        }
        (None, Some(p)) => {
            let mut b = badge(m, env)?;
            let port = b.port.clone();
            logged(&mut b.ssh, "recover", &format!("--backup {}", file_name(p)), |t| {
                let done = deploy::recover_backup(t, &port, p)?;
                println!("restored {} regions from {}; hard-reset", done.len(), p.display());
                Ok((0, format!("{} regions verified", done.len())))
            })
        }
        _ => usage("recover: give --image <known-good> or --backup <file>"),
    }
}

/// A loop to run once the badge is taken: reboot cycles or app lifecycles.
type LoopJob = Box<dyn FnOnce(&mut dyn Transport, &str) -> cycles::LoopOutcome>;

pub fn cmd_loop(m: &ArgMatches, env: &Env) -> Result<i32> {
    let cycles = *m.get_one::<u32>("cycles").expect("required");
    let stop = m.get_flag("stop-on-fail");
    let (summary, job): (String, LoopJob) = match m.get_one::<String>("lifecycle") {
        Some(app) => {
            let app = app.clone();
            let s = format!("--lifecycle {app} cycles={cycles}");
            (s, Box::new(move |t, port| cycles::lifecycle_loop(t, port, &app, cycles, stop)))
        }
        None => {
            let recover = match m.get_one::<PathBuf>("recover") {
                Some(p) => Some((known_good(p)?, slot_arg(m, "loop --recover")?)),
                None => None,
            };
            let o = cycles::LoopOpts { cycles, run: run_opts(m, None), recover, stop_on_fail: stop };
            let s = run_summary(&o.run, &format!("cycles={cycles}"));
            (s, Box::new(move |t, port| cycles::reboot_loop(t, port, &o)))
        }
    };
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    let mut out = cycles::LoopOutcome::default();
    logged(&mut b.ssh, "loop", &summary, |t| {
        out = job(t, &port);
        Ok((0, loop_end(&out)))
    })?;
    finish_loop(m, out)
}

fn loop_end(o: &cycles::LoopOutcome) -> String {
    let pass = o.runs.iter().filter(|r| r.pass()).count();
    let all = pass == o.runs.len() && !o.runs.is_empty() && o.error.is_none();
    let early = if o.error.is_some() { ", ended early by a bench error (exit 4)" } else { "" };
    format!("{} {pass}/{} cycles passed{early}", if all { "PASS" } else { "FAIL" }, o.runs.len())
}

/// The report covers every finished cycle, also when a bench error ended the loop early; that error is then the
/// exit (4), after the report is written.
fn finish_loop(m: &ArgMatches, o: cycles::LoopOutcome) -> Result<i32> {
    let code = kv_report(m, o.runs)?;
    match o.error {
        Some(e) => {
            eprintln!("lichen-bench: the loop ended early: {e}");
            Err(e)
        }
        None => Ok(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    #[test]
    fn logged_brackets_a_job_and_hides_error_text() {
        let mut fake = FakeBadge::new(&badge_table());
        let code = logged(&mut fake, "run", "--reset-only", |t| {
            benchlog::log(t, "cycle 1/1 PASS boot 412 ms");
            Ok((1, "FAIL verdict=no_end".into()))
        });
        assert_eq!(code, Ok(1));
        assert!(fake.serial_log[0].starts_with("--- lichen-bench run --reset-only start (commit "));
        assert_eq!(
            fake.serial_log[1..],
            ["--- lichen-bench cycle 1/1 PASS boot 412 ms", "--- lichen-bench run end: FAIL verdict=no_end"]
        );
        let mut fake = FakeBadge::new(&badge_table());
        let r = logged(&mut fake, "write-region", "0x20000", |_| {
            crate::error::refused("the chip on /dev/serial/by-id/x is esp32c6")
        });
        assert!(r.is_err());
        assert_eq!(fake.serial_log[1], "--- lichen-bench write-region end: refused (exit 3)");
        assert!(fake.serial_log.iter().all(|l| !l.contains("/dev/")));
    }
}
