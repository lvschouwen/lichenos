//! The command line (clap builder API: the derive macros pull a Unicode-3.0 dependency).
use crate::error::{io, usage, BenchError, Result};
use crate::esptool::After;
use crate::lock::{self, BenchGuard};
use crate::ops;
use crate::port;
use crate::transport::Ssh;
use crate::{image, loadram, perf, report};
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
    Command::new("lichen-bench")
        .about(ABOUT)
        .subcommand_required(true)
        .subcommand(
            Command::new("write-region")
                .about("write <file> at <offset>: inside exactly one partition of the badge's table (or 0x2000..0x8FFF with --boot-region), chip esp32p4, then read back and verified")
                .arg(port_arg())
                .arg(num("offset", "flash offset, 4 KB aligned"))
                .arg(Arg::new("file").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("boot-region").long("boot-region").action(ArgAction::SetTrue).help("allow 0x2000..0x8FFF (stage, partition table)"))
                .arg(hold_arg()),
        )
        .subcommand(
            Command::new("read-region")
                .about("read <len> bytes at <offset> into <out> (prints its sha256)")
                .arg(port_arg())
                .arg(num("offset", "flash offset"))
                .arg(num("len", "bytes"))
                .arg(Arg::new("out").required(true).value_parser(value_parser!(PathBuf)))
                .arg(hold_arg()),
        )
        .subcommand(
            Command::new("run")
                .about("write <image> into --slot, hard-reset (EN) into it and judge the boot log: CHECK/END/crash parsing, verdict as exit code")
                .arg(port_arg())
                .arg(Arg::new("image").value_parser(value_parser!(PathBuf)).help("the slot image (an esptool app image); not with --reset-only"))
                .arg(Arg::new("slot").long("slot").default_value("ota_0").help("app partition the image goes to"))
                .arg(Arg::new("reset-only").long("reset-only").action(ArgAction::SetTrue).help("write nothing: hard-reset and capture"))
                .arg(secs("timeout", "30", "seconds until the run is cut off"))
                .arg(secs("boot-timeout", "10", "seconds for the 'lichen-v3 ' banner to appear"))
                .arg(Arg::new("console-baud").long("console-baud").value_parser(value_parser!(u32)).default_value("115200"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the raw log here"))
                .arg(hold_arg()),
        )
        .subcommand(
            Command::new("load-ram")
                .about("run a RAM image (ELF or esptool image) through the ROM download mode: checked against the L2MEM window first, nothing written to flash, hard-reset back into the flashed slot at the end")
                .arg(port_arg())
                .arg(Arg::new("image").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("timeout").long("timeout").value_parser(value_parser!(u32).range(1..=900)).help("seconds (default 20, with --follow 120)"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("require-banner").long("require-banner").action(ArgAction::SetTrue).help("a missing 'lichen-v3 ' banner fails the run"))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the raw log here"))
                .arg(hold_arg()),
        )
        .subcommand(
            Command::new("report")
                .about("summarise run logs (CHECK/END/crash/PERF) with the commit, config and conditions as JSON and markdown; exit 1 when a run fails")
                .arg(Arg::new("logs").required(true).num_args(1..).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("require").long("require").action(ArgAction::Append))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("commit").long("commit").help("commit id (default: git rev-parse --short=8 HEAD)"))
                .arg(Arg::new("config").long("config").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("condition").long("condition").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("md").long("md").value_parser(value_parser!(PathBuf))),
        )
        .subcommand(
            Command::new("perf")
                .about("PERF lines of a log against v3/perf/targets.toml and the best.toml ratchet; writes results/<build>.json; exit 1 on a regression")
                .arg(Arg::new("log").long("log").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("build").long("build").required(true))
                .arg(Arg::new("update-best").long("update-best").action(ArgAction::SetTrue))
                .arg(Arg::new("perf-dir").long("perf-dir").value_parser(value_parser!(PathBuf)).hide(true)),
        )
        .subcommand(
            Command::new("check-image")
                .about("the v3 RAM image limits: <kernel.elf> <kernel.bin>, or --ram-text <elf>")
                .arg(Arg::new("files").required(true).num_args(1..=2).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("ram-text").long("ram-text").action(ArgAction::SetTrue)),
        )
}

fn opt_kv(m: &ArgMatches, id: &str) -> Vec<(String, String)> {
    m.get_many::<(String, String)>(id).into_iter().flatten().cloned().collect()
}

fn cmd_load_ram(m: &ArgMatches) -> Result<i32> {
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
    let mut b = badge(m)?;
    let r = loadram::load_ram(&mut b.ssh, &b.port, &bin, &o)?;
    if let Some(p) = m.get_one::<PathBuf>("log") {
        write_file(p, r.log.as_bytes())?;
    }
    println!("\n{}", crate::logparse::render(&r.report, &r.problems));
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
    let r = report::BenchReport {
        commit: m.get_one::<String>("commit").cloned().unwrap_or_else(report::current_commit),
        config: opt_kv(m, "config"),
        conditions: opt_kv(m, "condition"),
        runs,
    };
    for e in &r.runs {
        println!("{}\n", crate::logparse::render(&e.report, &e.problems));
    }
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

pub fn badge(m: &ArgMatches) -> Result<Badge> {
    let p = m.get_one::<String>("port").cloned().unwrap_or_default();
    port::validate_port(&p, port::read_config_line("port").as_deref())?;
    let host = port::flash_host()?;
    let guard = lock::acquire(&lock::default_dir(), m.get_flag("i-hold-bench"))?;
    Ok(Badge { port: p, ssh: Ssh { host, live: true }, _guard: guard })
}

pub fn read_file(p: &Path) -> Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| BenchError::Usage(format!("cannot read {}: {e}", p.display())))
}

pub fn write_file(p: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(p, data).map_err(|e| io(&format!("write {}", p.display()), e))
}

fn cmd_write_region(m: &ArgMatches) -> Result<i32> {
    let data = read_file(m.get_one::<PathBuf>("file").expect("required"))?;
    let offset = *m.get_one::<u32>("offset").expect("required");
    let mut b = badge(m)?;
    let w = ops::write_region(&mut b.ssh, &b.port, offset, &data, m.get_flag("boot-region"), After::HardReset)?;
    println!("wrote {} bytes, sha256 {}, {}; hard-reset", w.bytes, w.sha256, w.target.describe());
    Ok(0)
}

fn cmd_read_region(m: &ArgMatches) -> Result<i32> {
    let out = m.get_one::<PathBuf>("out").expect("required").clone();
    let (offset, len) = (*m.get_one::<u32>("offset").expect("required"), *m.get_one::<u32>("len").expect("required"));
    let mut b = badge(m)?;
    let data = ops::read_region(&mut b.ssh, &b.port, offset, len)?;
    write_file(&out, &data)?;
    println!("read 0x{offset:x}+0x{len:x} into {}, sha256 {}; hard-reset", out.display(), ops::sha256_hex(&data));
    Ok(0)
}

pub fn required(m: &ArgMatches) -> Vec<String> {
    let mut r = if m.get_flag("no-default-require") { Vec::new() } else { crate::logparse::default_required() };
    r.extend(m.get_many::<String>("require").into_iter().flatten().cloned());
    r
}

fn cmd_run(m: &ArgMatches) -> Result<i32> {
    let reset_only = m.get_flag("reset-only");
    let image = match (m.get_one::<PathBuf>("image"), reset_only) {
        (Some(_), true) => return usage("run: an image and --reset-only exclude each other"),
        (None, false) => return usage("run: give the slot image, or --reset-only"),
        (Some(p), false) => Some((read_file(p)?, m.get_one::<String>("slot").expect("default").clone())),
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
    let mut b = badge(m)?;
    let r = ops::run(&mut b.ssh, &b.port, &o)?;
    if let Some(p) = m.get_one::<PathBuf>("log") {
        write_file(p, r.log.as_bytes())?;
    }
    println!("\n{}", crate::logparse::render(&r.report, &r.problems));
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
    let res = match m.subcommand() {
        Some(("write-region", s)) => cmd_write_region(s),
        Some(("read-region", s)) => cmd_read_region(s),
        Some(("run", s)) => cmd_run(s),
        Some(("load-ram", s)) => cmd_load_ram(s),
        Some(("report", s)) => cmd_report(s),
        Some(("perf", s)) => cmd_perf(s),
        Some(("check-image", s)) => cmd_check_image(s),
        _ => usage("unknown command"),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lichen-bench: {e}");
            e.exit_code()
        }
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
