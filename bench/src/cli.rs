//! The command line (clap builder API: the derive macros pull a Unicode-3.0 dependency).
use crate::badgecmd::{self, Env};
use crate::error::{io, usage, BenchError, Result};
use crate::{c6img, image, perf, report};
use clap::{value_parser, Arg, ArgAction, ArgMatches, Command};
use std::path::{Path, PathBuf};

pub const ABOUT: &str = "Lichen v3 bench and HIL tool (#661). Every badge command holds ~/badge-logs/bench.lock and \
the flash host's job lock, runs esptool there with the serial logger paused once per job and touches only the \
configured P4 port. Resets are EN hard resets (reset=hard-reset method=en), never power cycles. Exit: 0 ok/PASS, 1 FAIL, 2 usage, 3 refused \
(nothing written), 4 bench error.";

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

fn force_data_arg() -> Arg {
    Arg::new("force-data")
        .long("force-data")
        .action(ArgAction::SetTrue)
        .help("allow writes into data partitions (nvs, phy_init, bootstate, storage, ...); without it only app slots")
}

/// `--commit`, `--config`, `--condition`, `--json`, `--md`: the report options.
fn report_args(c: Command) -> Command {
    c.arg(Arg::new("commit").long("commit").help("commit id (default: git rev-parse --short=8 HEAD)"))
        .arg(
            Arg::new("config")
                .long("config")
                .action(ArgAction::Append)
                .value_parser(report::parse_kv)
                .help("key=value, repeatable"),
        )
        .arg(
            Arg::new("condition")
                .long("condition")
                .action(ArgAction::Append)
                .value_parser(report::parse_kv)
                .help("key=value, repeatable (reset= is set by the run itself)"),
        )
        .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("md").long("md").value_parser(value_parser!(PathBuf)))
}

fn num(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name).required(true).value_parser(parse_u32).help(help)
}

fn secs(name: &'static str, default: &'static str, help: &'static str) -> Arg {
    // the range is part of the help (#745): a refusal before the tool connects must say what is allowed
    Arg::new(name)
        .long(name)
        .value_parser(value_parser!(u32).range(1..=3600))
        .default_value(default)
        .help(format!("{help} (1..=3600)"))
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
        def_image_size(),
        def_image_diff(),
        def_decode_crash(),
        def_analyze(),
        def_log_diff(),
        def_diag(),
        def_screenshot(),
        def_screenshot_decode(),
        def_set_trial(),
        def_scenario(),
        def_c6img(),
        crate::soak::command(),
    ])
}

fn def_write_region() -> Command {
    Command::new("write-region")
                .about("write <file> at <offset>: inside exactly one app partition of the badge's table (a data partition with --force-data, 0x2000..0x8FFF with --boot-region), chip esp32p4, then read back and verified; hard-reset (EN) at the end")
                .arg(port_arg())
                .arg(num("offset", "flash offset, 4 KB aligned"))
                .arg(Arg::new("file").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("boot-region").long("boot-region").action(ArgAction::SetTrue).help("allow 0x2000..0x8FFF (stage, partition table)"))
                .arg(force_data_arg())
                .arg(Arg::new("gap").long("gap").action(ArgAction::SetTrue).help("allow a range wholly inside one unpartitioned gap at or above 0x9000 (bench patterns), and only that"))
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

fn def_run_base() -> Command {
    Command::new("run")
                .about("write <image> into --slot, hard-reset (EN) into it and judge the boot log: CHECK/END/crash parsing, verdict as exit code (boot ok, no_banner, no_end, no_ready, crash, reset)")
                .arg(port_arg())
                .arg(Arg::new("image").value_parser(value_parser!(PathBuf)).help("the slot image (an esptool app image); not with --reset-only"))
                .arg(Arg::new("slot").long("slot").help("app partition the image (and --recover) goes to: required with an image"))
                .arg(Arg::new("reset-only").long("reset-only").action(ArgAction::SetTrue).help("write nothing: hard-reset (EN) and capture"))
                .arg(secs("timeout", "30", "seconds until the run is cut off"))
                .arg(Arg::new("upload").long("upload").value_parser(value_parser!(PathBuf)).help("file (up to 5 MiB) that the one `--send \"fs upload <path>\"` word writes to <path> on the card (#836, a sys-dev image; use --prod), or the C6 bundle the one `--send \"c6up upload\"` word installs over USB (#734)"))
                .arg(secs("boot-timeout", "10", "seconds for the 'lichen-v3 ' banner to appear (at most --timeout)"))
                .arg(Arg::new("console-baud").long("console-baud").value_parser(value_parser!(u32)).default_value("115200"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("send").long("send").action(ArgAction::Append).help("diag console command to send once the kernel is up (#797, as load-ram's): [a-z0-9 ]{1,32}, repeatable up to 48, each after the reply to the one before; with --prod it is sent after `kernel ready`, before the --for/--settle wait"))
                .arg(Arg::new("reply-timeout").long("reply-timeout").value_parser(value_parser!(u32).range(1..=60)).default_value("3").help("seconds each --send waits for its reply"))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the log here, host paths under /home, /Users or /root cut to the file name"))
                .arg(Arg::new("recover").long("recover").value_parser(value_parser!(PathBuf)).help("known-good image written to --slot when the run fails"))
                .arg(Arg::new("prod").long("prod").action(ArgAction::SetTrue).help("prod kernel profile (#659): pass on 'kernel ready' plus --settle seconds, no END expected"))
                .arg(Arg::new("settle").long("settle").value_parser(value_parser!(u32).range(1..=3600)).default_value("10").conflicts_with("for").help("with --prod: seconds after 'kernel ready' without a crash or reset"))
                .arg(Arg::new("for").long("for").requires("prod").value_parser(value_parser!(u32).range(1..=3600)).help("with --prod: keep capturing this many seconds after 'kernel ready' (sets --settle, and lengthens --timeout so the run is not cut before it: a 16 s restart row needs --for 30)"))
                .arg(hold_arg())
}

fn def_run() -> Command {
    report_args(def_run_base())
}

fn def_load_ram() -> Command {
    Command::new("load-ram")
                .about("run a RAM image (ELF or esptool image) through the ROM download mode: checked against the L2MEM window first, nothing written to flash, hard-reset (EN) back into the flashed slot at the end")
                .arg(port_arg())
                .arg(Arg::new("image").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("timeout").long("timeout").value_parser(value_parser!(u32).range(1..=900)).help("seconds, 1..=900 (default 20, with --follow 120); a C6 write waits its own cap on top (1100 s + 3)"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).help("ignore END, run to the timeout"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append).help("CHECK id that must be present (repeatable)"))
                .arg(Arg::new("require-banner").long("require-banner").action(ArgAction::SetTrue).help("a missing 'lichen-v3 ' banner fails the run"))
                .arg(Arg::new("send").long("send").action(ArgAction::Append).help("diag console command to send once the kernel is up (#674): [a-z0-9 ]{1,32}, repeatable up to 48, each after the reply to the one before (a silent one is sent once more, then no_reply); the run ends after the last reply"))
                .arg(Arg::new("reply-timeout").long("reply-timeout").value_parser(value_parser!(u32).range(1..=60)).default_value("3").help("seconds each --send waits for its reply"))
                .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)).help("save the --send replies as JSON"))
                .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("save the log here, host paths under /home, /Users or /root cut to the file name"))
                .arg(hold_arg())
}

fn def_report() -> Command {
    Command::new("report")
                .about("summarise run logs (CHECK/END/crash/PERF) with the commit, config and conditions as JSON and markdown; exit 1 when a run fails")
                .arg(Arg::new("logs").required(true).num_args(1..).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("require").long("require").action(ArgAction::Append))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("commit").long("commit").help("commit id (default: git rev-parse --short=8 HEAD)"))
                .arg(Arg::new("prod").long("prod").action(ArgAction::SetTrue).help("prod-profile logs (#659): no END expected, 'kernel ready' required"))
                .arg(Arg::new("config").long("config").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("condition").long("condition").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value, repeatable"))
                .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("md").long("md").value_parser(value_parser!(PathBuf)))
}

fn def_perf() -> Command {
    Command::new("perf")
                .about("PERF lines of a log against perf/targets.toml and the best.toml ratchet; writes results/<build>.json; exit 1 on a regression")
                .arg(Arg::new("log").long("log").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("build").long("build").required(true))
                .arg(Arg::new("update-best").long("update-best").action(ArgAction::SetTrue))
                .arg(Arg::new("perf-dir").long("perf-dir").value_parser(value_parser!(PathBuf)).hide(true))
}

fn def_deploy() -> Command {
    Command::new("deploy")
                .about("write a layout manifest (stage / table / blank / slot lines; the v2 table or the #616 one): everything checked first, written in order, verified, one hard-reset (EN) at the end")
                .arg(port_arg())
                .arg(Arg::new("manifest").required(true).value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("erase-all").long("erase-all").action(ArgAction::SetTrue).help("erase the WHOLE chip first (NVS and storage too); needs a whole layout"))
                .arg(force_data_arg())
                .arg(hold_arg())
}

fn def_recover() -> Command {
    Command::new("recover")
                .about("write a known-good slot image (--image, checked like a deploy slot; a KCOLD blob at 0x40000 is checked but not paired with the kernel descriptor) or restore a whole-flash backup (--backup, .sha256 checked, from 0x2000 partition by partition)")
                .arg(port_arg())
                .arg(Arg::new("image").long("image").value_parser(value_parser!(PathBuf)).conflicts_with("backup"))
                .arg(Arg::new("backup").long("backup").value_parser(value_parser!(PathBuf)))
                .arg(Arg::new("slot").long("slot").help("app partition for --image (required with it)"))
                .arg(force_data_arg())
                .arg(hold_arg())
}

fn def_loop_base() -> Command {
    Command::new("loop")
                .about("repeat hard-reset (EN) boots of the flashed image, or app lifecycles over the diag console (#660), with a verdict per cycle and a report")
                .arg(port_arg())
                .arg(Arg::new("cycles").long("cycles").required(true).value_parser(value_parser!(u32).range(1..=10000)))
                .arg(Arg::new("lifecycle").long("lifecycle").help("app id: start/stop cycles over the diag console instead of reboots (use an app that runs until it is killed, like worker0: rogue exits by itself and the kill finds it gone, #704)"))
                .arg(secs("timeout", "30", "seconds until a cycle is cut off"))
                .arg(secs("boot-timeout", "10", "seconds for the 'lichen-v3 ' banner (at most --timeout)"))
                .arg(Arg::new("console-baud").long("console-baud").value_parser(value_parser!(u32)).default_value("115200"))
                .arg(Arg::new("require").long("require").action(ArgAction::Append))
                .arg(Arg::new("no-default-require").long("no-default-require").action(ArgAction::SetTrue))
                .arg(Arg::new("recover").long("recover").value_parser(value_parser!(PathBuf)).help("known-good image written to --slot after a failed cycle"))
                .arg(Arg::new("slot").long("slot").help("app partition for --recover (required with it)"))
                .arg(Arg::new("stop-on-fail").long("stop-on-fail").action(ArgAction::SetTrue))
                .arg(Arg::new("send").long("send").conflicts_with("lifecycle").action(ArgAction::Append).help("diag console command to send once the kernel is up (#797, as load-ram's): [a-z0-9 ]{1,32}, repeatable up to 48, each after the reply to the one before; with --prod it is sent after `kernel ready`, before the --for/--settle wait"))
                .arg(Arg::new("reply-timeout").long("reply-timeout").value_parser(value_parser!(u32).range(1..=60)).default_value("3").help("seconds each --send waits for its reply"))
                .arg(Arg::new("follow").long("follow").action(ArgAction::SetTrue).hide(true))
                .arg(Arg::new("prod").long("prod").action(ArgAction::SetTrue).help("prod kernel profile (#659): pass on 'kernel ready' plus --settle seconds, no END expected"))
                .arg(Arg::new("settle").long("settle").value_parser(value_parser!(u32).range(1..=3600)).default_value("10").conflicts_with("for").help("with --prod: seconds after 'kernel ready' without a crash or reset"))
                .arg(Arg::new("for").long("for").requires("prod").value_parser(value_parser!(u32).range(1..=3600)).help("with --prod: keep capturing this many seconds after 'kernel ready' (sets --settle, and lengthens --timeout so the run is not cut before it: a 16 s restart row needs --for 30)"))
                .arg(hold_arg())
}

fn def_loop() -> Command {
    report_args(def_loop_base())
}

fn def_diag() -> Command {
    Command::new("diag")
        .about("one read-only diag console command (ver boot up clk mem ps ipc faults wdt) through the running serial logger; mem is the memory collection")
        .arg(port_arg())
        .arg(Arg::new("command").required(true))
        .arg(Arg::new("json").long("json").value_parser(value_parser!(PathBuf)).help("save the reply's records as JSON"))
        .arg(hold_arg())
}

fn shot_args(c: Command) -> Command {
    c.arg(Arg::new("out").required(true).value_parser(value_parser!(PathBuf)).help("the PNG to write"))
        .arg(Arg::new("scale").long("scale").value_parser(value_parser!(u32).range(1..=8)).default_value("1").help("sample every n-th pixel: a 720x720 frame is 1 MB of console text at worst (about 10 to 170 s at 115200 baud); --scale 2 is a quarter"))
        .arg(Arg::new("panel").long("panel").action(ArgAction::SetTrue).help("keep the panel's scan-out order (turned 90 degrees); the default is the upright picture"))
        .arg(Arg::new("region").long("region").help("x,y,w,h of the glass to take (a part of the screen is faster)"))
}

fn def_screenshot() -> Command {
    shot_args(
        Command::new("screenshot")
            .about("(#916) the frame on the glass of a sys-dev-prod badge as a PNG: sends the `screen` word through the running serial logger, reassembles the console lines (CRC per line), asks again for lost rows (#963); exit 1 when rows are still missing (magenta) or the screen changed")
            .arg(port_arg()),
    )
    .arg(hold_arg())
}

fn def_screenshot_decode() -> Command {
    Command::new("screenshot-decode")
        .about("(#916) the PNG of the last `screen` capture in a saved console log (a `run --send \"screen\"` log, the serial log)")
        .arg(Arg::new("log").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("panel").long("panel").action(ArgAction::SetTrue).help("keep the panel's scan-out order"))
        .arg(Arg::new("out").required(true).value_parser(value_parser!(PathBuf)).help("the PNG to write"))
}

fn def_set_trial() -> Command {
    Command::new("set-trial")
        .about("put a kernel slot in TRIAL for an image sha, preferred, in the stage's bootstate record format (CRC included), the way the kernel's writer would; reads and writes the bootstate partition (sector the stage did not pick), hard-reset (EN) at the end")
        .arg(port_arg())
        .arg(Arg::new("slot").long("slot").required(true).help("kernel_a or kernel_b"))
        .arg(Arg::new("sha").long("sha").required(true).help("the image's SHA-256 in hex (64 digits, or its first 8 bytes as 16)"))
        .arg(Arg::new("image").long("image").required(true).value_parser(value_parser!(PathBuf)).help("the slot's image (an esptool app image): checked as the stage would, and its SHA-256 must start with --sha"))
        .arg(Arg::new("force").long("force").action(ArgAction::SetTrue).help("also replace the only GOOD slot"))
        .arg(hold_arg())
}

fn def_scenario() -> Command {
    Command::new("scenario")
        .about("(#809) run a hardware test procedure from bench/scenarios/<name>.toml as ONE job: steps (flash, reset, load-ram, set-trial), log regex waits with timeouts, assertions; prints one JSON line {scenario, build, pass, failures, secs, log}, keeps the full log, exit 1 on a failed assertion; a crash line is decoded with decode-crash. Built in: c6-link, first-interactive-boot, boot-rollback, compositor-recovery")
        .arg(Arg::new("name").required(true).help("a built-in scenario name (or the name inside --file)"))
        .arg(port_arg())
        .arg(Arg::new("file").long("file").value_parser(value_parser!(PathBuf)).help("a scenario file instead of the built-in one (its send words are checked against the same allowlist)"))
        .arg(Arg::new("image").long("image").value_parser(value_parser!(PathBuf)).help("the slot image (an esptool app image) for flash and set-trial steps"))
        .arg(Arg::new("slot").long("slot").help("the app slot for flash and set-trial steps (kernel_a or kernel_b)"))
        .arg(Arg::new("ram-image").long("ram-image").value_parser(value_parser!(PathBuf)).help("the RAM image (ELF or bin) for load-ram steps"))
        .arg(Arg::new("upload").long("upload").value_parser(value_parser!(PathBuf)).help("(#861) the update's files for a step with `upload = true`: the P4 slot image followed by the C6 bundle (up to 5 MiB), sent by `p4up upload` and `p4up c6 upload`"))
        .arg(Arg::new("p4-len").long("p4-len").value_parser(value_parser!(u32)).help("(#861) the slot image's length inside --upload"))
        .arg(Arg::new("manifest").long("manifest").value_parser(value_parser!(PathBuf)).help("(#861) the signed manifest bytes (tools/sign_update.py) the scenario's `p4up manifest` word sends, as `p4up put` chunks and `p4up verify`; a damaged or truncated file is the row"))
        .arg(Arg::new("log").long("log").value_parser(value_parser!(PathBuf)).help("keep the full log here (default scenario-<name>.log in the working directory)"))
        .arg(hold_arg())
}

fn def_check_image() -> Command {
    Command::new("check-image")
        .about("the v3 RAM image limits: <kernel.elf> <kernel.bin>, or --ram-text <elf>, or --slot <slot image> (what run, recover and deploy accept: the ESP image, its bundle header and bounds against the 6 MiB slot)")
        .arg(Arg::new("files").required(true).num_args(1..=2).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("ram-text").long("ram-text").action(ArgAction::SetTrue))
        .arg(Arg::new("slot").long("slot").action(ArgAction::SetTrue).conflicts_with("ram-text"))
}

fn def_image_size() -> Command {
    Command::new("image-size")
        .about("(#808, host only) the sections and regions of a kernel ELF: SRAM LOAD and its headroom to the flash-boot and ROM-download limits, NOLOAD, KCOLD, PSRAM, top symbols; tools/image_size.py")
        .arg(Arg::new("elf").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("top").long("top").value_parser(value_parser!(u32).range(1..=500)).help("rows per table (default 15)"))
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
}

fn def_image_diff() -> Command {
    Command::new("image-diff")
        .about("(#808, host only) growth between two kernel ELFs: regions, sections, headroom, symbols grown and shrunk; tools/image_size.py")
        .arg(Arg::new("old").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("new").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("top").long("top").value_parser(value_parser!(u32).range(1..=500)))
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
}

fn def_analyze() -> Command {
    Command::new("analyze")
        .about("(#857, host only) read a saved badge log as one compact summary: boot, per-processor records, crashes, errors collapsed by pattern, memory pools, and what the log cannot show (no verdict of healthy, ever); opens no serial port")
        .arg(Arg::new("log").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue).help("the summary as JSON (one object) for an agent"))
}

fn def_log_diff() -> Command {
    Command::new("log-diff")
        .about("(#857, host only) what changed between the summaries of two saved logs (build, crashes, errors new and gone, memory, gaps); exit 1 when they differ")
        .arg(Arg::new("before").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("after").required(true).value_parser(value_parser!(PathBuf)))
}

fn cmd_analyze(m: &ArgMatches) -> Result<i32> {
    let p = m.get_one::<PathBuf>("log").expect("required");
    let s = crate::analyze::analyze(&String::from_utf8_lossy(&read_file(p)?));
    let name = p.file_name().map_or("log".into(), |n| n.to_string_lossy().into_owned());
    if m.get_flag("json") {
        println!("{}", s.to_json(&name).render_line());
    } else {
        print!("{}", s.to_text(&name));
    }
    Ok(0)
}

fn cmd_log_diff(m: &ArgMatches) -> Result<i32> {
    let load = |k: &str| -> Result<crate::analyze::Summary> {
        let p = m.get_one::<PathBuf>(k).expect("required");
        Ok(crate::analyze::analyze(&String::from_utf8_lossy(&read_file(p)?)))
    };
    let d = crate::analyze::diff(&load("before")?, &load("after")?);
    if d.is_empty() {
        println!("log-diff: no difference in what the summaries hold");
        return Ok(0);
    }
    for l in &d {
        println!("{l}");
    }
    Ok(1)
}

fn def_decode_crash() -> Command {
    Command::new("decode-crash")
        .about("(#808, host only) decode the crash lines of a console log with the exact ELF of its build id (banner id; the build archive or target/lichen); refuses another build's ELF; tools/decode_crash.py")
        .arg(Arg::new("log").required(true).value_parser(value_parser!(PathBuf)))
        .arg(Arg::new("elf").long("elf").value_parser(value_parser!(PathBuf)).help("this ELF, still checked for the build id"))
        .arg(Arg::new("build-id").long("build-id").help("when the log has no boot banner"))
        .arg(Arg::new("archive").long("archive").value_parser(value_parser!(PathBuf)).help("ELF archive (default $LICHEN_ELF_ARCHIVE or ~/.local/state/lichen-elfs)"))
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
}

fn def_c6img() -> Command {
    Command::new("c6img").about("the C6 restore bundle (#719); host only, writes nothing to the badge").subcommand_required(true).subcommand(
        Command::new("pack")
            .about("pack bootloader@0x0, partition-table@0x8000, ota_data@0xd000 and the app@0x10000 of a c6/ build into a c6img bundle (the c6-dev image reads it from the bundle area of its own P4 slot, slot + 0x90000)")
            .arg(Arg::new("build-dir").required(true).value_parser(value_parser!(PathBuf)).help("the c6/ (or c6/ref_slave/) build directory"))
            .arg(Arg::new("out").short('o').long("out").required(true).value_parser(value_parser!(PathBuf)))
            .arg(Arg::new("label").long("label").help("label (default: project_version of project_description.json)")),
    ).subcommand(
        Command::new("manifest")
            .about("the 64-byte C6 manifest a P4 kernel slot embeds (#734): fw_id, link major, stage and kernel length, CRC-32, MD5")
            .arg(Arg::new("stage").required(true).value_parser(value_parser!(PathBuf)))
            .arg(Arg::new("kernel").required(true).value_parser(value_parser!(PathBuf)))
            .arg(Arg::new("out").short('o').long("out").required(true).value_parser(value_parser!(PathBuf)))
            .arg(Arg::new("label").long("label").required(true).help("the C6 kernel's fw_id (its commit, 8 hex)"))
            .arg(
                Arg::new("link-major")
                    .long("link-major")
                    .required(true)
                    .value_parser(value_parser!(u8))
                    .help("lichen_link::VERSION_MAJOR the C6 kernel was built with"),
            ),
    )
    .subcommand(
        Command::new("pack-lichen")
            .about("pack the Lichen C6 layout (#735, #734): the C6 stage@0x0, a selector naming the slot, and the kernel in slot a (0x10000) or b (0x400000), into a c6img bundle")
            .arg(Arg::new("stage").required(true).value_parser(value_parser!(PathBuf)).help("boot/target/c6stage/stage-c6.bin"))
            .arg(Arg::new("kernel").required(true).value_parser(value_parser!(PathBuf)).help("c6/target/kernel-c6.bin"))
            .arg(Arg::new("out").short('o').long("out").required(true).value_parser(value_parser!(PathBuf)))
            .arg(Arg::new("label").long("label").required(true).help("label: the kernel's fw_id (its commit, 8 hex)"))
            .arg(
                Arg::new("slot")
                    .long("slot")
                    .default_value("a")
                    .value_parser(["a", "b"])
                    .help("the C6 kernel slot the bundle writes and selects"),
            ),
    )
}

fn cmd_c6img(m: &ArgMatches) -> Result<i32> {
    let (s, out) = match m.subcommand() {
        Some(("pack", s)) => {
            let dir = s.get_one::<PathBuf>("build-dir").expect("required");
            (s, c6img::pack_build(dir, s.get_one::<String>("label").map(String::as_str))?)
        }
        Some(("manifest", s)) => {
            let stage = read_file(s.get_one::<PathBuf>("stage").expect("required"))?;
            let kernel = read_file(s.get_one::<PathBuf>("kernel").expect("required"))?;
            let label = s.get_one::<String>("label").expect("required");
            let major = *s.get_one::<u8>("link-major").expect("required");
            let out = c6img::manifest(&stage, &kernel, label, major)?;
            println!("c6 manifest: fw {label} link major {major}, stage {} B, kernel {} B", stage.len(), kernel.len());
            (s, out.to_vec())
        }
        Some(("pack-lichen", s)) => {
            let stage = read_file(s.get_one::<PathBuf>("stage").expect("required"))?;
            let kernel = read_file(s.get_one::<PathBuf>("kernel").expect("required"))?;
            let label = s.get_one::<String>("label").expect("required");
            let slot = u8::from(s.get_one::<String>("slot").map(String::as_str) == Some("b"));
            let out = c6img::pack_lichen(&stage, &kernel, label, slot)?;
            println!(
                "c6img: {} B of {} B, label {label}, stage@0x0:{} selector@0x8000 kernel@{:#x}:{} (slot {})",
                out.len(),
                boot_core::c6img::BUNDLE_MAX,
                stage.len(),
                boot_core::c6::slot_range(slot).start,
                kernel.len(),
                boot_core::c6::slot_name(slot)
            );
            (s, out)
        }
        _ => return usage("c6img pack <build dir> -o <file> | c6img pack-lichen <stage> <kernel> -o <file> --label L"),
    };
    write_file(s.get_one::<PathBuf>("out").expect("required"), &out)?;
    Ok(0)
}

/// The report of `runs`; `reset` is what the runs did to the badge (`report::RESET_EN`, `RESET_NONE`, or
/// `RESET_UNKNOWN` for saved logs), set as conditions.
pub(crate) fn kv_report(m: &ArgMatches, runs: Vec<report::RunEntry>, reset: &[(&str, &str)]) -> Result<i32> {
    let conditions = opt_kv(m, "condition");
    report::check_reset_condition(&conditions, reset).map_err(BenchError::Usage)?;
    let r = report::BenchReport {
        commit: m.get_one::<String>("commit").cloned().unwrap_or_else(report::current_commit),
        config: opt_kv(m, "config"),
        conditions: report::with_reset(conditions, reset),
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

pub(crate) fn opt_kv(m: &ArgMatches, id: &str) -> Vec<(String, String)> {
    m.get_many::<(String, String)>(id).into_iter().flatten().cloned().collect()
}

fn cmd_report(m: &ArgMatches) -> Result<i32> {
    let req = required(m);
    let mut runs = Vec::new();
    for p in m.get_many::<PathBuf>("logs").into_iter().flatten() {
        let text = String::from_utf8_lossy(&read_file(p)?).into_owned();
        let label = p.file_name().map_or("log".into(), |n| n.to_string_lossy().into_owned());
        runs.push(report::RunEntry::from_log_profile(&label, &text, &req, m.get_flag("prod")));
    }
    for e in &runs {
        println!("{}\n", crate::logparse::render(&e.report, &e.problems));
    }
    kv_report(m, runs, report::RESET_UNKNOWN)
}

/// The host tools of tools/ that these verbs front (#808): one place, so the memory-map constants stay in check_image.py.
pub(crate) fn run_tool(script: &str, args: &[String]) -> Result<i32> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tools/");
    let st = std::process::Command::new("python3")
        .arg("-I")
        .arg(format!("{path}{script}"))
        .args(args)
        .status()
        .map_err(|e| BenchError::Usage(format!("cannot run python3 {script}: {e}")))?;
    Ok(st.code().unwrap_or(2))
}

fn path_str(m: &ArgMatches, k: &str) -> String {
    m.get_one::<PathBuf>(k).expect("required").to_string_lossy().into_owned()
}

fn tool_flags(m: &ArgMatches) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(n) = m.get_one::<u32>("top") {
        a.extend(["--top".to_string(), n.to_string()]);
    }
    if m.get_flag("json") {
        a.push("--json".into());
    }
    a
}

fn cmd_image_size(m: &ArgMatches) -> Result<i32> {
    let mut a = vec!["size".to_string(), path_str(m, "elf")];
    a.extend(tool_flags(m));
    run_tool("image_size.py", &a)
}

fn cmd_image_diff(m: &ArgMatches) -> Result<i32> {
    let mut a = vec!["diff".to_string(), path_str(m, "old"), path_str(m, "new")];
    a.extend(tool_flags(m));
    run_tool("image_size.py", &a)
}

fn cmd_decode_crash(m: &ArgMatches) -> Result<i32> {
    let mut a = vec![path_str(m, "log")];
    for (k, flag) in [("elf", "--elf"), ("archive", "--archive")] {
        if m.get_one::<PathBuf>(k).is_some() {
            a.extend([flag.to_string(), path_str(m, k)]);
        }
    }
    if let Some(b) = m.get_one::<String>("build-id") {
        a.extend(["--build-id".to_string(), b.clone()]);
    }
    if m.get_flag("json") {
        a.push("--json".into());
    }
    run_tool("decode_crash.py", &a)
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
    if m.get_flag("slot") {
        let [img] = files.as_slice() else { return usage("check-image --slot <slot image>") };
        crate::deploy::check_known_good(&read_file(img)?, boot_core::layout::KERNEL_A.size, "the slot image")?;
        println!("check-image: slot image clean");
        return Ok(0);
    }
    let errs = match (m.get_flag("ram-text"), files.as_slice()) {
        (true, [elf]) => image::check_ram_text(&read_file(elf)?),
        (false, [elf, bin]) => {
            let (elf, bin) = (read_file(elf)?, read_file(bin)?);
            image::check_elf(&elf).and_then(|mut e| {
                e.extend(image::check_bin(&bin)?);
                Ok(e)
            })
        }
        _ => return usage("check-image <kernel.elf> <kernel.bin> | --ram-text <elf> | --slot <slot image>"),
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

pub fn read_file(p: &Path) -> Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| BenchError::Usage(format!("cannot read {}: {e}", p.display())))
}

pub fn write_file(p: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(p, data).map_err(|e| io(&format!("write {}", p.display()), e))
}

/// The PERF values a run printed, one line per metric (the ratchet is the `perf` subcommand's).
pub(crate) fn print_perf(log: &str) {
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
        Some(("write-region", s)) => badgecmd::cmd_write_region(s, env),
        Some(("read-region", s)) => badgecmd::cmd_read_region(s, env),
        Some(("run", s)) => badgecmd::cmd_run(s, env),
        Some(("load-ram", s)) => badgecmd::cmd_load_ram(s, env),
        Some(("report", s)) => cmd_report(s),
        Some(("perf", s)) => cmd_perf(s),
        Some(("check-image", s)) => cmd_check_image(s),
        Some(("image-size", s)) => cmd_image_size(s),
        Some(("image-diff", s)) => cmd_image_diff(s),
        Some(("decode-crash", s)) => cmd_decode_crash(s),
        Some(("analyze", s)) => cmd_analyze(s),
        Some(("log-diff", s)) => cmd_log_diff(s),
        Some(("deploy", s)) => badgecmd::cmd_deploy(s, env),
        Some(("recover", s)) => badgecmd::cmd_recover(s, env),
        Some(("loop", s)) => badgecmd::cmd_loop(s, env),
        Some(("diag", s)) => badgecmd::cmd_diag(s, env),
        Some(("screenshot", s)) => badgecmd::cmd_screenshot(s, env),
        Some(("screenshot-decode", s)) => badgecmd::cmd_screenshot_decode(s),
        Some(("set-trial", s)) => badgecmd::cmd_set_trial(s, env),
        Some(("scenario", s)) => badgecmd::cmd_scenario(s, env),
        Some(("c6img", s)) => cmd_c6img(s),
        Some(("soak", s)) => crate::soak::cmd_soak(s, env),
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
    fn scenario_takes_a_name_a_port_and_its_inputs() {
        let p = "/dev/serial/by-id/x";
        let get = |a: &[&str]| command().try_get_matches_from(std::iter::once("lichen-bench").chain(a.iter().copied()));
        let m =
            get(&["scenario", "c6-link", p, "--image", "k.bin", "--slot", "kernel_b", "--ram-image", "r.elf"]).unwrap();
        let s = m.subcommand_matches("scenario").unwrap();
        assert_eq!(s.get_one::<String>("name").map(String::as_str), Some("c6-link"));
        assert!(get(&["scenario", p]).is_err(), "a name and a port are required");
        assert_eq!(s.get_one::<String>("port").map(String::as_str), Some(p));
    }

    #[test]
    fn the_command_line_is_well_formed() {
        command().debug_assert();
    }

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    /// #808: the host tool verbs front tools/*.py; a log with no crash decodes to nothing, a missing ELF is an input error.
    #[test]
    fn image_and_crash_verbs_run_their_tools() {
        let d = crate::lock::tests::tmpdir("tools808");
        let env = Env { port: None, host: None, lock_dir: d.join("logs") };
        let log = d.join("ok.log");
        std::fs::write(&log, "boot ok\n").unwrap();
        assert_eq!(dispatch(&args(&["decode-crash", log.to_str().unwrap()]), &env).unwrap(), 0);
        let missing = d.join("none.elf");
        assert_eq!(dispatch(&args(&["image-size", missing.to_str().unwrap()]), &env).unwrap(), 2);
    }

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
        let sha8: String = k[k.len() - 32..][..8].iter().map(|b| format!("{b:02x}")).collect();
        let (k, r, m) = (kp.display().to_string(), rp.display().to_string(), mp.display().to_string());
        let v: Vec<Vec<&str>> = vec![
            vec!["load-ram", P, &r, "--follow", "--send", "ver", "--send", "boot"],
            vec!["write-region", P, "0x20000", &k],
            vec!["read-region", P, "0x8000", "0x1000", "/dev/null"],
            vec!["run", P, &k, "--slot", "ota_0", "--recover", &k],
            vec!["run", P, "--reset-only"],
            vec!["load-ram", P, &r],
            vec!["deploy", P, &m],
            vec!["recover", P, "--image", &k, "--slot", "ota_0"],
            vec!["loop", P, "--cycles", "2", "--recover", &k, "--slot", "ota_0"],
            vec!["loop", P, "--cycles", "2", "--lifecycle", "heartbeat"],
            vec!["diag", P, "mem"],
            vec!["soak", P, "--hours", "1", "--no-app", "--out", "/nonexistent/soak-run"],
            vec!["set-trial", P, "--slot", "kernel_b", "--sha", &sha8, "--image", &k],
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
    fn a_lifecycle_loop_refuses_a_prod_target_before_touching_the_badge() {
        let d = crate::lock::tests::tmpdir("cli-prod-lifecycle");
        let env = Env { port: Some(P.into()), host: Some("flash-host".into()), lock_dir: d.join("logs") };
        let a: Vec<String> = ["loop", P, "--cycles", "1", "--lifecycle", "worker0", "--prod"].map(String::from).into();
        let m = refusal(&a, &env);
        assert!(m.contains("prod image has none") && m.contains("bench image"), "{m}");
        assert!(!d.join("logs").join(crate::lock::BENCH_LOCK).exists());
    }

    #[test]
    fn every_badge_command_refuses_without_the_configured_port() {
        let d = crate::lock::tests::tmpdir("cli-port");
        let env = Env { port: None, host: Some("flash-host".into()), lock_dir: d.join("logs") };
        for a in badge_commands(&d) {
            assert!(refusal(&a, &env).contains("port"), "{a:?}");
            assert!(!d.join("logs").join(crate::lock::BENCH_LOCK).exists(), "{a:?}: no lock for a wrong port");
        }
    }

    #[test]
    fn every_badge_command_refuses_while_main_holds_the_bench() {
        let d = crate::lock::tests::tmpdir("cli-lock");
        std::fs::create_dir_all(d.join("logs")).unwrap();
        std::fs::write(d.join("logs").join(crate::lock::BENCH_LOCK), b"").unwrap();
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
    fn check_image_slot_takes_a_bundled_image_and_refuses_one_past_the_slot() {
        let d = crate::lock::tests::tmpdir("cli-slot-check");
        let env = Env { port: None, host: None, lock_dir: d.join("logs") };
        let k = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        let put = |name: &str, data: Vec<u8>| {
            let p = d.join(name);
            std::fs::write(&p, data).unwrap();
            p.display().to_string()
        };
        let ok = put("ok.bin", crate::bundle::tests::with_bundle(&k, 2));
        let kernel_only = put("k.bin", k.clone());
        let big = put("big.bin", crate::bundle::tests::sized(&k, 2, 0x30_0000));
        let junk = put("junk.bin", vec![0xE9; 100]);
        assert_eq!(dispatch(&args(&["check-image", "--slot", &ok]), &env).unwrap(), 0);
        assert_eq!(dispatch(&args(&["check-image", "--slot", &kernel_only]), &env).unwrap(), 0);
        assert!(dispatch(&args(&["check-image", "--slot", &big]), &env).is_err(), "ends past the slot");
        assert!(dispatch(&args(&["check-image", "--slot", &junk]), &env).is_err(), "not an ESP image");
    }

    #[test]
    fn a_reset_condition_that_contradicts_the_run_is_refused_before_the_lock() {
        let d = crate::lock::tests::tmpdir("cli-reset");
        let env = Env { port: Some(P.into()), host: None, lock_dir: d.join("logs") };
        for a in [
            vec!["run", P, "--reset-only", "--condition", "reset=power-cycle"],
            vec!["loop", P, "--cycles", "1", "--condition", "reset=cold-boot"],
            vec!["run", P, "--reset-only", "--condition", "method=power"],
        ] {
            assert!(
                matches!(dispatch(&args(&a), &env), Err(BenchError::Usage(m)) if m.contains("does not match this run")),
                "{a:?}"
            );
        }
        assert!(!d.join("logs").exists(), "nothing taken");
    }

    #[test]
    fn a_bad_send_word_is_a_usage_error_before_the_lock() {
        let d = crate::lock::tests::tmpdir("cli-send");
        let rp = d.join("ram.bin");
        std::fs::write(&rp, crate::image::tests::binimg(0x4FF10000, &[(0x4FF10000, 0x10)])).unwrap();
        let r = rp.display().to_string();
        let env = Env { port: Some(P.into()), host: Some("flash-host".into()), lock_dir: d.join("logs") };
        for bad in ["ver;reboot", "VER", "x\ny"] {
            let a = ["load-ram", P, &r, "--follow", "--send", bad];
            assert!(matches!(dispatch(&args(&a), &env), Err(BenchError::Usage(_))), "{bad:?}");
        }
        assert!(!d.join("logs").exists(), "refused before the lock");
    }

    #[test]
    fn a_bad_send_word_on_run_and_loop_is_a_usage_error_before_the_lock() {
        let d = crate::lock::tests::tmpdir("cli-send-run");
        let env = Env { port: Some(P.into()), host: Some("flash-host".into()), lock_dir: d.join("logs") };
        for bad in ["ver;reboot", "VER", "x\ny"] {
            for a in [vec!["run", P, "--reset-only", "--send", bad], vec!["loop", P, "--cycles", "1", "--send", bad]] {
                assert!(matches!(dispatch(&args(&a), &env), Err(BenchError::Usage(_))), "{a:?}");
            }
        }
        assert!(!d.join("logs").exists(), "refused before the lock");
        let ok = ["run", P, "--reset-only", "--prod", "--for", "35", "--send", "svckill 4", "--reply-timeout", "10"];
        assert!(command().try_get_matches_from(std::iter::once("lichen-bench").chain(ok)).is_ok());
    }

    /// #745: the allowed range is in the help, and the refusal names it.
    #[test]
    fn timeout_ranges_are_in_the_help_and_the_error() {
        let help = |sub: &str| {
            let mut c = command();
            c.find_subcommand_mut(sub).unwrap().render_long_help().to_string()
        };
        assert!(help("load-ram").contains("1..=900") && help("load-ram").contains("1100 s + 3"));
        assert!(help("run").contains("(1..=3600)"));
        let e = command()
            .try_get_matches_from(["lichen-bench", "load-ram", "/dev/x", "i.bin", "--timeout", "901"])
            .unwrap_err();
        assert!(e.to_string().contains("1..=900"), "{e}");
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
