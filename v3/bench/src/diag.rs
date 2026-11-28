//! The diag console client for app lifecycle loops, against the reply grammar of `v3/kcore/src/console.rs` (#660):
//! a reply is lines `tag key=value ...` and ends with exactly one terminator line, `ok` or `err reason=<token>`.
//! Values never contain a space or `=`.
//!
//! Commands are a closed set ([`Cmd`]): the read-only records plus `run <app>` and `kill <pid>`, nothing that
//! transmits or writes flash. The transport is the running serial logger's console socket ([`Remote::Console`]): the
//! logger keeps the port, so nothing is paused and the owner's log shows every line (`>> run heartbeat`).
use crate::error::{bench, BenchError, Result};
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
    let tag = w.next().filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_lowercase()))?;
    let fields = w
        .map(|kv| kv.split_once('=').filter(|(k, v)| !k.is_empty() && !v.is_empty()).map(|(k, v)| (k.into(), v.into())))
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

/// Send one command and parse its reply.
pub fn request(t: &mut dyn Transport, port: &str, cmd: &Cmd) -> Result<Reply> {
    let line = cmd.line().map_err(BenchError::Usage)?;
    let out = t.run(&Remote::Console { port: port.to_string(), line: line.clone() })?;
    match out.code {
        0 => {}
        3 => return bench("the diag console needs the serial logger running (its socket is not usable for this port)"),
        c => return bench(format!("console client exit {c} for '{line}'")),
    }
    parse_reply(&out.text()).map_err(|e| BenchError::Bench(format!("'{line}': {e}")))
}

/// The pids of live (not zombie) processes named `app` in a `ps` reply.
pub fn live_pids(r: &Reply, app: &str) -> Vec<u8> {
    r.find("proc")
        .filter(|p| p.get("name") == Some(app) && p.get("state") != Some("zombie"))
        .filter_map(|p| p.get("pid")?.parse().ok())
        .collect()
}

fn faults(t: &mut dyn Transport, port: &str) -> Result<u64> {
    let r = request(t, port, &Cmd::Faults)?;
    let n = r.find("faults").next().and_then(|f| f.get("count")?.parse().ok()).unwrap_or(0);
    Ok(n)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleOutcome {
    pub cycle: u32,
    pub problems: Vec<String>,
}

/// One app lifecycle: `run <app>` is accepted, the app shows up in `ps`, `kill <pid>` is accepted, it is gone from
/// `ps`, and `faults` counted nothing new. `polls` bounds each wait for `ps` to show the change.
pub fn lifecycle_cycle(t: &mut dyn Transport, port: &str, app: &str, cycle: u32, polls: u32) -> Result<CycleOutcome> {
    let mut problems = Vec::new();
    let before = faults(t, port)?;
    // instances that already run are not this cycle's: never kill one of those
    let old = live_pids(&request(t, port, &Cmd::Ps)?, app);
    let run = request(t, port, &Cmd::Run(app.into()))?;
    if let Some(e) = run.err {
        problems.push(format!("run {app}: err {e}"));
        return Ok(CycleOutcome { cycle, problems });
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
        return Ok(CycleOutcome { cycle, problems });
    };
    if let Some(e) = request(t, port, &Cmd::Kill(pid))?.err {
        problems.push(format!("kill {pid}: err {e}"));
    } else {
        let mut gone = false;
        for _ in 0..polls {
            if !live_pids(&request(t, port, &Cmd::Ps)?, app).contains(&pid) {
                gone = true;
                break;
            }
        }
        if !gone {
            problems.push(format!("{app} (pid {pid}) still in ps after kill"));
        }
    }
    let after = faults(t, port)?;
    if after > before {
        problems.push(format!("{} new fault(s) during the cycle", after - before));
    }
    Ok(CycleOutcome { cycle, problems })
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
    fn a_stuck_app_a_refused_run_and_a_new_fault_fail() {
        let mut b = console(&[
            "faults count=1\nok",
            "ok",
            "run app=heartbeat state=requested\nok",
            "proc pid=4 name=heartbeat state=run cycles=0\nok",
            "kill pid=4 state=requested\nok",
            "proc pid=4 name=heartbeat state=run cycles=5\nok",
            "faults count=2\nok",
        ]);
        let o = lifecycle_cycle(&mut b, P, "heartbeat", 1, 1).unwrap();
        assert_eq!(o.problems.len(), 2, "{:?}", o.problems);
        let mut b = console(&["faults count=0\nok", "ok", "err reason=bad_app_name\nok"]);
        assert!(lifecycle_cycle(&mut b, P, "nope", 2, 1).unwrap().problems[0].contains("bad_app_name"));
    }
}
