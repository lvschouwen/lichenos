//! `soak` (#663, run 3): a sample of the badge every `--every` seconds for `--hours`, each one a short job of its own
//! through the serial logger's console socket. What has to last is on the badge and in `<out>/samples.jsonl`, not in
//! this process: the same command goes on with the same run as long as the badge was not reset, and the serial log is
//! read from where the last read ended. The verdict is [`crate::soak_judge`]'s, from the file alone.
//!
//! Nothing here resets or repairs the badge, except `--recover` after three samples it did not answer.
use crate::badgecmd::{self, Env};
use crate::cli::{read_file, write_file};
use crate::diag::{self, Cmd};
use crate::error::{io, usage, BenchError, Result};
use crate::json::Json;
use crate::remote::{Remote, LOG_CHUNK};
use crate::soak_judge::{self as judge, Limits, Plan, Verdict, MISSED_IN_A_ROW};
use crate::transport::Transport;
use crate::{benchlog, deploy, report};
use clap::{value_parser, Arg, ArgAction, ArgMatches, Command};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The records of a run in `--out`.
pub const SAMPLES: &str = "samples.jsonl";
/// Reads of `ps` an app's start and end may take.
const SMOKE_POLLS: u32 = 10;
/// Log reads in one sample: more than the badge can print between two, after a long break too.
const LOG_READS: usize = 64;

pub fn command() -> Command {
    let text = |name: &'static str, help: &'static str| Arg::new(name).long(name).help(help);
    let path = |name: &'static str, help: &'static str| text(name, help).value_parser(value_parser!(PathBuf));
    Command::new("soak")
        .about("(#663) watch the badge for hours: every --every s one sample over the diag console (up boot clk mem ps faults wdt ipc, through the running serial logger) and the serial log's new lines, appended to <out>/samples.jsonl; the same command goes on with a stopped run. Verdict against perf/soak.toml: exit 0 PASS, 1 FAIL (a reset ends the run), 4 INCOMPLETE. It never resets the badge unless --recover names an image")
        .arg(Arg::new("port").required(true).help("the P4's /dev/serial/by-id/ path"))
        .arg(Arg::new("hours").long("hours").required(true).value_parser(value_parser!(f64)).help("the run's length, a part of an hour too (0.17 is about 10 minutes), up to 168"))
        .arg(Arg::new("every").long("every").value_parser(value_parser!(u32).range(10..=600)).default_value("60").help("seconds from one sample to the next (10..=600)"))
        .arg(path("out", "the run's directory").required(true))
        .arg(path("limits", "the limits file (default perf/soak.toml)"))
        .arg(text("app", "an app to start and stop once an hour (run, then kill; the image must have it)").conflicts_with("no-app"))
        .arg(Arg::new("no-app").long("no-app").action(ArgAction::SetTrue).help("start no app: the report says so"))
        .arg(path("recover", "known-good image written to --slot when three samples in a row got no answer; the run has failed then").requires("slot"))
        .arg(text("slot", "the app slot for --recover"))
        .arg(path("report", "write the report page here (perf/results/soak-<build>.md)"))
        .arg(text("commit", "commit id for the report (default: git rev-parse --short=8 HEAD)"))
        .arg(Arg::new("condition").long("condition").action(ArgAction::Append).value_parser(report::parse_kv).help("key=value for the report, repeatable"))
        .arg(Arg::new("i-hold-bench").long("i-hold-bench").action(ArgAction::SetTrue).help("run under main's bench.lock"))
}

/// Wall time, and the wait for the next sample.
pub trait Clock {
    fn now(&mut self) -> u64;
    fn sleep(&mut self, secs: u64);
}

struct System;

impl Clock for System {
    fn now(&mut self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
    fn sleep(&mut self, secs: u64) {
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
}

/// The records so far. A line torn by the end of the process that wrote it is left out.
pub fn load(dir: &Path) -> Result<Vec<Json>> {
    match std::fs::read_to_string(dir.join(SAMPLES)) {
        Ok(text) => Ok(text.lines().filter_map(Json::parse).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(io(SAMPLES, e)),
    }
}

/// The file is opened by its name for every sample, for hours: never through a link, and never a second name of another file.
fn append(dir: &Path, records: &mut Vec<Json>, record: Json) -> Result<()> {
    const O_NOFOLLOW: i32 = 0o400_000;
    let path = dir.join(SAMPLES);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(O_NOFOLLOW)
        .open(&path)
        .map_err(|e| io(SAMPLES, e))?;
    if f.metadata().map_err(|e| io(SAMPLES, e))?.nlink() != 1 {
        return usage("samples.jsonl has a second name: give the run a directory of its own");
    }
    let torn = std::fs::read(&path).is_ok_and(|d| d.last().is_some_and(|&b| b != b'\n'));
    let line = format!("{}{}\n", if torn { "\n" } else { "" }, record.render_line());
    f.write_all(line.as_bytes()).map_err(|e| io(SAMPLES, e))?;
    records.push(record);
    Ok(())
}

/// Where the next log read starts: the log's inode and the bytes read, 0 0 before the first read.
fn cursor(records: &[Json]) -> (u64, u64) {
    let at = |l: &Json, k: &str| l.get(k).and_then(Json::as_f64).map(|v| v as u64);
    records
        .iter()
        .rev()
        .filter_map(|r| r.get("log"))
        .find_map(|l| Some((at(l, "ino")?, at(l, "to")?)))
        .unwrap_or((0, 0))
}

/// The log's new lines, whole ones only, as one `log` record.
fn read_log(t: &mut dyn Transport, ino: u64, from: u64) -> Result<Json> {
    let (mut ino, mut from) = (ino, from);
    let (mut lost, mut logger, mut text) = (false, true, Vec::new());
    for _ in 0..LOG_READS {
        let out = t.run(&Remote::LogSince { ino, from })?;
        let bad = || BenchError::Bench("the serial log could not be read".into());
        let nl = out.stdout.iter().position(|&b| b == b'\n').filter(|_| out.code == 0).ok_or_else(bad)?;
        let head =
            diag::parse_reply(&format!("{}\nok", String::from_utf8_lossy(&out.stdout[..nl]))).map_err(|_| bad())?;
        let head = head.records.first().filter(|r| r.tag == "log").ok_or_else(bad)?;
        let get = |k: &str| head.get(k).and_then(|v| v.parse::<u64>().ok()).ok_or_else(bad);
        let data = &out.stdout[nl + 1..];
        let whole = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        // a line longer than a whole read would never end: it is passed over
        let used = if whole == 0 && data.len() >= LOG_CHUNK { data.len() } else { whole };
        let at = get("ino")?;
        let rotated = ino != 0 && at != ino;
        (ino, from) = (at, get("from")? + used as u64);
        lost |= get("lost")? != 0;
        logger &= get("logger")? != 0;
        text.extend_from_slice(&data[..used]);
        // on with the next piece after a full read, and after the rotated file (`more`: the new one is still unread)
        let more = head.get("more") == Some("1");
        if used == 0 && !rotated || data.len() < LOG_CHUNK && !more {
            break;
        }
    }
    let seen = judge::scan(&String::from_utf8_lossy(&text));
    let list = |v: Vec<String>| Json::Arr(v.into_iter().map(Json::Str).collect());
    Ok(Json::obj(vec![
        ("ino", Json::Num(ino as f64)),
        ("to", Json::Num(from as f64)),
        ("lost", Json::Num(u8::from(lost).into())),
        ("logger", Json::Num(u8::from(logger).into())),
        ("crash", list(seen.crash)),
        ("watchdog", list(seen.watchdog)),
        ("boot", list(seen.boot)),
    ]))
}

/// Why a sample is missed: `silent` (no reply from the badge), `badge` (a reply that is none) or `host`.
type Miss = (&'static str, String);

fn ask(t: &mut dyn Transport, port: &str, cmd: Cmd) -> std::result::Result<diag::Reply, Miss> {
    let line = cmd.line().unwrap_or_default();
    match diag::request(t, port, &cmd) {
        Ok(r) => match &r.err {
            Some(e) => Err(("badge", format!("{line}: err {e}"))),
            None => Ok(r),
        },
        Err(e) if e.to_string().contains("no ok or err line") => Err(("silent", e.to_string())),
        Err(e) => Err(("host", e.to_string())),
    }
}

fn field(r: &diag::Reply, tag: &str, key: &str) -> std::result::Result<String, Miss> {
    let v = r.records.iter().find(|x| x.tag == tag).and_then(|x| x.get(key));
    v.map(String::from).ok_or_else(|| ("badge", format!("a reply without {tag} {key}=")))
}

fn number(r: &diag::Reply, tag: &str, key: &str) -> std::result::Result<Json, Miss> {
    let v = field(r, tag, key)?;
    v.parse().map(Json::Num).map_err(|_| ("badge", format!("{tag} {key}={v} is no number")))
}

/// The temperature records of `clk` (#860), one object per sensor that gave a reading. An image from before them has none.
fn heat(clk: &diag::Reply) -> Json {
    let one = |r: &diag::Record| {
        let get = |k: &str| r.get(k)?.parse().ok().map(Json::Num);
        (get("peak_mc")? != Json::Num(0.0)).then_some(())?;
        Some(Json::obj(vec![
            ("sensor", Json::Str(r.get("sensor")?.into())),
            ("mc", get("mc")?),
            ("peak_mc", get("peak_mc")?),
            ("rise_mc", get("rise_mc")?),
        ]))
    };
    Json::Arr(clk.find("heat").filter_map(one).collect())
}

fn collect(t: &mut dyn Transport, port: &str) -> std::result::Result<Vec<(&'static str, Json)>, Miss> {
    let ver = ask(t, port, Cmd::Ver)?;
    let up = ask(t, port, Cmd::Up)?;
    let boot = ask(t, port, Cmd::Boot)?;
    let clk = ask(t, port, Cmd::Clk)?;
    let mem = ask(t, port, Cmd::Mem)?;
    let ps = ask(t, port, Cmd::Ps)?;
    let faults = ask(t, port, Cmd::Faults)?;
    let wdt = ask(t, port, Cmd::Wdt)?;
    let ipc = ask(t, port, Cmd::Ipc)?;
    let faults = diag::parse_faults(&faults).map_err(|e| ("badge", e))?;
    let pool = mem.records.iter().find(|r| r.tag == "pool" && r.get("name") == Some("psram"));
    let pool = diag::Reply { records: pool.cloned().into_iter().collect(), err: None };
    let mut procs: Vec<String> =
        ps.find("proc").map(|p| format!("{}:{}", p.get("pid").unwrap_or("?"), p.get("name").unwrap_or("?"))).collect();
    procs.sort();
    Ok(vec![
        ("build", Json::Str(field(&ver, "ver", "build")?)),
        ("up_ms", number(&up, "up", "ms")?),
        ("slot", Json::Str(field(&boot, "boot", "slot")?)),
        ("boot_reset", Json::Str(field(&boot, "boot", "reset")?)),
        ("boot_count", Json::Str(field(&boot, "boot", "count")?)),
        ("degraded", Json::Str(field(&boot, "boot", "degraded")?)),
        ("heat", heat(&clk)),
        ("used", number(&pool, "pool", "used")?),
        ("peak", number(&pool, "pool", "peak")?),
        ("total", number(&pool, "pool", "total")?),
        ("procs", Json::Arr(procs.into_iter().map(Json::Str).collect())),
        ("faults", Json::Num(faults.count as f64)),
        ("fault", faults.newest.map_or(Json::Null, Json::Str)),
        ("feeds", number(&wdt, "wdt", "feeds")?),
        ("since_feed_ms", number(&wdt, "wdt", "since_feed_ms")?),
        ("ipc_dropped", number(&ipc, "ipc", "dropped")?),
    ])
}

/// One app lifecycle when one is due: its record field.
fn smoke(
    t: &mut dyn Transport,
    port: &str,
    plan: &Plan,
    records: &[Json],
    every: f64,
    now: u64,
) -> Option<(&'static str, Json)> {
    let app = plan.app.as_deref()?;
    let done = records.iter().filter(|r| r.get("smoke").is_some()).count() as u64;
    let due = now.saturating_sub(plan.start) >= done * every as u64 && done * (every as u64) < plan.seconds;
    if !due {
        return None;
    }
    Some(match diag::lifecycle_cycle(t, port, app, done as u32 + 1, SMOKE_POLLS) {
        Ok(o) => ("smoke", Json::Arr(o.problems.into_iter().map(Json::Str).collect())),
        // tried again with the next sample
        Err(e) => ("smoke_error", Json::str(e.to_string())),
    })
}

/// One sample, as one job: the log first (it is read even when the badge does not answer), the app cycle if due,
/// then the console's records.
fn tick(
    t: &mut dyn Transport,
    port: &str,
    plan: &Plan,
    records: &[Json],
    limits: &Limits,
    now: u64,
    start: bool,
) -> Json {
    let mut fields = vec![("t", Json::Num(now as f64))];
    let result = t.begin_job(false).map_err(|e| ("host", e.to_string())).and_then(|()| {
        if start {
            benchlog::log(t, &format!("soak start: {} s, every {} s", plan.seconds, plan.every));
        }
        let (ino, from) = cursor(records);
        match read_log(t, ino, from) {
            Ok(log) => fields.push(("log", log)),
            Err(e) => eprintln!("lichen-bench: {e}"),
        }
        fields.extend(smoke(t, port, plan, records, limits.max("smoke_every_s"), now));
        let sample = collect(t, port);
        t.end_job();
        sample
    });
    match result {
        Ok(sample) => {
            fields.push(("kind", Json::str("sample")));
            fields.extend(sample);
        }
        Err((cause, why)) => {
            fields.extend([("kind", Json::str("missed")), ("cause", Json::str(cause)), ("why", Json::Str(why))]);
        }
    }
    Json::obj(fields)
}

fn say(record: &Json, plan: &Plan) {
    let n = |k: &str| record.get(k).and_then(Json::as_f64).unwrap_or(0.0);
    let s = |k: &str| record.get(k).and_then(Json::as_str).unwrap_or("");
    let at = (n("t") as u64).saturating_sub(plan.start);
    if s("kind") == "sample" {
        println!(
            "soak {at}/{} s: up {} ms, used {}, {} faults, fed {} ms ago",
            plan.seconds,
            n("up_ms"),
            n("used"),
            n("faults"),
            n("since_feed_ms")
        );
    } else {
        println!("soak {at}/{} s: MISSED ({}): {}", plan.seconds, s("cause"), s("why"));
    }
}

/// Why `run` returned.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The planned time is over, or the badge was reset: there is nothing to go on with.
    Over,
    /// Three samples in a row were missed; `silent` when the badge answered none of them.
    Stopped { silent: bool },
}

/// Sample until the run is over or three samples in a row are missed.
pub fn run(
    t: &mut dyn Transport,
    port: &str,
    dir: &Path,
    records: &mut Vec<Json>,
    limits: &Limits,
    clock: &mut dyn Clock,
) -> Result<End> {
    let Some(plan) = judge::plan(records) else { return usage(format!("{SAMPLES} does not start a run")) };
    let (mut missed, mut silent, mut shown) = (0, true, Vec::new());
    let mut first = true;
    loop {
        let now = clock.now();
        let record = tick(t, port, &plan, records, limits, now, first);
        first = false;
        say(&record, &plan);
        let ok = record.get("kind").and_then(Json::as_str) == Some("sample");
        silent &= ok || record.get("cause").and_then(Json::as_str) == Some("silent");
        (missed, silent) = if ok { (0, true) } else { (missed + 1, silent) };
        append(dir, records, record)?;
        let v = judge::judge(records, limits);
        // each limit broken is said once, when it first is
        for r in v.rows.iter().filter(|r| r.bad.is_some()) {
            if !shown.contains(&r.key) {
                shown.push(r.key);
                println!("soak: over the limit: {}: {}", r.key, r.bad.as_deref().unwrap_or(""));
            }
        }
        if v.reset.is_some() || now >= plan.start + plan.seconds {
            return Ok(End::Over);
        }
        if missed >= MISSED_IN_A_ROW {
            return Ok(End::Stopped { silent });
        }
        let next = (now + plan.every).min(plan.start + plan.seconds);
        let wait = next.saturating_sub(clock.now());
        clock.sleep(wait);
    }
}

/// `--recover`: the known-good image, written once, after three samples the badge did not answer.
fn recover(
    t: &mut dyn Transport,
    port: &str,
    dir: &Path,
    records: &mut Vec<Json>,
    image: &[u8],
    slot: &str,
    now: u64,
) -> Result<()> {
    println!("soak: the badge answered none of the last {MISSED_IN_A_ROW} samples: writing the --recover image");
    let done = badgecmd::logged(t, badgecmd::Via::Port, "soak-recover", &format!("slot={slot}"), |t| {
        let w = deploy::recover_image(t, port, image, slot)?;
        println!("recovered: {} bytes, sha256 {}; hard-reset (EN)", w.bytes, w.sha256);
        Ok((0, "verified".into()))
    });
    let result = done.as_ref().map_or_else(|e| e.to_string(), |_| "written".into());
    let record =
        Json::obj(vec![("kind", Json::str("recover")), ("t", Json::Num(now as f64)), ("result", Json::Str(result))]);
    append(dir, records, record)?;
    done.map(|_| ())
}

/// The first record of a run, or the check that the command's settings are the run's own.
fn begin(dir: &Path, m: &ArgMatches, records: &mut Vec<Json>, now: u64) -> Result<Plan> {
    let hours = *m.get_one::<f64>("hours").expect("required");
    if !(hours > 0.0 && hours <= 168.0) {
        return usage("--hours is over 0 and at most 168");
    }
    let seconds = (hours * 3600.0).round() as u64;
    let every = u64::from(*m.get_one::<u32>("every").expect("default"));
    let app = m.get_one::<String>("app").cloned();
    if app.is_none() && !m.get_flag("no-app") {
        return usage("name the app to start and stop (--app <name>), or say --no-app");
    }
    if let Some(a) = &app {
        Cmd::Run(a.clone()).line().map_err(BenchError::Usage)?;
    }
    if let Some(p) = judge::plan(records) {
        if (p.seconds, p.every, &p.app) != (seconds, every, &app) {
            return usage(format!(
                "{} holds a run of {} s every {} s, app {}: give the same settings, or another --out",
                dir.display(),
                p.seconds,
                p.every,
                p.app.as_deref().unwrap_or("none")
            ));
        }
        return Ok(p);
    }
    std::fs::create_dir_all(dir).map_err(|e| io("--out", e))?;
    let record = Json::obj(vec![
        ("kind", Json::str("start")),
        ("t", Json::Num(now as f64)),
        ("seconds", Json::Num(seconds as f64)),
        ("every", Json::Num(every as f64)),
        ("app", app.clone().map_or(Json::Null, Json::Str)),
        ("commit", Json::Str(badgecmd::commit_of(m))),
    ]);
    append(dir, records, record)?;
    Ok(Plan { start: now, seconds, every, app })
}

/// Whether nothing more can be sampled: the time is over, or the badge was reset.
fn over(plan: &Plan, records: &[Json], v: &Verdict) -> bool {
    let last = records.last().and_then(|r| r.get("t")).and_then(Json::as_f64).unwrap_or(0.0);
    v.reset.is_some() || records.len() > 1 && last as u64 >= plan.start + plan.seconds
}

fn finish(m: &ArgMatches, records: &[Json], limits: &Limits) -> Result<i32> {
    let v = judge::judge(records, limits);
    let conditions: Vec<(String, String)> =
        m.get_many::<(String, String)>("condition").into_iter().flatten().cloned().collect();
    if let Some(p) = m.get_one::<PathBuf>("report") {
        write_file(p, judge::page(records, &v, limits, &conditions).as_bytes())?;
    }
    println!(
        "soak verdict: {} ({} s, {} samples, {} missed, longest gap {} s)",
        v.outcome().name(),
        v.seconds,
        v.samples,
        v.missed,
        v.longest_gap_s
    );
    for p in v.problems() {
        println!("  {p}");
    }
    Ok(v.outcome().exit_code())
}

pub fn cmd_soak(m: &ArgMatches, env: &Env) -> Result<i32> {
    let dir = m.get_one::<PathBuf>("out").expect("required");
    let limits_file =
        m.get_one::<PathBuf>("limits").cloned().unwrap_or_else(|| crate::perf::perf_dir().join("soak.toml"));
    let limits = Limits::parse(&String::from_utf8_lossy(&read_file(&limits_file)?)).map_err(BenchError::Usage)?;
    let image = match m.get_one::<PathBuf>("recover") {
        Some(p) => {
            let data = read_file(p)?;
            deploy::check_known_good(&data, data.len() as u32, "the known-good image")?;
            Some(data)
        }
        None => None,
    };
    let mut clock = System;
    let mut records = load(dir)?;
    let had = !records.is_empty();
    if had {
        let plan = begin(dir, m, &mut records, clock.now())?;
        if over(&plan, &records, &judge::judge(&records, &limits)) {
            println!("soak: the run in {} is over, nothing is sampled", dir.display());
            return finish(m, &records, &limits);
        }
    }
    // the port and the bench lock before a new run is written down
    let mut b = badgecmd::badge(m, env)?;
    let port = b.port.clone();
    begin(dir, m, &mut records, clock.now())?;
    let end = run(&mut b.ssh, &port, dir, &mut records, &limits, &mut clock)?;
    if let End::Stopped { silent } = end {
        println!(
            "soak: stopped, {MISSED_IN_A_ROW} samples in a row were missed; the same command goes on with the run"
        );
        if silent && let Some(data) = &image {
            let slot = m.get_one::<String>("slot").expect("required with --recover");
            // a failed write is recorded and said; the run's verdict still follows
            if let Err(e) = recover(&mut b.ssh, &port, dir, &mut records, data, slot, clock.now()) {
                eprintln!("lichen-bench: the --recover image was not written: {e}");
            }
        }
    }
    let code = finish(m, &records, &limits);
    if b.ssh.begin_job(false).is_ok() {
        let v = judge::judge(&records, &limits);
        benchlog::log(&mut b.ssh, &format!("soak end: {}", v.outcome().name()));
        b.ssh.end_job();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{render, RemoteFile};
    use crate::soak_judge::Outcome;
    use crate::transport::fake::FakeBadge;
    use crate::transport::Output;
    use std::cell::Cell;
    use std::rc::Rc;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
    const T0: u64 = 1_000_000;

    struct TestClock(Rc<Cell<u64>>);

    impl Clock for TestClock {
        fn now(&mut self) -> u64 {
            self.0.get()
        }
        fn sleep(&mut self, secs: u64) {
            self.0.set(self.0.get() + secs);
        }
    }

    /// A badge that answers the console and writes a serial log, by the seconds since the run began.
    struct Sim {
        inner: FakeBadge,
        now: Rc<Cell<u64>>,
        /// (from, to): seconds in which the console gets no answer.
        silent: (u64, u64),
        /// The same with the flash host out of reach.
        unreachable: (u64, u64),
        reset_at: u64,
        leak_at: u64,
        log: String,
        /// (at, line) still to be written to the log.
        later: Vec<(u64, &'static str)>,
        /// The smoke app's pid while it runs, and how often it was started.
        app: Option<u8>,
        cycles: u8,
    }

    impl Sim {
        fn new(now: Rc<Cell<u64>>) -> Sim {
            Sim {
                inner: FakeBadge::new(&crate::region::tests::badge_table()),
                now,
                silent: (0, 0),
                unreachable: (0, 0),
                reset_at: u64::MAX,
                leak_at: u64::MAX,
                log: "12:00:00 [  1.000000] p4.0 kernel ready: 1 apps\n".into(),
                later: Vec::new(),
                app: None,
                cycles: 0,
            }
        }

        fn at(&self) -> u64 {
            self.now.get() - T0
        }

        fn reply(&mut self, line: &str) -> String {
            let at = self.at();
            let up = if at >= self.reset_at { at - self.reset_at } else { at + 500 };
            let used = if at >= self.leak_at { 8192 } else { 4096 };
            let (word, arg) = line.split_once(' ').unwrap_or((line, ""));
            let records = match word {
                "ver" => "ver kernel=lichen-v3 stage=s build=abc123\n".to_string(),
                "up" => format!("up ms={}\n", up * 1000),
                "boot" => "boot slot=0 reset=poweron count=0 apps=all degraded=-\n".into(),
                "clk" => format!(
                    "clk cpu_hz=360000000 psram_hz=120000000\nheat sensor=die mc={} peak_mc=52100 rise_mc=9000\nheat sensor=board mc=0 peak_mc=0 rise_mc=0\n",
                    // a busy bus now and then: no reading
                    if at % 7 == 3 { 0 } else { 37_000 + at % 1000 }
                ),
                "mem" => format!("mem pools=1 procs=1\npool name=psram total=100000 used={used} peak=9000\n"),
                "ps" => {
                    let app =
                        self.app.map_or(String::new(), |p| format!("proc pid={p} name=beat state=run cycles=1\n"));
                    format!("ps count=1\nproc pid=1 name=init state=run cycles=9\n{app}")
                }
                "faults" => "faults count=0\n".into(),
                "wdt" => "wdt enabled=1 timeout_ms=5000 feeds=9 since_feed_ms=97\n".into(),
                "ipc" => "ipc sent=1 recv=1 dropped=0 syscalls=3\n".into(),
                "run" => {
                    self.cycles += 1;
                    self.app = Some(10 + self.cycles);
                    format!("run app={arg} state=requested\n")
                }
                "kill" => {
                    self.app = None;
                    format!("kill pid={arg} state=requested\n")
                }
                other => panic!("{other}"),
            };
            records + "ok\n"
        }
    }

    impl Transport for Sim {
        fn run(&mut self, cmd: &Remote) -> Result<Output> {
            let at = self.at();
            while let Some(i) = self.later.iter().position(|(t, _)| *t <= at) {
                let (_, line) = self.later.remove(i);
                self.log += &format!("12:00:00 {line}\n");
            }
            let ok = |s: String| Ok(Output { code: 0, stdout: s.into_bytes() });
            match cmd {
                Remote::Console { line, .. } => {
                    render(cmd).map_err(BenchError::Refused)?;
                    if at >= self.silent.0 && at < self.silent.1 {
                        return ok(format!(">> {line}\n"));
                    }
                    let reply = self.reply(line);
                    ok(reply)
                }
                Remote::LogSince { ino, from } => {
                    let from = if *ino == 0 { self.log.len() } else { *from as usize };
                    ok(format!("log ino=7 from={from} lost=0 logger=1 more=0\n{}", &self.log[from..]))
                }
                _ => self.inner.run(cmd),
            }
        }
        fn begin_job(&mut self, pause: bool) -> Result<()> {
            if (self.unreachable.0..self.unreachable.1).contains(&self.at()) {
                return crate::error::bench("the flash host is out of reach");
            }
            self.inner.begin_job(pause)
        }
        fn end_job(&mut self) {
            self.inner.end_job();
        }
        fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()> {
            self.inner.put(data, f)
        }
        fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>> {
            self.inner.get(f)
        }
        fn log_line(&mut self, text: &str) -> Result<()> {
            self.log += &format!("12:00:00 {text}\n");
            Ok(())
        }
    }

    fn limits() -> Limits {
        Limits::parse(include_str!("../../perf/soak.toml")).unwrap()
    }

    struct Run {
        dir: PathBuf,
        now: Rc<Cell<u64>>,
        records: Vec<Json>,
        /// Removes the run's folder with the run.
        _tmp: crate::lock::tests::TmpDir,
    }

    impl Run {
        /// A run of `seconds` with a sample a minute.
        fn new(name: &str, seconds: u64, app: Option<&str>) -> (Run, Sim) {
            let tmp = crate::lock::tests::tmpdir(&format!("soak-{name}"));
            let dir = tmp.join("run");
            std::fs::create_dir_all(&dir).unwrap();
            let now = Rc::new(Cell::new(T0));
            let start = Json::obj(vec![
                ("kind", Json::str("start")),
                ("t", Json::Num(T0 as f64)),
                ("seconds", Json::Num(seconds as f64)),
                ("every", Json::Num(60.0)),
                ("app", app.map_or(Json::Null, Json::str)),
                ("commit", Json::str("c0ffee00")),
            ]);
            let mut records = Vec::new();
            append(&dir, &mut records, start).unwrap();
            let sim = Sim::new(now.clone());
            (Run { dir, now, records, _tmp: tmp }, sim)
        }

        fn go(&mut self, sim: &mut Sim) -> (End, Verdict) {
            let end = run(sim, P, &self.dir, &mut self.records, &limits(), &mut TestClock(self.now.clone())).unwrap();
            (end, judge::judge(&self.records, &limits()))
        }
    }

    #[test]
    fn a_quiet_run_passes_and_its_file_gives_the_same_verdict() {
        let (mut r, mut sim) = Run::new("pass", 7200, Some("beat"));
        let (end, v) = r.go(&mut sim);
        assert_eq!((end, v.outcome()), (End::Over, Outcome::Pass), "{:?}", v.problems());
        assert_eq!((v.samples, v.missed, v.seconds, sim.cycles), (121, 0, 7200, 2), "an app cycle an hour");
        assert_eq!((sim.inner.jobs_begun, sim.inner.jobs_ended, sim.inner.pauses), (121, 121, 0), "a job a sample");
        let again = load(&r.dir).unwrap();
        assert_eq!(judge::judge(&again, &limits()).outcome(), Outcome::Pass);
        let page = judge::page(&again, &v, &limits(), &[("cable".into(), "usb-c".into())]);
        for want in [
            "# Soak run (#663): PASS",
            "badge build: abc123",
            "bench commit: c0ffee00",
            "| since_feed_ms | 250 | 157 | 500 | 97 | ok |",
            "- cable: usb-c",
            // the board's sensor gave no reading and has no line
            "## Temperature\n\n- die: 37.0 to 38.0 °C in the samples, highest 52.1 °C, steepest rise that the limit counts 9.0 K in a minute\n\n",
        ] {
            assert!(page.contains(want), "{want} not in {page}");
        }
    }

    #[test]
    fn an_image_without_the_temperatures_gives_a_sample_all_the_same() {
        let clk = |text: &str| heat(&diag::parse_reply(text).unwrap());
        assert_eq!(clk("clk cpu_hz=360000000 psram_hz=120000000\nok"), Json::Arr(vec![]));
        assert_eq!(clk("clk cpu_hz=1 psram_hz=1\nheat sensor=die mc=x peak_mc=2 rise_mc=3\nok"), Json::Arr(vec![]));
        let Json::Arr(one) = clk("clk cpu_hz=1 psram_hz=1\nheat sensor=board mc=-4000 peak_mc=-3000 rise_mc=0\nok")
        else {
            panic!("no list")
        };
        assert_eq!(one.len(), 1, "a cold badge is a reading");
    }

    #[test]
    fn a_reset_in_the_middle_ends_the_run_as_failed() {
        let (mut r, mut sim) = Run::new("reset", 7200, None);
        sim.reset_at = 600;
        let (end, v) = r.go(&mut sim);
        assert_eq!((end, v.outcome()), (End::Over, Outcome::Fail));
        assert_eq!((v.samples, sim.inner.resets), (11, 0), "the first sample after it ends the run; nothing is reset");
        assert!(v.problems()[0].starts_with("reset: uptime 0 ms after 1040000 ms"), "{:?}", v.problems());
    }

    #[test]
    fn a_leak_a_crash_line_and_a_watchdog_line_fail_the_run() {
        let (mut r, mut sim) = Run::new("leak", 7200, None);
        sim.leak_at = 4000;
        sim.later = vec![
            (5000, "[  9.000000] p4.0 KERNEL PANIC: x at 0x4ff01234"),
            (5030, "[  9.100000] p4.0 kernel: core 1 heartbeat silent for 3000 ms"),
        ];
        let (_, v) = r.go(&mut sim);
        let all = v.problems().join("\n");
        assert_eq!(v.outcome(), Outcome::Fail);
        assert!(all.contains("used_growth_bytes: PSRAM in use grew by 4096 bytes"), "{all}");
        assert!(all.contains("crash_lines: 1 in the serial log, the first: [  9.000000] p4.0 KERNEL PANIC"), "{all}");
        assert!(all.contains("watchdog_lines: 1 in the serial log"), "{all}");
    }

    #[test]
    fn three_silent_samples_stop_the_run_and_nothing_is_reset() {
        let (mut r, mut sim) = Run::new("silent", 3600, None);
        sim.silent = (600, 780);
        let (end, v) = r.go(&mut sim);
        assert_eq!(end, End::Stopped { silent: true });
        assert_eq!((v.outcome(), sim.inner.resets, sim.inner.wrote()), (Outcome::Fail, 0, false));
        assert!(v.problems().iter().any(|p| p.contains("did not answer 3 samples in a row")), "{:?}", v.problems());
    }

    #[test]
    fn a_dropped_link_stops_the_run_and_it_passes_when_gone_on_with() {
        let (mut r, mut sim) = Run::new("break", 14400, None);
        sim.unreachable = (600, 780);
        let (end, v) = r.go(&mut sim);
        assert_eq!((end, v.outcome()), (End::Stopped { silent: false }, Outcome::Incomplete), "{:?}", v.problems());
        assert!(v.problems().iter().any(|p| p.contains("the run stopped after")), "{:?}", v.problems());
        // the process is started again two minutes later, from the file alone
        r.now.set(r.now.get() + 120);
        r.records = load(&r.dir).unwrap();
        let (end, v) = r.go(&mut sim);
        assert_eq!((end, v.outcome()), (End::Over, Outcome::Pass), "{:?}", v.problems());
        assert_eq!((v.missed, v.longest_gap_s), (4, 300), "what was missed is said even in a good run");
    }

    #[test]
    fn a_long_break_is_reported_and_is_no_pass() {
        let (mut r, mut sim) = Run::new("long-break", 7200, None);
        sim.unreachable = (600, 780);
        r.go(&mut sim);
        r.now.set(T0 + 3600);
        let (_, v) = r.go(&mut sim);
        assert_eq!(v.outcome(), Outcome::Incomplete, "{:?}", v.problems());
        assert!(v.problems().iter().any(|p| p.contains("samples missed")), "{:?}", v.problems());
    }

    #[test]
    fn a_sample_never_goes_through_a_link_or_into_a_file_with_a_second_name() {
        let (mut r, _) = Run::new("linked", 3600, None);
        let (own, other) = (r.dir.join(SAMPLES), r.dir.join("other"));
        let line = || Json::obj(vec![("kind", Json::str("test"))]);
        std::fs::rename(&own, &other).unwrap();
        let before = std::fs::read(&other).unwrap();
        std::os::unix::fs::symlink(&other, &own).unwrap();
        assert!(append(&r.dir, &mut r.records, line()).is_err());
        std::fs::remove_file(&own).unwrap();
        std::fs::hard_link(&other, &own).unwrap();
        assert!(append(&r.dir, &mut r.records, line()).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), before);
        std::fs::remove_file(&other).unwrap();
        append(&r.dir, &mut r.records, line()).unwrap();
        assert!(std::fs::read(&own).unwrap().len() > before.len(), "a file of its own goes on");
    }

    #[test]
    fn a_line_torn_by_a_killed_process_costs_only_itself() {
        let (r, _) = Run::new("torn", 3600, None);
        let mut f = std::fs::OpenOptions::new().append(true).open(r.dir.join(SAMPLES)).unwrap();
        f.write_all(b"{ \"kind\": \"samp").unwrap();
        let mut records = load(&r.dir).unwrap();
        assert_eq!(records.len(), 1);
        append(&r.dir, &mut records, Json::obj(vec![("kind", Json::str("x"))])).unwrap();
        assert_eq!(load(&r.dir).unwrap().len(), 2);
    }

    #[test]
    fn recover_writes_the_image_and_the_run_has_failed() {
        let (mut r, mut sim) = Run::new("recover", 3600, None);
        sim.silent = (0, 3600);
        let (end, _) = r.go(&mut sim);
        assert_eq!(end, End::Stopped { silent: true });
        let image = crate::deploy::tests_support::esp_image(0x4FF10000, 0x40);
        let now = r.now.get();
        recover(&mut sim, P, &r.dir, &mut r.records, &image, "ota_0", now).unwrap();
        let v = judge::judge(&r.records, &limits());
        assert!(sim.inner.wrote() && v.reset.is_some() && v.outcome() == Outcome::Fail, "{:?}", v.problems());
    }

    /// The log read on a real shell: from the end, on from a cursor, over a rotation, and what is gone says so.
    #[test]
    fn the_log_is_read_on_from_where_it_was_left_over_a_rotation() {
        let d = crate::lock::tests::tmpdir("soak-log");
        std::fs::create_dir_all(d.join("badge-logs")).unwrap();
        let log = d.join("badge-logs/badge-serial.log");
        std::fs::write(&log, "old\n").unwrap();
        let read = |ino: u64, from: u64| {
            let script = render(&Remote::LogSince { ino, from }).unwrap();
            let out = std::process::Command::new("sh").arg("-c").arg(script).env("HOME", &*d).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let text = String::from_utf8(out.stdout).unwrap();
            let (head, data) = text.split_once('\n').unwrap();
            let h = diag::parse_reply(&format!("{head}\nok")).unwrap();
            let n = |k: &str| h.records[0].get(k).unwrap().parse::<u64>().unwrap();
            (n("ino"), n("from"), n("lost"), data.to_string())
        };
        let (ino, from, lost, data) = read(0, 0);
        assert_eq!((from, lost, data.as_str()), (4, 0, ""), "a new run starts at the end");
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(b"new\n").unwrap();
        assert_eq!(read(ino, from), (ino, 4, 0, "new\n".into()));
        std::fs::rename(&log, d.join("badge-logs/badge-serial.log.1")).unwrap();
        std::fs::write(&log, "next\n").unwrap();
        assert_eq!(read(ino, 4), (ino, 4, 0, "new\n".into()), "the rotated file first");
        let (new, from, lost, data) = read(ino, 8);
        assert_eq!((from, lost, data.as_str()), (0, 0, "next\n"));
        assert_ne!(new, ino);
        std::fs::write(&log, "n\n").unwrap();
        assert_eq!(read(new, 5).2, 1, "cut short: bytes are gone");
        assert_eq!(read(new + ino + 1, 0).2, 1, "a file that is gone altogether");
    }

    #[test]
    fn the_scan_knows_a_boot_from_a_version_reply() {
        let quiet = "12:00:00 >> ver\n12:00:00 ver kernel=lichen-v3 stage=s build=b\n12:00:00 ok\n\
12:00:00 --- lichen-bench soak start: watchdog\n";
        assert_eq!(judge::scan(quiet), judge::Seen::default());
        let s = judge::scan(
            "12:00:00 ESP-ROM:esp32p4-eco2\n12:00:01 [  0.004000] p4.0 lichen-v3 abc platform esp32p4 abi 2\n",
        );
        assert_eq!(s.boot.len(), 2);
    }

    #[test]
    fn the_limits_file_is_read_whole_and_a_missing_limit_is_an_error() {
        assert_eq!(limits().max("since_feed_ms"), 500.0);
        assert!(Limits::parse("[crash_lines]\nmax = 0\nexpected = 0\nmeasured = 0\n").unwrap_err().contains("no ["));
    }

    #[test]
    fn a_run_keeps_its_settings_and_needs_an_answer_about_the_app() {
        let tmp = crate::lock::tests::tmpdir("soak-begin");
        let d = tmp.join("run");
        let args = |v: &[&str]| {
            let base = ["soak", P, "--out", d.to_str().unwrap(), "--commit", "x"];
            command().try_get_matches_from(base.iter().chain(v)).unwrap()
        };
        let mut records = Vec::new();
        assert!(matches!(begin(&d, &args(&["--hours", "1"]), &mut records, T0), Err(BenchError::Usage(_))));
        assert!(!d.exists(), "nothing written for a refused command");
        let p = begin(&d, &args(&["--hours", "0.17", "--no-app"]), &mut records, T0).unwrap();
        assert_eq!((p.seconds, p.every, records.len()), (612, 60, 1));
        let other = args(&["--hours", "12", "--no-app"]);
        assert!(matches!(begin(&d, &other, &mut records, T0), Err(BenchError::Usage(m)) if m.contains("612 s")));
    }
}
