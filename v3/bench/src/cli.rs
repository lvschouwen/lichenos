//! The command line (clap builder API: the derive macros pull a Unicode-3.0 dependency).
use crate::error::{io, usage, BenchError, Result};
use crate::esptool::After;
use crate::lock::{self, BenchGuard};
use crate::ops;
use crate::port;
use crate::transport::Ssh;
use crate::{cycles, deploy, diag, image, loadram, perf, report};
use clap::{value_parser, Arg, ArgAction, ArgMatches, Command};
use std::path::{Path, PathBuf};

pub const ABOUT: &str = "Lichen v3 bench and HIL tool (#661). Every badge command holds ~/badge-logs/bench.lock, runs \
esptool on the flash host with the serial logger paused and touches only the configured P4 port. Exit: 0 ok/PASS, \
1 FAIL, 2 usage, 3 refused (nothing written), 4 bench error.";

/// Offsets and lengths: `0x...` hex or decimal.
pub fn parse_u32(s: &str) -> std::result::Result<u32, String> {
    let r = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u32::from_str_radix(h, 16),
        None => s.parse::<u32>(),
    };
    r.map_err(|_| format!("'{s}' is not a number (0x hex or decimal, 32 bits)"))
}

fn port_arg() -> Arg {
    Arg::new("port").required(true).help("the P4's /dev/serial/by-id/ path, as in ~/.config/why2025-badge/port")
}

fn hold_arg() -> Arg {
    Arg::new("i-hold-bench")
        .long("i-hold-bench")
        .action(ArgAction::SetTrue)
        .help("main created ~/badge-logs/bench.lock itself: run under it instead of refusing")
}

fn num(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name).required(true).value_parser(parse_u32).help(help)
}

fn secs(name: &'static str, default: &'static str, help: &'static str) -> Arg {
    Arg::new(name).long(name).value_parser(value_parser!(u32).range(1..=3600)).default_value(default).help(help)
}

pub fn command() -> Command {
    Command::new("lichen-bench").about(ABOUT).subcommand_required(true).subcommands([
        def_write_region(),
        def_read_region(),
        def_run(),
        def_load_ram(),
        def_report(),
        def_perf(),
        def_deploy(),
        def_recover(),
        def_loop(),
        def_check_image(),
    ])
}

fn def_write_region() -> Command {
    Command::new("write-region")
                .about("write <file> at <offset>: inside exactly one partition of the badge's table (or 0x2000..0x8FFF with --boot-region), chip esp32p4, then read back and verified")
                .arg(port_arg())
                .arg(num("offset", "flash offset, 4 KB aligned"))
                .arg(Arg::new("file").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("boot-region").long("boot-region").action(ArgAction::SetTrue).help("allow 0x2000..0x8FFF (stage, partition table)"))
                .arg(hold_arg())
}

fn def_read_region() -> Command {
    Command::new("read-region")
        .about("read <len> bytes at <offset> into <out> (prints its sha256)")
        .arg(port_arg())
        .arg(num("offset", "flash offset"))
        .arg(num("len", "bytes"))
        .arg(Arg::new("out").required(true).value_parser(value_parser!(PathBuf)))
        .arg(hold_arg())
}

fn def_run() -> Command {
    Command::new("run")
                .about("write <image> into --slot, hard-reset (EN) into it and judge the boot log: CHECK/END/crash parsing, verdict as exit code")
                .arg(port_arg())
                .arg(Arg::new("image").value_parser(value_parser!(PathBuf)).help("the slot image (an esptool app image); not with --reset-only"))
                .arg(Arg::new("slot").long("slot").help("app partition the image (and --recover) goes to: required with an image"))
                .arg(Arg::new("reset-only").long("reset-only").action(ArgAction::SetTrue).help("write nothing: hard-reset and capture"))
                .arg(secs("timeout", "30", "seconds until the run is cut off"))
                .arg(secs("boot-timeout", "10", "seconds for the 'lichen-v3 ' banner to appear"))
                .arg(Arg::new("console-baud").long("console-baud").value_parser(value_parser!(u32)).default_value("115200"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the raw log here"))
                .arg(Arg::new("recover").long("recover").value_parser(value_parser!(PathBuf)).help("known-good image written to --slot when the run fails"))
                .arg(hold_arg())
}

fn def_load_ram() -> Command {
    Command::new("load-ram")
                .about("run a RAM image (ELF or esptool image) through the ROM download mode: checked against the L2MEM window first, nothing written to flash, hard-reset back into the flashed slot at the end")
                .arg(port_arg())
                .arg(Arg::new("image").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("timeout").long("timeout").value_parser(value_parser!(u32).range(1..=900)).help("seconds (default 20, with --follow 120)"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("require-banner").long("require-banner").action(ArgAction::SetTrue).help("a missing 'lichen-v3 ' banner fails the run"))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the raw log here"))
                .arg(hold_arg())
}

fn def_report() -> Command {
    Command::new("report")
                .about("summarise run logs (CHECK/END/crash/PERF) with the commit, config and conditions as JSON and markdown; exit 1 when a run fails")
                .arg(Arg::new("logs").required(true).num_args(1..).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("require").long("require").action(ArgAction::Append))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("commit").long("commit").help("commit id (default: git rev-parse --short=8 HEAD)"))
                .arg(Arg::new("config").long("config").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("condition").long("condition").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("md").long("md").value_parser(value_parser!(PathBuf)))
}

fn def_perf() -> Command {
    Command::new("perf")
                .about("PERF lines of a log against v3/perf/targets.toml and the best.toml ratchet; writes results/<build>.json; exit 1 on a regression")
                .arg(Arg::new("log").long("log").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("build").long("build").required(true))
                .arg(Arg::new("update-best").long("update-best").action(ArgAction::SetTrue))
                .arg(Arg::new("perf-dir").long("perf-dir").value_parser(value_parser!(PathBuf)).hide(true))
}

fn def_deploy() -> Command {
    Command::new("deploy")
                .about("write a layout manifest (stage / table / slot lines): everything checked first, written in order, verified, one hard-reset at the end")
                .arg(port_arg())
                .arg(Arg::new("manifest").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("erase-all").long("erase-all").action(ArgAction::SetTrue).help("erase the WHOLE chip first (NVS and storage too); needs a whole layout"))
                .arg(hold_arg())
}

fn def_recover() -> Command {
    Command::new("recover")
                .about("write a known-good slot image (--image, checked like a deploy slot) or restore a whole-flash backup (--backup, .sha256 checked, from 0x2000 partition by partition)")
                .arg(port_arg())
                .arg(Arg::new("image").long("image").value_parser(value_parser!(PathBuf)).conflicts_with("backup"))
                .arg(Arg::new("backup").long("backup").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("slot").long("slot").help("app partition for --image (required with it)"))
                .arg(hold_arg())
}

fn def_loop() -> Command {
    Command::new("loop")
                .about("repeat hard-reset (EN) boots of the flashed image, or app lifecycles over the diag console (#660), with a verdict per cycle and a report")
                .arg(port_arg())
                .arg(Arg::new("cycles").long("cycles").required(true).value_parser(value_parser!(u32).range(1..=10000)))
                .arg(Arg::new("lifecycle").long("lifecycle").help("app id: start/stop cycles over the diag console instead of reboots"))
                .arg(secs("timeout", "30", "seconds until a cycle is cut off"))
                .arg(secs("boot-timeout", "10", "seconds for the 'lichen-v3 ' banner"))
                .arg(Arg::new("console-baud").long("console-baud").value_parser(value_parser!(u32)).default_value("115200"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("recover").long("recover").value_parser(value_parser!(PathBuf)).help("known-good image written to --slot after a failed cycle"))
                .arg(Arg::new("slot").long("slot").help("app partition for --recover (required with it)"))
                .arg(Arg::new("stop-on-fail").long("stop-on-fail").action(ArgAction::SetTrue))
                .arg(Arg::new("commit").long("commit"))
                .arg(Arg::new("config").long("config").action(ArgAction::Append).value_parser(report::parse_kv))
                .arg(Arg::new("condition").long("condition").action(ArgAction::Append).value_parser(report::parse_kv))
                .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("md").long("md").value_parser(value_parser!(PathBuf)))
                .arg(hold_arg())
}

fn def_check_image() -> Command {
    Command::new("check-image")
        .about("the v3 RAM image limits: <kernel.elf> <kernel.bin>, or --ram-text <elf>")
        .arg(Arg::new("files").required(true).num_args(1..=2).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("ram-text").long("ram-text").action(ArgAction::SetTrue))
}

fn cmd_deploy(m: &ArgMatches, env: &Env) -> Result<i32> {
    let manifest = m.get_one::<PathBuf>("manifest").expect("required").clone();
    let mut b = badge(m, env)?;
    let done = deploy::deploy(&mut b.ssh, &b.port, &manifest, m.get_flag("erase-all"))?;
    for w in &done {
        println!("wrote {} bytes, sha256 {}, {}", w.bytes, w.sha256, w.target.describe());
    }
    println!("deploy: {} writes verified; hard-reset", done.len());
    Ok(0)
}

fn cmd_recover(m: &ArgMatches, env: &Env) -> Result<i32> {
    match (m.get_one::<PathBuf>("image"), m.get_one::<PathBuf>("backup")) {
        (Some(p), None) => {
            let slot = slot_arg(m, "recover --image")?;
            let data = known_good(p)?;
            let mut b = badge(m, env)?;
            let w = deploy::recover_image(&mut b.ssh, &b.port, &data, &slot)?;
            println!("recovered: {} bytes, sha256 {}, {}; hard-reset", w.bytes, w.sha256, w.target.describe());
        }
        (None, Some(p)) => {
            let mut b = badge(m, env)?;
            let done = deploy::recover_backup(&mut b.ssh, &b.port, p)?;
            println!("restored {} regions from {}; hard-reset", done.len(), p.display());
        }
        _ => return usage("recover: give --image <known-good> or --backup <file>"),
    }
    Ok(0)
}

fn kv_report(m: &ArgMatches, runs: Vec<report::RunEntry>) -> Result<i32> {
    let r = report::BenchReport {
        commit: m.get_one::<String>("commit").cloned().unwrap_or_else(report::current_commit),
        config: opt_kv(m, "config"),
        conditions: opt_kv(m, "condition"),
        runs,
    };
    let md = r.to_markdown();
    print!("{md}");
    if let Some(p) = m.get_one::<PathBuf>("json") {
        write_file(p, r.to_json().render().as_bytes())?;
    }
    if let Some(p) = m.get_one::<PathBuf>("md") {
        write_file(p, md.as_bytes())?;
    }
    Ok(if r.pass() { 0 } else { 1 })
}

fn cmd_loop(m: &ArgMatches, env: &Env) -> Result<i32> {
    let cycles = *m.get_one::<u32>("cycles").expect("required");
    let stop = m.get_flag("stop-on-fail");
    if let Some(app) = m.get_one::<String>("lifecycle") {
        let _b = badge(m, env)?; // the console belongs to the bench like any other badge step
        let runs = cycles::lifecycle_loop(&mut diag::NotBuilt, app, cycles, stop)?;
        return kv_report(m, runs);
    }
    let recover = match m.get_one::<PathBuf>("recover") {
        Some(p) => Some((known_good(p)?, slot_arg(m, "loop --recover")?)),
        None => None,
    };
    let o = cycles::LoopOpts {
        cycles,
        run: ops::RunOpts {
            image: None,
            secs: *m.get_one::<u32>("timeout").expect("default"),
            boot_secs: *m.get_one::<u32>("boot-timeout").expect("default"),
            console_baud: *m.get_one::<u32>("console-baud").expect("default"),
            follow: false,
            required: required(m),
        },
        recover,
        stop_on_fail: stop,
    };
    if o.run.boot_secs > o.run.secs {
        return usage("loop: --boot-timeout is longer than --timeout");
    }
    let mut b = badge(m, env)?;
    let runs = cycles::reboot_loop(&mut b.ssh, &b.port, &o)?;
    kv_report(m, runs)
}

fn opt_kv(m: &ArgMatches, id: &str) -> Vec<(String, String)> {
    m.get_many::<(String, String)>(id).into_iter().flatten().cloned().collect()
}

fn cmd_load_ram(m: &ArgMatches, env: &Env) -> Result<i32> {
    let follow = m.get_flag("follow");
    let secs = m.get_one::<u32>("timeout").copied().unwrap_or(if follow { 120 } else { 20 });
    let input = loadram::read_input(m.get_one::<PathBuf>("image").expect("required"))?;
    let bin = loadram::prepare(&input, loadram::elf2image_local)?;
    let o = loadram::LoadRamOpts {
        secs,
        follow,
        judge: ops::Judge {
            required: m.get_many::<String>("require").into_iter().flatten().cloned().collect(),
            follow,
            need_banner: m.get_flag("require-banner"),
        },
    };
    let mut b = badge(m, env)?;
    let r = loadram::load_ram(&mut b.ssh, &b.port, &bin, &o)?;
    if let Some(p) = m.get_one::<PathBuf>("log") {
        write_file(p, r.log.as_bytes())?;
    }
    println!("\n{}", crate::logparse::render(&r.report, &r.problems));
    print_perf(&r.log);
    Ok(if r.pass() { 0 } else { 1 })
}

fn cmd_report(m: &ArgMatches) -> Result<i32> {
    let req = required(m);
    let mut runs = Vec::new();
    for p in m.get_many::<PathBuf>("logs").into_iter().flatten() {
        let text = String::from_utf8_lossy(&read_file(p)?).into_owned();
        let label = p.file_name().map_or("log".into(), |n| n.to_string_lossy().into_owned());
        runs.push(report::RunEntry::from_log(&label, &text, &req));
    }
    for e in &runs {
        println!("{}\n", crate::logparse::render(&e.report, &e.problems));
    }
    kv_report(m, runs)
}

fn cmd_perf(m: &ArgMatches) -> Result<i32> {
    let log = String::from_utf8_lossy(&read_file(m.get_one::<PathBuf>("log").expect("required"))?).into_owned();
    let dir = m.get_one::<PathBuf>("perf-dir").cloned().unwrap_or_else(perf::perf_dir);
    let build = m.get_one::<String>("build").expect("required");
    let o = perf::run(&dir, &log, build, m.get_flag("update-best")).map_err(BenchError::Usage)?;
    for w in &o.warnings {
        eprintln!("warning: {w}");
    }
    println!("{}", o.table);
    if !o.unknown.is_empty() {
        println!("not in targets.toml (ignored): {}", o.unknown.join(", "));
    }
    for r in &o.regressions {
        eprintln!("REGRESSION: {r}");
    }
    Ok(if o.regressions.is_empty() { 0 } else { 1 })
}

fn cmd_check_image(m: &ArgMatches) -> Result<i32> {
    let files: Vec<&PathBuf> = m.get_many::<PathBuf>("files").into_iter().flatten().collect();
    let errs = match (m.get_flag("ram-text"), files.as_slice()) {
        (true, [elf]) => image::check_ram_text(&read_file(elf)?),
        (false, [elf, bin]) => {
            let (elf, bin) = (read_file(elf)?, read_file(bin)?);
            image::check_elf(&elf).and_then(|mut e| {
                e.extend(image::check_bin(&bin)?);
                Ok(e)
            })
        }
        _ => return usage("check-image <kernel.elf> <kernel.bin> | --ram-text <elf>"),
    }
    .map_err(BenchError::Usage)?;
    for e in &errs {
        println!("check-image: {e}");
    }
    if errs.is_empty() {
        println!("check-image: clean");
    }
    Ok(if errs.is_empty() { 0 } else { 1 })
}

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

/// The slot an image goes to: always named, never a default (which slot holds the owner's working image is not
/// something to guess).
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

/// Port first (no lock for a wrong port), then the lock, then the host: nothing reaches ssh before both checks.
pub fn badge(m: &ArgMatches, env: &Env) -> Result<Badge> {
    let p = m.get_one::<String>("port").cloned().unwrap_or_default();
    port::validate_port(&p, env.port.as_deref())?;
    let guard = lock::acquire(&env.lock_dir, m.get_flag("i-hold-bench"))?;
    let Some(host) = env.host.as_ref().map(|h| h.split_whitespace().collect::<String>()) else {
        return usage("no badge host: put its ssh name in ~/.config/why2025-badge/host (or BADGE_HOST)");
    };
    port::validate_host(&host)?;
    Ok(Badge { port: p, ssh: Ssh { host, live: true }, _guard: guard })
}

pub fn read_file(p: &Path) -> Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| BenchError::Usage(format!("cannot read {}: {e}", p.display())))
}

pub fn write_file(p: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(p, data).map_err(|e| io(&format!("write {}", p.display()), e))
}

fn cmd_write_region(m: &ArgMatches, env: &Env) -> Result<i32> {
    let data = read_file(m.get_one::<PathBuf>("file").expect("required"))?;
    let offset = *m.get_one::<u32>("offset").expect("required");
    let mut b = badge(m, env)?;
    let w = ops::write_region(&mut b.ssh, &b.port, offset, &data, m.get_flag("boot-region"), After::HardReset)?;
    println!("wrote {} bytes, sha256 {}, {}; hard-reset", w.bytes, w.sha256, w.target.describe());
    Ok(0)
}

fn cmd_read_region(m: &ArgMatches, env: &Env) -> Result<i32> {
    let out = m.get_one::<PathBuf>("out").expect("required").clone();
    let (offset, len) = (*m.get_one::<u32>("offset").expect("required"), *m.get_one::<u32>("len").expect("required"));
    let mut b = badge(m, env)?;
    let data = ops::read_region(&mut b.ssh, &b.port, offset, len)?;
    write_file(&out, &data)?;
    println!("read 0x{offset:x}+0x{len:x} into {}, sha256 {}; hard-reset", out.display(), ops::sha256_hex(&data));
    Ok(0)
}

/// The PERF values a run printed, one line per metric (the ratchet is the `perf` subcommand's).
fn print_perf(log: &str) {
    for (metric, vals) in perf::parse_log(log).0 {
        let kv: Vec<String> = vals.iter().map(|(k, v)| format!("{k}={}", perf::fmt(Some(*v)))).collect();
        println!("PERF {metric} {}", kv.join(" "));
    }
}

pub fn required(m: &ArgMatches) -> Vec<String> {
    let mut r = if m.get_flag("no-default-require") { Vec::new() } else { crate::logparse::default_required() };
    r.extend(m.get_many::<String>("require").into_iter().flatten().cloned());
    r
}

fn cmd_run(m: &ArgMatches, env: &Env) -> Result<i32> {
    let reset_only = m.get_flag("reset-only");
    let image = match (m.get_one::<PathBuf>("image"), reset_only) {
        (Some(_), true) => return usage("run: an image and --reset-only exclude each other"),
        (None, false) => return usage("run: give the slot image, or --reset-only"),
        (Some(p), false) => Some((read_file(p)?, slot_arg(m, "run <image>")?)),
        (None, true) => None,
    };
    let o = ops::RunOpts {
        image,
        secs: *m.get_one::<u32>("timeout").expect("default"),
        boot_secs: *m.get_one::<u32>("boot-timeout").expect("default"),
        console_baud: *m.get_one::<u32>("console-baud").expect("default"),
        follow: m.get_flag("follow"),
        required: required(m),
    };
    if o.boot_secs > o.secs {
        return usage("run: --boot-timeout is longer than --timeout");
    }
    let recover = match m.get_one::<PathBuf>("recover") {
        Some(p) => Some((known_good(p)?, slot_arg(m, "run --recover")?)),
        None => None,
    };
    let mut b = badge(m, env)?;
    let r = ops::run(&mut b.ssh, &b.port, &o)?;
    if let Some(p) = m.get_one::<PathBuf>("log") {
        write_file(p, r.log.as_bytes())?;
    }
    println!("\n{}", crate::logparse::render(&r.report, &r.problems));
    print_perf(&r.log);
    if let (false, Some((img, slot))) = (r.pass(), recover) {
        let w = deploy::recover_image(&mut b.ssh, &b.port, &img, &slot)?;
        println!("recovered {slot} to the known-good image ({} bytes, sha256 {}); hard-reset", w.bytes, w.sha256);
    }
    Ok(if r.pass() { 0 } else { 1 })
}

/// Run the command line; returns the process exit code.
pub fn main_with(args: Vec<String>) -> i32 {
    let m = match command().try_get_matches_from(args) {
        Ok(m) => m,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    match dispatch(&m, &Env::from_system()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lichen-bench: {e}");
            e.exit_code()
        }
    }
}

/// Run parsed arguments against `env`.
pub fn dispatch(m: &ArgMatches, env: &Env) -> Result<i32> {
    match m.subcommand() {
        Some(("write-region", s)) => cmd_write_region(s, env),
        Some(("read-region", s)) => cmd_read_region(s, env),
        Some(("run", s)) => cmd_run(s, env),
        Some(("load-ram", s)) => cmd_load_ram(s, env),
        Some(("report", s)) => cmd_report(s),
        Some(("perf", s)) => cmd_perf(s),
        Some(("check-image", s)) => cmd_check_image(s),
        Some(("deploy", s)) => cmd_deploy(s, env),
        Some(("recover", s)) => cmd_recover(s, env),
        Some(("loop", s)) => cmd_loop(s, env),
        _ => usage("unknown command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_take_hex_or_decimal() {
        assert_eq!(parse_u32("0x8000"), Ok(0x8000));
        assert_eq!(parse_u32("4096"), Ok(4096));
        assert!(parse_u32("0x1_0000_0000").is_err());
        assert!(parse_u32("-1").is_err());
    }

    #[test]
    fn the_command_line_is_well_formed() {
        command().debug_assert();
    }

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    fn args(v: &[&str]) -> ArgMatches {
        command().try_get_matches_from(std::iter::once("lichen-bench").chain(v.iter().copied())).unwrap()
    }

    /// Every badge-touching subcommand, with inputs that pass their own checks, so only the port or lock can refuse.
    fn badge_commands(dir: &Path) -> Vec<Vec<String>> {
        let k = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        let kp = dir.join("k.bin");
        std::fs::write(&kp, &k).unwrap();
        let rp = dir.join("ram.bin");
        std::fs::write(&rp, crate::image::tests::binimg(0x4FF10000, &[(0x4FF10000, 0x10)])).unwrap();
        let mp = dir.join("layout.txt");
        std::fs::write(&mp, "slot ota_0 k.bin\n").unwrap();
        let (k, r, m) = (kp.display().to_string(), rp.display().to_string(), mp.display().to_string());
        let v: Vec<Vec<&str>> = vec![
            vec!["write-region", P, "0x20000", &k],
            vec!["read-region", P, "0x8000", "0x1000", "/dev/null"],
            vec!["run", P, &k, "--slot", "ota_0", "--recover", &k],
            vec!["run", P, "--reset-only"],
            vec!["load-ram", P, &r],
            vec!["deploy", P, &m],
            vec!["recover", P, "--image", &k, "--slot", "ota_0"],
            vec!["loop", P, "--cycles", "2", "--recover", &k, "--slot", "ota_0"],
            vec!["loop", P, "--cycles", "2", "--lifecycle", "heartbeat"],
        ];
        v.into_iter().map(|a| a.into_iter().map(String::from).collect()).collect()
    }

    fn refusal(a: &[String], env: &Env) -> String {
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        match dispatch(&args(&a), env) {
            Err(BenchError::Refused(m)) => m,
            other => panic!("{a:?}: expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn every_badge_command_refuses_without_the_configured_port() {
        let d = crate::lock::tests::tmpdir("cli-port");
        let env = Env { port: None, host: Some("flash-host".into()), lock_dir: d.join("logs") };
        for a in badge_commands(&d) {
            assert!(refusal(&a, &env).contains("port"), "{a:?}");
            assert!(!d.join("logs").join(lock::BENCH_LOCK).exists(), "{a:?}: no lock for a wrong port");
        }
    }

    #[test]
    fn every_badge_command_refuses_while_main_holds_the_bench() {
        let d = crate::lock::tests::tmpdir("cli-lock");
        std::fs::create_dir_all(d.join("logs")).unwrap();
        std::fs::write(d.join("logs").join(lock::BENCH_LOCK), b"").unwrap();
        let env = Env { port: Some(P.into()), host: Some("flash-host".into()), lock_dir: d.join("logs") };
        for a in badge_commands(&d) {
            assert!(refusal(&a, &env).contains("main holds the bench"), "{a:?}");
        }
    }

    #[test]
    fn an_image_write_needs_a_named_slot_and_a_valid_known_good() {
        let d = crate::lock::tests::tmpdir("cli-slot");
        let env = Env { port: Some(P.into()), host: None, lock_dir: d.join("logs") };
        let kp = d.join("k.bin");
        std::fs::write(&kp, crate::deploy::tests_support::esp_image(0x4FF10000, 0x40)).unwrap();
        let k = kp.display().to_string();
        for a in
            [vec!["run", P, &k], vec!["recover", P, "--image", &k], vec!["loop", P, "--cycles", "1", "--recover", &k]]
        {
            assert!(matches!(dispatch(&args(&a), &env), Err(BenchError::Usage(m)) if m.contains("--slot")), "{a:?}");
        }
        let bad = d.join("v2.bin");
        std::fs::write(&bad, [0xE9u8; 64]).unwrap();
        let b = bad.display().to_string();
        let r = dispatch(&args(&["run", P, "--reset-only", "--recover", &b, "--slot", "ota_0"]), &env);
        assert!(matches!(r, Err(BenchError::Refused(_))), "{r:?}");
        assert!(!d.join("logs").exists(), "refused before the lock");
    }

    #[test]
    fn run_needs_an_image_or_reset_only_but_not_both() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let p = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
        // both are usage errors before any port, lock or ssh step
        assert_eq!(main_with(args(&["lichen-bench", "run", p])), 2);
        assert_eq!(main_with(args(&["lichen-bench", "run", p, "/nonexistent", "--reset-only"])), 2);
        assert_eq!(main_with(args(&["lichen-bench", "write-region", p, "0x20001x", "f"])), 2);
    }
}
