//! The badge-touching subcommands: port, lock and host first ([`badge`]), then the job between a start and an end
//! marker in the owner's serial log ([`logged`]).
use crate::benchlog::{self, file_name};
use crate::cli::{kv_report, print_perf, read_file, required, write_file};
use crate::error::{usage, BenchError, Result};
use crate::esptool::After;
use crate::lock::{self, BenchGuard};
use crate::region::Allow;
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
    // field order: the ssh job session ends before the local lock is released
    Ok(Badge { port: p, ssh: Ssh::new(host), _guard: guard })
}

/// How a job reaches the badge: through its port (esptool, the capture helper: the serial logger is paused once
/// for the whole job), or through the running logger's console socket (the logger keeps the port).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Port,
    Console,
}

/// Run `job` as ONE job on the flash host (`Transport::begin_job`: the flash-host lock and, for [`Via::Port`], one
/// logger pause, #661 review H1/H2), between `--- lichen-bench <cmd> <summary> start (commit ...)` and
/// `--- lichen-bench <cmd> end: <verdict>`. A job the flash host refuses logs nothing (another job's log is running).
/// An error ends as `refused` or `bench error` without its text (it can name the port). The job ends whatever the
/// outcome.
pub fn logged(
    t: &mut dyn Transport,
    via: Via,
    cmd: &str,
    summary: &str,
    job: impl FnOnce(&mut dyn Transport) -> Result<(i32, String)>,
) -> Result<i32> {
    t.begin_job(via == Via::Port)?;
    benchlog::log(t, &format!("{cmd} {summary} start (commit {})", report::current_commit()));
    let r = job(t);
    let end = match &r {
        Ok((_, verdict)) => verdict.clone(),
        Err(BenchError::Refused(_)) => "refused (exit 3)".into(),
        Err(BenchError::Bench(_)) => "bench error (exit 4)".into(),
        Err(BenchError::Usage(_)) => "usage error (exit 2)".into(),
    };
    benchlog::log(t, &format!("{cmd} end: {end}"));
    t.end_job();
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
    let allow = Allow {
        boot_region: m.get_flag("boot-region"),
        force_data: m.get_flag("force-data"),
        gap: m.get_flag("gap"),
        chip_erased: false,
    };
    let flags: String =
        [(allow.boot_region, " --boot-region"), (allow.force_data, " --force-data"), (allow.gap, " --gap")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, f)| *f)
            .collect();
    let summary = format!("0x{offset:x} {} {} B{flags}", file_name(path), data.len());
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    logged(&mut b.ssh, Via::Port, "write-region", &summary, |t| {
        let w = ops::write_region(t, &port, offset, &data, allow, After::HardReset)?;
        println!("wrote {} bytes, sha256 {}, {}; hard-reset (EN)", w.bytes, w.sha256, w.target.describe());
        Ok((0, "verified".into()))
    })
}

pub fn cmd_read_region(m: &ArgMatches, env: &Env) -> Result<i32> {
    let out = m.get_one::<PathBuf>("out").expect("required").clone();
    let (offset, len) = (*m.get_one::<u32>("offset").expect("required"), *m.get_one::<u32>("len").expect("required"));
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    logged(&mut b.ssh, Via::Port, "read-region", &format!("0x{offset:x} {len} B"), |t| {
        let data = ops::read_region(t, &port, offset, len)?;
        write_file(&out, &data)?;
        println!(
            "read 0x{offset:x}+0x{len:x} into {}, sha256 {}; hard-reset (EN)",
            out.display(),
            ops::sha256_hex(&data)
        );
        Ok((0, "read".into()))
    })
}

/// The run's length and the prod settle for `--timeout`, `--settle` and `--for` (#797): `--for <s>` is the capture length
/// after `kernel ready`; it replaces `--settle` and lengthens the run to `for` plus `FOR_LEAD` seconds, so the boot (the
/// banner, the stage's handover, the kernel's start) cannot eat the capture. Without `--for` nothing changes.
pub fn capture_plan(timeout: u32, settle: u32, capture: Option<u32>) -> (u32, u32) {
    match capture {
        Some(f) => (timeout.max(f.saturating_add(FOR_LEAD)), f),
        None => (timeout, settle),
    }
}

/// Seconds of boot before `kernel ready` that `--for` leaves room for.
pub const FOR_LEAD: u32 = 30;

/// The judging options `run` and `loop` share. The boot timeout is clamped to the run timeout. `--prod` (#659): pass
/// on `kernel ready` plus `--settle` seconds; no CHECK ids are required by default then.
fn run_opts(m: &ArgMatches, image: Option<(Vec<u8>, String)>) -> ops::RunOpts {
    let prod = m.get_flag("prod");
    let (secs, settle) = capture_plan(
        *m.get_one::<u32>("timeout").expect("default"),
        *m.get_one::<u32>("settle").expect("default"),
        m.get_one::<u32>("for").copied(),
    );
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
        prod_settle: prod.then_some(settle),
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
    // a contradicting --condition reset=... is a usage error before anything touches the badge
    report::check_reset_condition(&crate::cli::opt_kv(m, "condition"), report::RESET_EN).map_err(BenchError::Usage)?;
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    let mut entry = None;
    let code = logged(&mut b.ssh, Via::Port, "run", &run_summary(&o, &what), |t| {
        let r = ops::run(t, &port, &o)?;
        if let Some(p) = m.get_one::<PathBuf>("log") {
            write_file(p, benchlog::strip_host_paths(&r.log).as_bytes())?;
        }
        println!("\n{}", logparse::render(&r.report, &r.problems));
        print_perf(&r.log);
        let mut verdict =
            format!("{} verdict={}{}", if r.pass() { "PASS" } else { "FAIL" }, r.verdict(), r.boot_note());
        let mut e = report::RunEntry::from_run("run", &r);
        if let (false, Some((img, slot))) = (r.pass(), recover) {
            let w = deploy::recover_image(t, &port, &img, &slot)?;
            println!(
                "recovered {slot} to the known-good image ({} bytes, sha256 {}); hard-reset (EN)",
                w.bytes, w.sha256
            );
            verdict.push_str(&format!(", recovered {slot}"));
            e.problems.push(format!("recovered {slot} to the known-good image"));
        }
        entry = Some(e);
        Ok((if r.pass() { 0 } else { 1 }, verdict))
    })?;
    match entry {
        Some(e) if m.get_one::<PathBuf>("json").is_some() || m.get_one::<PathBuf>("md").is_some() => {
            kv_report(m, vec![e], report::RESET_EN).map(|_| code)
        }
        _ => Ok(code),
    }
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
        send: m.get_many::<String>("send").into_iter().flatten().cloned().collect(),
        reply_secs: *m.get_one::<u32>("reply-timeout").expect("default"),
    };
    crate::remote::send_words_ok(&o.send).map_err(BenchError::Usage)?; // before the lock and the badge
    let mut b = badge(m, env)?;
    let sends = if o.send.is_empty() { String::new() } else { format!(" send={}", o.send.join(",")) };
    let summary =
        format!("{} {} B timeout={secs}s{}{sends}", file_name(path), bin.len(), if follow { " follow" } else { "" });
    let port = b.port.clone();
    logged(&mut b.ssh, Via::Port, "load-ram", &summary, |t| {
        let (r, replies) = loadram::load_ram(t, &port, &bin, &o)?;
        if let Some(p) = m.get_one::<PathBuf>("log") {
            write_file(p, benchlog::strip_host_paths(&r.log).as_bytes())?;
        }
        println!("\n{}", logparse::render(&r.report, &r.problems));
        print_perf(&r.log);
        for s in &replies {
            println!("SEND {} {}", s.word, if s.ok() { "ok" } else { s.status.as_str() });
        }
        if let Some(p) = m.get_one::<PathBuf>("json") {
            write_file(p, loadram::sends_json(&replies).render().as_bytes())?;
        }
        Ok((
            if r.pass() { 0 } else { 1 },
            format!("{} verdict={}", if r.pass() { "PASS" } else { "FAIL" }, r.verdict()),
        ))
    })
}

pub fn cmd_deploy(m: &ArgMatches, env: &Env) -> Result<i32> {
    let manifest = m.get_one::<PathBuf>("manifest").expect("required").clone();
    let erase = m.get_flag("erase-all");
    let force_data = m.get_flag("force-data");
    let mut b = badge(m, env)?;
    let summary = format!(
        "{}{}{}",
        file_name(&manifest),
        if erase { " --erase-all" } else { "" },
        if force_data { " --force-data" } else { "" }
    );
    let port = b.port.clone();
    logged(&mut b.ssh, Via::Port, "deploy", &summary, |t| {
        let done = deploy::deploy(t, &port, &manifest, erase, force_data)?;
        for w in &done {
            println!("wrote {} bytes, sha256 {}, {}", w.bytes, w.sha256, w.target.describe());
        }
        println!("deploy: {} writes verified; hard-reset (EN)", done.len());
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
            logged(&mut b.ssh, Via::Port, "recover", &format!("--image {} slot={slot}", file_name(p)), |t| {
                let w = deploy::recover_image(t, &port, &data, &slot)?;
                println!("recovered: {} bytes, sha256 {}, {}; hard-reset (EN)", w.bytes, w.sha256, w.target.describe());
                Ok((0, format!("{slot} verified")))
            })
        }
        (None, Some(p)) => {
            let force_data = m.get_flag("force-data");
            let mut b = badge(m, env)?;
            let port = b.port.clone();
            logged(&mut b.ssh, Via::Port, "recover", &format!("--backup {}", file_name(p)), |t| {
                let done = deploy::recover_backup(t, &port, p, force_data)?;
                println!("restored {} regions from {}; hard-reset (EN)", done.len(), p.display());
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
    let lifecycle = m.get_one::<String>("lifecycle").is_some();
    if lifecycle && m.get_flag("prod") {
        // The prod image boots `kernel ready: 0 apps` (#711): `run <app>` has nothing to start, so every cycle would fail.
        return crate::error::refused(
            "--lifecycle needs an image with test apps (health-bench or check) or SD apps; the prod image has none (#711). Drop --prod and load a bench image",
        );
    }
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
    let (via, reset) = if lifecycle { (Via::Console, report::RESET_NONE) } else { (Via::Port, report::RESET_EN) };
    report::check_reset_condition(&crate::cli::opt_kv(m, "condition"), reset).map_err(BenchError::Usage)?;
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    let mut out = cycles::LoopOutcome::default();
    logged(&mut b.ssh, via, "loop", &summary, |t| {
        out = job(t, &port);
        Ok((0, loop_end(&out)))
    })?;
    finish_loop(m, out, reset)
}

fn loop_end(o: &cycles::LoopOutcome) -> String {
    let pass = o.runs.iter().filter(|r| r.pass()).count();
    let all = pass == o.runs.len() && !o.runs.is_empty() && o.error.is_none();
    let early = if o.error.is_some() { ", ended early by a bench error (exit 4)" } else { "" };
    format!("{} {pass}/{} cycles passed{early}", if all { "PASS" } else { "FAIL" }, o.runs.len())
}

/// The report covers every finished cycle, also when a bench error ended the loop early; that error is then the
/// exit (4), after the report is written.
fn finish_loop(m: &ArgMatches, o: cycles::LoopOutcome, reset: &[(&str, &str)]) -> Result<i32> {
    let code = kv_report(m, o.runs, reset)?;
    match o.error {
        Some(e) => {
            eprintln!("lichen-bench: the loop ended early: {e}");
            Err(e)
        }
        None => Ok(code),
    }
}

/// `set-trial <port> --slot <kernel_a|kernel_b> --sha <hex>` (#797): read the bootstate partition, make the slot TRIAL
/// for that image sha with the kernel writer's own record logic (`trial::plan`), write the sector the stage did not
/// pick, and read it back. Needs no flags: the bootstate is the one data partition this verb exists for.
pub fn cmd_set_trial(m: &ArgMatches, env: &Env) -> Result<i32> {
    let slot = crate::trial::parse_slot(m.get_one::<String>("slot").expect("required"))?;
    let sha8 = crate::trial::parse_sha8(m.get_one::<String>("sha").expect("required"))?;
    // before the port or the lock: a wrong image touches nothing
    let image = read_file(m.get_one::<PathBuf>("image").expect("required"))?;
    crate::trial::check_image(&image, sha8)?;
    let force = m.get_flag("force");
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    let summary = format!("slot {slot} sha8 {}", sha8.iter().map(|x| format!("{x:02x}")).collect::<String>());
    logged(&mut b.ssh, Via::Port, "set-trial", &summary, |t| {
        let (off, len) = crate::trial::partition();
        let raw = ops::read_region(t, &port, off, len)?;
        let Some(p) = crate::trial::plan(&raw, slot, sha8, force)? else {
            println!("bootstate already says slot {slot} TRIAL for that sha; nothing written");
            return Ok((0, "unchanged".into()));
        };
        let allow = Allow { force_data: true, ..Allow::default() };
        let w = ops::write_region(t, &port, p.offset, &p.sector, allow, After::HardReset)?;
        println!(
            "slot {slot} TRIAL seq {} in sector at 0x{:x}, sha256 {}, {}; hard-reset (EN)",
            p.record.seq,
            p.offset,
            w.sha256,
            w.target.describe()
        );
        Ok((0, "verified".into()))
    })
}

/// `diag <port> <command>`: one read-only diag console command (#660) through the running serial logger, its
/// reply printed and, with `--json`, saved as records. `mem` is the memory collection: pools and per-process use.
pub fn cmd_diag(m: &ArgMatches, env: &Env) -> Result<i32> {
    let cmd = crate::diag::read_only(m.get_one::<String>("command").expect("required")).map_err(BenchError::Usage)?;
    let mut b = badge(m, env)?;
    let port = b.port.clone();
    let line = cmd.line().map_err(BenchError::Usage)?;
    let mut reply = None;
    let code = logged(&mut b.ssh, Via::Console, "diag", &line, |t| {
        let r = crate::diag::request(t, &port, &cmd)?;
        let verdict = r.err.as_ref().map_or("ok".to_string(), |e| format!("err {e}"));
        let code = i32::from(r.err.is_some());
        reply = Some(r);
        Ok((code, verdict))
    })?;
    if let Some(r) = reply {
        print!("{}", crate::diag::render(&r));
        if let Some(p) = m.get_one::<PathBuf>("json") {
            write_file(p, crate::diag::reply_json(&line, &r).render().as_bytes())?;
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_sets_the_capture_after_ready_and_lengthens_the_run() {
        // without --for nothing changes
        assert_eq!(capture_plan(30, 10, None), (30, 10));
        // a 16 s restart row: --for 30 keeps the default 30 s run from cutting it off
        assert_eq!(capture_plan(30, 10, Some(30)), (30 + 30, 30));
        assert_eq!(capture_plan(120, 10, Some(30)), (120, 30), "a longer --timeout stays");
        assert_eq!(capture_plan(30, 10, Some(3600)), (3630, 3600));
    }

    #[test]
    fn the_for_option_reaches_the_prod_settle_and_conflicts_with_settle() {
        let cmd = crate::cli::command();
        let get =
            |a: &[&str]| cmd.clone().try_get_matches_from(std::iter::once("lichen-bench").chain(a.iter().copied()));
        let p = "/dev/serial/by-id/x";
        let m = get(&["run", p, "--reset-only", "--prod", "--for", "40"]).unwrap();
        let o = run_opts(m.subcommand_matches("run").unwrap(), None);
        assert_eq!((o.secs, o.prod_settle), (70, Some(40)));
        let m = get(&["run", p, "--reset-only", "--prod"]).unwrap();
        let o = run_opts(m.subcommand_matches("run").unwrap(), None);
        assert_eq!((o.secs, o.prod_settle), (30, Some(10)));
        assert!(get(&["run", p, "--reset-only", "--prod", "--for", "40", "--settle", "20"]).is_err());
        assert!(get(&["loop", p, "--cycles", "1", "--prod", "--for", "40"]).is_ok());
        // --for means nothing without --prod: refused, not silently ignored (rev-797 L2)
        assert!(get(&["run", p, "--reset-only", "--for", "40"]).is_err());
        assert!(get(&["loop", p, "--cycles", "1", "--for", "40"]).is_err());
    }
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    #[test]
    fn logged_brackets_a_job_and_hides_error_text() {
        let mut fake = FakeBadge::new(&badge_table());
        let code = logged(&mut fake, Via::Port, "run", "--reset-only", |t| {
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
        let r = logged(&mut fake, Via::Port, "write-region", "0x20000", |_| {
            crate::error::refused("the chip on /dev/serial/by-id/x is esp32c6")
        });
        assert!(r.is_err());
        assert_eq!(fake.serial_log[1], "--- lichen-bench write-region end: refused (exit 3)");
        assert!(fake.serial_log.iter().all(|l| !l.contains("/dev/")));
        assert_eq!((fake.jobs_begun, fake.jobs_ended), (1, 1), "the job ends after an error too");
    }

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
    const RUN_OK: &str = include_str!("../../tools/fixtures/run-ok.log");

    /// H2: a deploy of several writes, and a loop of several reboots, pause the logger once for the whole job.
    #[test]
    fn one_job_one_pause_for_every_port_step() {
        let mut fake = FakeBadge::new(&badge_table());
        let k = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        logged(&mut fake, Via::Port, "deploy", "x", |t| {
            ops::write_region(t, P, 0x20000, &k, Allow::NONE, After::NoReset)?;
            ops::write_region(t, P, 0x42_0000, &k, Allow::NONE, After::HardReset)?;
            Ok((0, "ok".into()))
        })
        .unwrap();
        assert_eq!((fake.jobs_begun, fake.pauses, fake.jobs_ended, fake.unpaused_port_cmds), (1, 1, 1, 0));

        let mut fake = FakeBadge::new(&badge_table());
        fake.capture_output = RUN_OK.as_bytes().to_vec();
        let o = cycles::LoopOpts {
            cycles: 3,
            run: ops::RunOpts {
                image: None,
                secs: 20,
                boot_secs: 10,
                console_baud: 115200,
                follow: false,
                required: logparse::default_required(),
                prod_settle: None,
            },
            recover: None,
            stop_on_fail: false,
        };
        logged(&mut fake, Via::Port, "loop", "x", |t| Ok((0, format!("{}", cycles::reboot_loop(t, P, &o).runs.len()))))
            .unwrap();
        assert_eq!((fake.jobs_begun, fake.pauses, fake.unpaused_port_cmds), (1, 1, 0));
        assert_eq!(fake.captures(), 3);
    }

    #[test]
    fn a_console_job_never_pauses_and_a_busy_host_logs_nothing() {
        let mut fake = FakeBadge::new(&badge_table());
        fake.console = vec!["ps count=0\nok".into()];
        logged(&mut fake, Via::Console, "diag", "ps", |t| {
            crate::diag::request(t, P, &crate::diag::Cmd::Ps)?;
            Ok((0, "ok".into()))
        })
        .unwrap();
        assert_eq!((fake.jobs_begun, fake.pauses), (1, 0));
        let mut busy = FakeBadge::new(&badge_table());
        busy.host_busy = true;
        let r = logged(&mut busy, Via::Port, "run", "x", |_| Ok((0, "ok".into())));
        assert!(matches!(r, Err(BenchError::Refused(_))));
        assert!(busy.serial_log.is_empty() && busy.ops.is_empty(), "nothing ran beside the other job");
    }
}
