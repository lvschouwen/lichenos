//! The diag console client for app lifecycle loops, against the reply grammar of `v3/kcore/src/console.rs` (#660):
//! a reply is lines `tag key=value ...` and ends with exactly one terminator line, `ok` or `err reason=<token>`.
//! Values never contain a space or `=`.
//!
//! Commands are a closed set ([`Cmd`]): the read-only records plus `run <app>` and `kill <pid>`, nothing that
//! transmits or writes flash. The transport is the running serial logger's console socket ([`Remote::Console`]): the
//! logger keeps the port, so nothing is paused and the owner's log shows every line (`>> run heartbeat`).
use crate::error::{bench, BenchError, Result};
use crate::json::Json;
use crate::remote::Remote;
use crate::transport::Transport;

/// Longest app name `run` accepts (console.rs APP_NAME_MAX).
pub const APP_NAME_MAX: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Ver,
    Boot,
    Up,
    Clk,
    Mem,
    Ps,
    Ipc,
    Faults,
    Wdt,
    Run(String),
    Kill(u8),
}

/// The console's own AppName rule: 1..=16 of `[a-z0-9_-]`.
pub fn app_name_ok(s: &str) -> bool {
    (1..=APP_NAME_MAX).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

impl Cmd {
    pub fn line(&self) -> std::result::Result<String, String> {
        Ok(match self {
            Cmd::Ver => "ver".into(),
            Cmd::Boot => "boot".into(),
            Cmd::Up => "up".into(),
            Cmd::Clk => "clk".into(),
            Cmd::Mem => "mem".into(),
            Cmd::Ps => "ps".into(),
            Cmd::Ipc => "ipc".into(),
            Cmd::Faults => "faults".into(),
            Cmd::Wdt => "wdt".into(),
            Cmd::Run(app) if app_name_ok(app) => format!("run {app}"),
            Cmd::Run(app) => return Err(format!("'{app}' is not an app name ([a-z0-9_-], 1..16)")),
            Cmd::Kill(0) => return Err("pid 0 is the kernel".into()),
            Cmd::Kill(pid) => format!("kill {pid}"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub tag: String,
    pub fields: Vec<(String, String)>,
}

impl Record {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.fields.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub records: Vec<Record>,
    /// None = `ok`; Some(reason) = `err reason=<token>`.
    pub err: Option<String>,
}

impl Reply {
    pub fn find<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a Record> + 'a {
        self.records.iter().filter(move |r| r.tag == tag)
    }
}

/// One record line, or None for any other console output (an app's or the kernel's own log line in between).
fn record(line: &str) -> Option<Record> {
    let mut w = line.split(' ');
    // a lowercase letter, then lowercase letters or digits (the #720 C6 records: c6info, c6write, ..., #732)
    let tag = w.next().filter(|t| {
        t.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })?;
    let fields = w
        // an empty value is a value (#732 L2: a c6img bundle may have an empty label, `label=`; capture.py's KV and
        // loadram's c6 reply take it too, so a verified write never fails to parse); the #660 console never prints one
        .map(|kv| kv.split_once('=').filter(|(k, _)| !k.is_empty()).map(|(k, v)| (k.into(), v.into())))
        .collect::<Option<Vec<_>>>()?;
    Some(Record { tag: tag.into(), fields })
}

/// Parse what came back for one command. The logger echoes the sent line as `>> ...`; its notes start `--- `.
pub fn parse_reply(text: &str) -> std::result::Result<Reply, String> {
    let mut records = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with(">> ") || line.starts_with("--- ") {
            if line.starts_with("--- refused") {
                return Err(line.to_string());
            }
            continue;
        }
        if line == "ok" {
            return Ok(Reply { records, err: None });
        }
        if let Some(reason) = line.strip_prefix("err reason=") {
            return Ok(Reply { records, err: Some(reason.to_string()) });
        }
        if let Some(r) = record(line) {
            records.push(r);
        }
    }
    Err("no ok or err line in the reply".into())
}

/// The read-only commands `lichen-bench diag` sends (no `run`, no `kill`: those belong to lifecycle loops).
pub fn read_only(word: &str) -> std::result::Result<Cmd, String> {
    Ok(match word {
        "ver" => Cmd::Ver,
        "boot" => Cmd::Boot,
        "up" => Cmd::Up,
        "clk" => Cmd::Clk,
        "mem" => Cmd::Mem,
        "ps" => Cmd::Ps,
        "ipc" => Cmd::Ipc,
        "faults" => Cmd::Faults,
        "wdt" => Cmd::Wdt,
        w => return Err(format!("diag: '{w}' is not one of ver boot up clk mem ps ipc faults wdt")),
    })
}

/// The reply as the console sent it (records only, then its terminator).
pub fn render(r: &Reply) -> String {
    let mut s = String::new();
    for rec in &r.records {
        s.push_str(&rec.tag);
        for (k, v) in &rec.fields {
            s.push_str(&format!(" {k}={v}"));
        }
        s.push('\n');
    }
    s.push_str(&r.err.as_ref().map_or("ok\n".to_string(), |e| format!("err reason={e}\n")));
    s
}

/// `{"command": ..., "ok": true|false, "err": ..., "records": [{"tag": ..., <key>: <value>...}]}`; values stay text.
pub fn reply_json(line: &str, r: &Reply) -> Json {
    let recs = r
        .records
        .iter()
        .map(|rec| {
            let mut kv = vec![("tag".to_string(), Json::str(&rec.tag))];
            kv.extend(rec.fields.iter().map(|(k, v)| (k.clone(), Json::str(v))));
            Json::Obj(kv)
        })
        .collect();
    Json::obj(vec![
        ("command", Json::str(line)),
        ("ok", Json::Bool(r.err.is_none())),
        ("err", r.err.as_ref().map_or(Json::Null, Json::str)),
        ("records", Json::Arr(recs)),
    ])
}

/// The memory collection: `mem.pool.<name>` {total, used, peak} per pool and `mem.procs` {count}, from a `mem` reply.
pub fn mem_metrics(r: &Reply) -> crate::perf::Measured {
    let mut m = crate::perf::Measured::new();
    for p in r.find("pool") {
        let Some(name) = p.get("name") else { continue };
        let vals: std::collections::BTreeMap<String, f64> = ["total", "used", "peak"]
            .iter()
            .filter_map(|k| Some((k.to_string(), p.get(k)?.parse::<f64>().ok()?)))
            .collect();
        m.insert(format!("mem.pool.{name}"), vals);
    }
    if let Some(n) = r.find("mem").next().and_then(|h| h.get("procs")?.parse::<f64>().ok()) {
        m.insert("mem.procs".into(), [("count".to_string(), n)].into());
    }
    m
}

/// Bytes a pool's `used` may sit above its starting value after a cycle before it counts as a leak. Pools hand out
/// whole pages, so a process that came and went must leave `used` exactly where it was.
pub const LEAK_TOLERANCE: f64 = 0.0;

/// What a cycle left behind compared with the memory collected before the first cycle (both from [`mem_metrics`]):
/// a pool whose `used` grew past the tolerance, or a process count that did not return. A pool or key missing on
/// one side is skipped, never a leak, so a lost reply cannot fail a cycle. Peaks are not judged: they only grow.
pub fn leak_problems(start: &crate::perf::Measured, now: &crate::perf::Measured) -> Vec<String> {
    let mut p = Vec::new();
    for (k, base) in start {
        let Some(cur) = now.get(k) else { continue };
        let key = if k == "mem.procs" { "count" } else { "used" };
        let (Some(&b), Some(&c)) = (base.get(key), cur.get(key)) else { continue };
        if c > b + LEAK_TOLERANCE {
            p.push(format!("leak: {k} {key} {b} -> {c} (grew by {})", c - b));
        }
    }
    p
}

/// Times a read-only command is asked again after `err reason=busy` (the kernel's snap is still unanswered).
const BUSY_RETRIES: u32 = 5;

/// Send one command and parse its reply, one line at a time (each waits for its terminator). `busy` means retry
/// later: read-only commands are asked again; `run` and `kill` are never repeated, their `busy` is the reply.
pub fn request(t: &mut dyn Transport, port: &str, cmd: &Cmd) -> Result<Reply> {
    request_with_pause(t, port, cmd, BUSY_PAUSE)
}

/// Pause between busy retries: the kernel's unanswered snap needs time, back-to-back asks land in the same window.
const BUSY_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

pub fn request_with_pause(t: &mut dyn Transport, port: &str, cmd: &Cmd, pause: std::time::Duration) -> Result<Reply> {
    let mut r = request_once(t, port, cmd)?;
    let state_changing = matches!(cmd, Cmd::Run(_) | Cmd::Kill(_));
    // #699: the logger sends only printable bytes, so a `bad_byte` is a stray byte on the UART (first RX after an idle
    // console or a boot). The kernel dropped that whole line, which also resynced its assembler: asking again once
    // is clean. Read-only commands only; `run` and `kill` keep the reply as it came.
    if !state_changing && r.err.as_deref() == Some("bad_byte") {
        std::thread::sleep(pause);
        r = request_once(t, port, cmd)?;
    }
    for _ in 0..BUSY_RETRIES {
        if state_changing || r.err.as_deref() != Some("busy") {
            break;
        }
        std::thread::sleep(pause);
        r = request_once(t, port, cmd)?;
    }
    Ok(r)
}

fn request_once(t: &mut dyn Transport, port: &str, cmd: &Cmd) -> Result<Reply> {
    let line = cmd.line().map_err(BenchError::Usage)?;
    let out = t.run(&Remote::Console { port: port.to_string(), line: line.clone() })?;
    match out.code {
        0 => {}
        3 => return bench("the diag console needs the serial logger running (its socket is not usable for this port)"),
        c => return bench(format!("console client exit {c} for '{line}'")),
    }
    parse_reply(&out.text()).map_err(|e| BenchError::Bench(format!("'{line}': {e}")))
}

/// The pids of every process named `app` in a `ps` reply, zombies (killed, reap pending) included.
pub fn listed_pids(r: &Reply, app: &str) -> Vec<u8> {
    r.find("proc").filter(|p| p.get("name") == Some(app)).filter_map(|p| p.get("pid")?.parse().ok()).collect()
}

/// The pids of live (not zombie) processes named `app` in a `ps` reply.
pub fn live_pids(r: &Reply, app: &str) -> Vec<u8> {
    r.find("proc")
        .filter(|p| p.get("name") == Some(app) && p.get("state") != Some("zombie"))
        .filter_map(|p| p.get("pid")?.parse().ok())
        .collect()
}

/// What `faults` says: how many records it holds (bounded by the kernel's ring) and the newest one's identity, its
/// fields except `idx` (the newest is always idx 0). Review-661 M2: a full ring keeps its count while a new fault
/// pushes the oldest out, so only the newest record tells whether anything new happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Faults {
    pub count: u64,
    pub newest: Option<String>,
}

/// The `faults` reply as [`Faults`]; a reply without `faults count=<n>` is an error, never "no faults".
pub fn parse_faults(r: &Reply) -> std::result::Result<Faults, String> {
    let count = r
        .find("faults")
        .next()
        .and_then(|f| f.get("count")?.parse().ok())
        .ok_or("the faults reply has no 'faults count=<n>' line")?;
    let newest = r.find("fault").next().map(|f| {
        let id: Vec<String> = f.fields.iter().filter(|(k, _)| k != "idx").map(|(k, v)| format!("{k}={v}")).collect();
        id.join(" ")
    });
    if count > 0 && newest.is_none() {
        return Err(format!("the faults reply counts {count} but lists none"));
    }
    Ok(Faults { count, newest })
}

fn faults(t: &mut dyn Transport, port: &str) -> Result<Faults> {
    let r = request(t, port, &Cmd::Faults)?;
    parse_faults(&r).map_err(BenchError::Bench)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleOutcome {
    pub cycle: u32,
    pub problems: Vec<String>,
    /// What passed but is worth a line in the log: an app that ended by itself before the kill (#704).
    pub notes: Vec<String>,
}

/// One app lifecycle: `run <app>` is accepted, the app shows up in `ps`, `kill <pid>` is accepted, it is gone from
/// `ps`, and `faults` counted nothing new. `polls` bounds each wait for `ps` to show the change.
pub fn lifecycle_cycle(t: &mut dyn Transport, port: &str, app: &str, cycle: u32, polls: u32) -> Result<CycleOutcome> {
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    let before = faults(t, port)?;
    // instances that already run are not this cycle's: never kill one of those
    let old = live_pids(&request(t, port, &Cmd::Ps)?, app);
    let run = request(t, port, &Cmd::Run(app.into()))?;
    if let Some(e) = run.err {
        problems.push(format!("run {app}: err {e}"));
        return Ok(CycleOutcome { cycle, problems, notes: Vec::new() });
    }
    let mut pid = None;
    for _ in 0..polls {
        if let Some(p) = live_pids(&request(t, port, &Cmd::Ps)?, app).into_iter().find(|p| !old.contains(p)) {
            pid = Some(p);
            break;
        }
    }
    let Some(pid) = pid else {
        problems.push(format!("{app} never showed up in ps"));
        return Ok(CycleOutcome { cycle, problems, notes: Vec::new() });
    };
    if let Some(e) = request(t, port, &Cmd::Kill(pid))?.err {
        // an app that exits by itself (rogue) can be gone between the ps that showed it and the kill (#704): that is a
        // clean early exit only when ps no longer lists the pid; the loop's mem check then still has to see the
        // baseline. Never silent: it is a note on the cycle line.
        if e == "not_running" && !listed_pids(&request(t, port, &Cmd::Ps)?, app).contains(&pid) {
            notes.push(format!(
                "{app} (pid {pid}) ended by itself before the kill (kill: err not_running, gone from ps)"
            ));
        } else {
            problems.push(format!("kill {pid}: err {e}"));
        }
    } else {
        let mut gone = false;
        for _ in 0..polls {
            // absent, not just not live: a zombie still holds its memory, and mem is read right after
            if !listed_pids(&request(t, port, &Cmd::Ps)?, app).contains(&pid) {
                gone = true;
                break;
            }
        }
        if !gone {
            problems.push(format!("{app} (pid {pid}) not reaped: still in ps {polls} reads after kill"));
        }
    }
    let after = faults(t, port)?;
    if after.newest.is_some() && after.newest != before.newest {
        let more = after.count.saturating_sub(before.count);
        let n = if more > 0 { format!("{more} new fault(s)") } else { "a new fault".into() };
        problems.push(format!("{n} during the cycle, newest {}", after.newest.unwrap_or_default()));
    }
    Ok(CycleOutcome { cycle, problems, notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    #[test]
    fn commands_are_a_closed_set() {
        assert_eq!(Cmd::Run("heartbeat".into()).line().unwrap(), "run heartbeat");
        assert_eq!(Cmd::Kill(3).line().unwrap(), "kill 3");
        assert!(Cmd::Run("Heart beat".into()).line().is_err());
        assert!(Cmd::Run("a".repeat(17)).line().is_err());
        assert!(Cmd::Kill(0).line().is_err());
    }

    #[test]
    fn replies_follow_the_console_grammar() {
        let r = parse_reply(">> ps\nps count=2\nproc pid=1 name=init state=run cycles=9\nI (5) app: noise\nproc pid=3 name=heartbeat state=ready cycles=1\nok\n").unwrap();
        assert_eq!(r.err, None);
        assert_eq!(live_pids(&r, "heartbeat"), [3]);
        let e = parse_reply("err reason=unknown_command\n").unwrap();
        assert_eq!(e.err.as_deref(), Some("unknown_command"));
        assert!(parse_reply("ps count=0\n").is_err(), "no terminator");
        assert!(parse_reply("--- refused: port lost\n").is_err());
        let z = parse_reply("proc pid=3 name=heartbeat state=zombie cycles=1\nok\n").unwrap();
        assert!(live_pids(&z, "heartbeat").is_empty());
    }

    fn console(replies: &[&str]) -> FakeBadge {
        let mut b = FakeBadge::new(&badge_table());
        b.console = replies.iter().map(|s| s.to_string()).collect();
        b
    }

    #[test]
    fn a_clean_lifecycle_passes() {
        let mut b = console(&[
            "faults count=0\nok",
            "ps count=1\nproc pid=2 name=heartbeat state=run cycles=9\nok",
            "run app=heartbeat state=requested\nok",
            "ps count=2\nproc pid=2 name=heartbeat state=run cycles=9\nproc pid=4 name=heartbeat state=ready cycles=0\nok",
            "kill pid=4 state=requested\nok",
            "ps count=1\nproc pid=2 name=heartbeat state=run cycles=9\nok",
            "faults count=0\nok",
        ]);
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 3).unwrap();
        assert!(o.problems.is_empty(), "{:?}", o.problems);
        assert!(b.log.iter().any(|s| s.contains(&crate::remote::base64(b"kill 4"))), "the new instance");
        assert!(!b.log.iter().any(|s| s.contains(&crate::remote::base64(b"kill 2"))), "never the one that ran before");
        assert!(b.log.iter().any(|s| s.contains("--session")));
        assert!(!b.log.iter().any(|s| s.contains(".pause")), "the console never pauses the logger");
    }

    #[test]
    fn an_app_gone_before_the_kill_is_a_noted_early_exit_not_a_failure() {
        let mut b = console(&[
            "faults count=0\nok",
            "ps count=0\nok",
            "run app=rogue state=requested\nok",
            "ps count=1\nproc pid=9 name=rogue state=run cycles=1\nok",
            "err reason=not_running",
            "ps count=0\nok",
            "faults count=0\nok",
        ]);
        let o = lifecycle_cycle(&mut b, P, "rogue", 107, 3).unwrap();
        assert!(o.problems.is_empty(), "{:?}", o.problems);
        assert_eq!(o.notes.len(), 1, "never silent: {:?}", o.notes);
        assert!(o.notes[0].contains("pid 9") && o.notes[0].contains("before the kill"), "{:?}", o.notes);
    }

    #[test]
    fn not_running_while_ps_still_lists_the_pid_is_a_failure() {
        let mut b = console(&[
            "faults count=0\nok",
            "ps count=0\nok",
            "run app=rogue state=requested\nok",
            "ps count=1\nproc pid=9 name=rogue state=run cycles=1\nok",
            "err reason=not_running",
            "ps count=1\nproc pid=9 name=rogue state=zombie cycles=1\nok",
            "faults count=0\nok",
        ]);
        let o = lifecycle_cycle(&mut b, P, "rogue", 1, 3).unwrap();
        assert_eq!(o.problems, ["kill 9: err not_running"]);
        assert!(o.notes.is_empty());
    }

    #[test]
    fn diag_sends_only_read_only_commands_and_reports_mem() {
        assert_eq!(read_only("mem"), Ok(Cmd::Mem));
        for bad in ["run", "kill", "reboot", "mem ps"] {
            assert!(read_only(bad).is_err(), "{bad}");
        }
        let r = parse_reply("mem pools=1 procs=2\npool name=dma_a total=61440 used=4096 peak=8192\nmemproc pid=1 name=init used=512\nok\n").unwrap();
        let m = mem_metrics(&r);
        assert_eq!(m["mem.pool.dma_a"]["used"], 4096.0);
        assert_eq!(m["mem.procs"]["count"], 2.0);
        assert!(render(&r).starts_with("mem pools=1 procs=2\npool name=dma_a"));
        let j = reply_json("mem", &r).render();
        assert!(j.contains("\"tag\": \"memproc\"") && j.contains("\"used\": \"512\""), "{j}");
    }

    const F1: &str = "fault idx=0 pid=4 cause=0x00000007 pc=0x4ff10020 tval=0x00000000 cycle=900";
    const F2: &str = "fault idx=0 pid=4 cause=0x00000005 pc=0x4ff10040 tval=0x00000000 cycle=1200";

    #[test]
    fn faults_are_judged_by_the_newest_record_and_a_bad_reply_is_an_error() {
        let p = |s: &str| parse_faults(&parse_reply(s).unwrap());
        assert_eq!(p("faults count=0\nok"), Ok(Faults { count: 0, newest: None }));
        let one = p(&format!("faults count=1\n{F1}\nok")).unwrap();
        assert_eq!(one.newest.as_deref(), Some("pid=4 cause=0x00000007 pc=0x4ff10020 tval=0x00000000 cycle=900"));
        assert!(p("ok").is_err(), "no count line is no 'zero faults'");
        assert!(p("faults count=2\nok").is_err(), "a count without records");
        // a full ring (count 8 before and after): the newest record changed, so the cycle faulted
        let full = |newest: &str| {
            let mut s = format!("faults count=8\n{newest}\n");
            for i in 1..8 {
                s.push_str(&format!("fault idx={i} pid=2 cause=0x00000002 pc=0x4ff10000 tval=0x00000000 cycle={i}\n"));
            }
            s + "ok"
        };
        let mut b = console(&[
            &full(F1),
            "ok",
            "run app=heartbeat state=requested\nok",
            "proc pid=5 name=heartbeat state=ready cycles=0\nok",
            "kill pid=5 state=requested\nok",
            "ok",
            &full(F2),
        ]);
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 1).unwrap();
        assert_eq!(o.problems.len(), 1, "{:?}", o.problems);
        assert!(
            o.problems[0].starts_with("a new fault during the cycle, newest pid=4 cause=0x00000005"),
            "{:?}",
            o.problems
        );
        let mut b = console(&["ps count=0\nok"]);
        let e = lifecycle_cycle(&mut b, P, "heartbeat", 1, 1).unwrap_err();
        assert_eq!(e.exit_code(), 4, "a garbled faults reply ends as a bench error: {e}");
    }

    fn mem_reply(psram: u32, procs: u32) -> String {
        format!("mem pools=1 procs={procs}\npool name=psram total=100000 used={psram} peak=90000\nok")
    }

    #[test]
    fn memory_that_does_not_come_back_is_a_leak() {
        let m = |s: &str| mem_metrics(&parse_reply(s).unwrap());
        let start = m(&mem_reply(4096, 1));
        assert!(leak_problems(&start, &m(&mem_reply(4096, 1))).is_empty());
        assert!(leak_problems(&start, &m(&mem_reply(2048, 1))).is_empty(), "less is not a leak");
        let grown = leak_problems(&start, &m(&mem_reply(8192, 1)));
        assert_eq!(grown, ["leak: mem.pool.psram used 4096 -> 8192 (grew by 4096)"]);
        let procs = leak_problems(&start, &m(&mem_reply(4096, 2)));
        assert_eq!(procs, ["leak: mem.procs count 1 -> 2 (grew by 1)"]);
        assert!(leak_problems(&start, &Default::default()).is_empty(), "a lost reply is not a leak");
        assert!(leak_problems(&Default::default(), &m(&mem_reply(8192, 9))).is_empty(), "no baseline, no verdict");
    }

    #[test]
    fn busy_is_retried_for_reads_but_never_for_run_or_kill() {
        let mut b = console(&["err reason=busy", "err reason=busy", "ps count=0\nok"]);
        assert_eq!(request(&mut b, P, &Cmd::Ps).unwrap().err, None);
        let mut b = console(&["err reason=busy", "run app=x state=requested\nok"]);
        assert_eq!(request(&mut b, P, &Cmd::Run("x".into())).unwrap().err.as_deref(), Some("busy"));
    }

    fn console_owned(replies: Vec<String>) -> FakeBadge {
        let mut b = FakeBadge::new(&badge_table());
        b.console = replies;
        b
    }

    #[test]
    fn a_zombie_is_not_gone_until_it_leaves_ps() {
        let z = "proc pid=4 name=heartbeat state=zombie cycles=1\nok";
        let steps = |after_kill: &[&str]| {
            let mut v = vec![
                "faults count=0\nok",
                "ok",
                "run app=heartbeat state=requested\nok",
                "proc pid=4 name=heartbeat state=ready cycles=0\nok",
                "kill pid=4 state=requested\nok",
            ];
            v.extend(after_kill);
            v.push("faults count=0\nok");
            v.into_iter().map(String::from).collect::<Vec<String>>()
        };
        let mut b = console_owned(steps(&[z, "ok"]));
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 3).unwrap();
        assert!(o.problems.is_empty(), "{:?}", o.problems);
        let mut b = console_owned(steps(&[z, z, "faults count=0\nok"]));
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 2).unwrap();
        assert_eq!(o.problems, ["heartbeat (pid 4) not reaped: still in ps 2 reads after kill"]);
    }

    #[test]
    fn a_stray_byte_on_the_first_read_is_asked_again_once_for_reads_only() {
        // #699: the first read after a boot or an idle console got `err reason=bad_byte`; the retry was clean
        let mut b = console(&["err reason=bad_byte", "ver kernel=k stage=s build=b\nok"]);
        let r = request(&mut b, P, &Cmd::Ver).unwrap();
        assert_eq!(r.err, None);
        assert_eq!(r.find("ver").count(), 1);
        // only once: a second bad_byte is the reply
        let mut b = console(&["err reason=bad_byte", "err reason=bad_byte", "ok"]);
        assert_eq!(request(&mut b, P, &Cmd::Ver).unwrap().err.as_deref(), Some("bad_byte"));
        // run is never repeated
        let mut b = console(&["err reason=bad_byte", "run app=x state=requested\nok"]);
        assert_eq!(request(&mut b, P, &Cmd::Run("x".into())).unwrap().err.as_deref(), Some("bad_byte"));
    }

    #[test]
    fn busy_retries_pause_between_asks() {
        let mut b = console(&["err reason=busy", "err reason=busy", "ps count=0\nok"]);
        let t0 = std::time::Instant::now();
        request_with_pause(&mut b, P, &Cmd::Ps, std::time::Duration::from_millis(30)).unwrap();
        assert!(t0.elapsed() >= std::time::Duration::from_millis(60));
    }

    #[test]
    fn a_stuck_app_a_refused_run_and_a_new_fault_fail() {
        let f1 = format!("faults count=1\n{F1}\nok");
        let f2 = format!("faults count=2\n{F2}\n{}\nok", F1.replace("idx=0", "idx=1"));
        let mut b = console(&[
            &f1,
            "ok",
            "run app=heartbeat state=requested\nok",
            "proc pid=4 name=heartbeat state=run cycles=0\nok",
            "kill pid=4 state=requested\nok",
            "proc pid=4 name=heartbeat state=run cycles=5\nok",
            &f2,
        ]);
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 1).unwrap();
        assert_eq!(o.problems.len(), 2, "{:?}", o.problems);
        let mut b = console(&["faults count=0\nok", "ok", "err reason=bad_app_name\nok"]);
        assert!(lifecycle_cycle(&mut b, P, "nope", 2, 1).unwrap().problems[0].contains("bad_app_name"));
    }
}
