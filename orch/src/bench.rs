//! The badge: its lease, requested tests, what it runs, results (#900, docs/orchestration.md decision 8).
//!
//! `~/badge-logs/bench.lock` stays the one authority, in the format tools/agent-bench.sh and lichen-bench already honour:
//! `agent <issue> <expiry-epoch>\n`, created O_EXCL, decided under its flock (a running lichen-bench holds that flock for
//! its whole run). The daemon's record only adds what the file cannot say: the last known state of the badge.
//!
//! A lease of another owner is never granted because time passed. A lapsed one (expired, or gone from the file) is
//! granted over only when (a) the flock is free, so no bench operation runs, and (b) the recorded state is `good`. A
//! claim sets the state to `unknown` and only `release --state good` or a `takeover` (main, with a stated check) sets it
//! back, so a lease that lapsed without release leaves `unknown` with no timer involved.
//!
//! The client resolves the directory ($HOME/badge-logs of the caller) and sends it with every word: the daemon runs
//! under systemd with another environment and never guesses a home. It accepts only an absolute path ending in
//! `badge-logs`, and keys its records by it.
use crate::client::{ask, Res};
use crate::daemon::Inner;
use crate::host;
use crate::proto::Reply;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const FACTS: [&str; 6] = ["p4_a", "p4_b", "c6", "c6rec", "known_good", "note"];
const LOCK: &str = "bench.lock";

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// the lease, the badge's state and facts, open requests, the latest results (default)
    Show,
    /// take the badge for an issue (default 30 minutes, at most 120); again to extend
    Claim {
        issue: u32,
        #[arg(default_value_t = 30)]
        minutes: u64,
    },
    /// extend the lease by its own length while the work goes on
    Beat { issue: Option<u32> },
    /// give the badge back and say what state it is in
    Release {
        issue: Option<u32>,
        /// good: nothing was left half done; unknown: it may be
        #[arg(long, value_parser = ["good", "unknown"], default_value = "unknown")]
        state: String,
        #[arg(long, default_value = "")]
        note: String,
    },
    /// main only: clear a lapsed lease after checking the badge, and say what was checked
    Takeover {
        #[arg(long)]
        checked: String,
    },
    /// ask the bench owner for a test on the badge
    Request {
        issue: u32,
        #[arg(long)]
        title: String,
        /// the P4 commit under test
        #[arg(long)]
        p4: Option<String>,
        /// the C6 commit under test
        #[arg(long)]
        c6: Option<String>,
        /// an image to load (stored with its sha256)
        #[arg(long)]
        artefact: Option<PathBuf>,
        #[arg(long)]
        needs: Option<String>,
        /// the test needs a person at the badge
        #[arg(long)]
        person: bool,
    },
    /// record the outcome of a request
    Result {
        request: u64,
        #[arg(value_parser = ["pass", "fail"])]
        verdict: String,
        #[arg(long)]
        log: PathBuf,
        #[arg(long)]
        note: Option<String>,
    },
    /// record what the badge runs: p4_a= p4_b= c6= c6rec= known_good= note= (an empty value forgets it)
    Badge {
        #[arg(required = true)]
        facts: Vec<String>,
    },
}

/// What the file alone cannot say.
#[derive(Serialize, Deserialize, Clone, Default)]
struct State {
    state: String,
    holder: Option<u32>,
    minutes: u64,
    note: String,
    facts: BTreeMap<String, String>,
    updated: u64,
}

impl State {
    fn good(&self) -> bool {
        self.state == "good"
    }
    fn word(&self) -> &str {
        if self.good() {
            "good"
        } else {
            "unknown"
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Artefact {
    path: String,
    sha256: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct Req {
    id: u64,
    issue: u32,
    title: String,
    p4: Option<String>,
    c6: Option<String>,
    artefact: Option<Artefact>,
    needs: Option<String>,
    person: bool,
    created: u64,
    /// open, pass or fail
    status: String,
    log: Option<String>,
    note: Option<String>,
    done: Option<u64>,
}

#[derive(Debug, PartialEq)]
enum View {
    Agent(u32, u64),
    /// lichen-bench's own lock of a run
    Run,
    /// main's: anything else, an empty file included
    Main,
}

fn parse(text: &str) -> View {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let parts: Vec<&str> = body.split(' ').collect();
    if let ["agent", n, e] = parts[..] {
        if let (Ok(n), Ok(e)) = (n.parse::<u32>(), e.parse::<u64>()) {
            if n < 1_000_000 && body == format!("agent {n} {e}") {
                return View::Agent(n, e);
            }
        }
    }
    if text.starts_with("lichen-bench ") {
        View::Run
    } else {
        View::Main
    }
}

fn mins(s: u64) -> u64 {
    s.div_ceil(60)
}

// ---------------------------------------------------------------- the daemon side

fn dir_of(arg: &Value) -> Result<PathBuf, String> {
    let d = PathBuf::from(arg["logs"].as_str().ok_or("no badge-logs directory in the request")?);
    if d.is_absolute() && d.file_name().is_some_and(|n| n == "badge-logs") {
        Ok(d)
    } else {
        Err("the badge-logs directory must be an absolute path ending in badge-logs".into())
    }
}

fn skey(logs: &Path) -> String {
    format!("state@{}", logs.display())
}

fn load(inner: &Inner, logs: &Path) -> Result<State, String> {
    Ok(inner.store.get::<State>("bench", &skey(logs)).map_err(|e| e.to_string())?.unwrap_or_default())
}

fn save(inner: &mut Inner, logs: &Path, st: &State) -> Result<(), String> {
    inner.store.put("bench", &skey(logs), st).map_err(|e| e.to_string())
}

fn requests(inner: &Inner) -> Result<Vec<Req>, String> {
    inner.store.all::<Req>("bench_req").map_err(|e| e.to_string())
}

/// The lock file opened for writing through the very inode that is flocked and still the one the path names.
fn grab(lock: &Path) -> Result<Option<(File, String)>, String> {
    let mut f = match OpenOptions::new().read(true).write(true).open(lock) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", lock.display())),
    };
    match f.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err("a bench run holds the badge right now".into()),
        Err(TryLockError::Error(e)) => return Err(format!("{}: {e}", lock.display())),
    }
    let changed = "the bench lock changed while deciding: try again";
    let (a, b) = (f.metadata().map_err(|e| e.to_string())?, std::fs::metadata(lock).map_err(|_| changed)?);
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(changed.into());
    }
    let mut text = String::new();
    Read::by_ref(&mut f).take(200).read_to_string(&mut text).map_err(|e| e.to_string())?;
    Ok(Some((f, text)))
}

fn write_claim(f: &mut File, issue: u32, exp: u64) -> Result<(), String> {
    let text = format!("agent {issue} {exp}\n");
    f.set_len(0)
        .and_then(|()| f.seek(SeekFrom::Start(0)))
        .and_then(|_| f.write_all(text.as_bytes()))
        .and_then(|()| f.sync_data())
        .map_err(|e| format!("bench.lock: {e}"))
}

fn lapsed(who: u32, exp: u64, now: u64) -> String {
    format!(
        "#{who}'s lease ran out {} min ago without a release, so the state of the badge is unknown (a lease of another \
         owner is never granted because time passed): main checks the badge and runs \
         `lichen-orch bench takeover --checked TEXT`",
        mins(now.saturating_sub(exp))
    )
}

fn claim(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let issue = arg["issue"].as_u64().filter(|n| (1..1_000_000).contains(n)).ok_or("issue must be a number")? as u32;
    let m = arg["minutes"].as_u64().filter(|m| (1..=120).contains(m)).ok_or("minutes must be 1..120")?;
    let (now, lock) = (host::now(), logs.join(LOCK));
    let mut st = load(inner, &logs)?;
    std::fs::create_dir_all(&logs).map_err(|e| format!("{}: {e}", logs.display()))?;
    let mut note = String::new();
    // set before the file is written: a crash in between leaves `unknown`, never a lease over a `good` badge
    let grant = |inner: &mut Inner, f: &mut File, st: &mut State| -> Result<(), String> {
        st.holder = Some(issue);
        st.minutes = m;
        st.state = "unknown".into();
        st.updated = now;
        save(inner, &logs, st)?;
        write_claim(f, issue, now + m * 60)
    };
    if !lock.exists() {
        if let Some(h) = st.holder.filter(|h| *h != issue) {
            if !st.good() {
                return Err(format!(
                    "#{h}'s lease is gone from the bench lock without a release, so the state of the badge is unknown: \
                     main checks the badge and runs `lichen-orch bench takeover --checked TEXT`"
                ));
            }
            note = format!(" (the vanished lease of #{h} was taken over: the badge state was good)");
        }
        match OpenOptions::new().read(true).write(true).create_new(true).open(&lock) {
            Ok(mut f) => {
                f.try_lock().map_err(|_| "the bench lock changed while claiming: try again")?;
                grant(inner, &mut f, &mut st)?;
                return Ok(json!({"message": format!("#{issue} holds the badge for {m} min{note}")}));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", lock.display())),
        }
    }
    let (mut f, text) = grab(&lock)?.ok_or("the bench lock changed while claiming: try again")?;
    match parse(&text) {
        View::Main => return Err("main holds the bench; wait for it".into()),
        // its flock is ours, so the run that wrote it died without cleaning up
        View::Run => note = " (a stale lichen-bench lock was taken over)".into(),
        View::Agent(who, _) if who == issue => {}
        View::Agent(who, exp) if exp > now => {
            return Err(format!("#{who} holds the badge for {} more min", mins(exp - now)));
        }
        View::Agent(who, exp) => {
            if !st.good() {
                return Err(lapsed(who, exp, now));
            }
            note = format!(" (the lapsed lease of #{who} was taken over: no run holds the badge, state good)");
        }
    }
    grant(inner, &mut f, &mut st)?;
    Ok(json!({"message": format!("#{issue} holds the badge for {m} min{note}")}))
}

/// The agent lease in the file, flocked; refusals for anything that is not one or not the caller's.
fn own_lease(logs: &Path, issue: Option<u32>, what: &str) -> Result<Option<(File, u32, u64)>, String> {
    let Some((f, text)) = grab(&logs.join(LOCK))? else { return Ok(None) };
    match parse(&text) {
        View::Agent(who, exp) if issue.is_none_or(|i| i == who) => Ok(Some((f, who, exp))),
        View::Agent(who, _) => Err(format!("the claim is not #{}'s (#{who})", issue.unwrap_or(0))),
        View::Run => Err(format!("a stale lichen-bench lock is no agent lease to {what}: the next claim clears it")),
        View::Main => Err(format!("main holds the bench: no agent lease to {what}")),
    }
}

fn beat(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let issue = arg["issue"].as_u64().map(|n| n as u32);
    let (now, st) = (host::now(), load(inner, &logs)?);
    let held = match own_lease(&logs, issue, "extend") {
        // a run holds the flock: nobody can take the lease meanwhile, and writing under it is not ours to do
        Err(e) if e.starts_with("a bench run holds") => {
            return Ok(
                json!({"message": "a bench run holds the badge: the lease cannot pass to another owner meanwhile"}),
            )
        }
        r => r?,
    };
    let Some((mut f, who, _)) = held else { return Err("no lease to extend".into()) };
    let m = st.minutes.clamp(1, 120);
    write_claim(&mut f, who, now + m * 60)?;
    Ok(json!({"message": format!("#{who} holds the badge for {m} more min")}))
}

fn release(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let issue = arg["issue"].as_u64().map(|n| n as u32);
    let state = arg["state"].as_str().filter(|s| matches!(*s, "good" | "unknown")).ok_or("state is good or unknown")?;
    let note = one_line(arg["note"].as_str().unwrap_or(""), 300)?;
    let mut st = load(inner, &logs)?;
    let who = match own_lease(&logs, issue, "release")? {
        Some((_f, who, _)) => {
            std::fs::remove_file(logs.join(LOCK)).map_err(|e| e.to_string())?;
            who
        }
        // a vanished lease of the caller: record what it says
        None if issue.is_some() && st.holder == issue => issue.unwrap_or(0),
        None => return Ok(json!({"message": "no claim to release"})),
    };
    st.holder = None;
    st.state = state.into();
    st.note = note;
    st.updated = host::now();
    save(inner, &logs, &st)?;
    Ok(json!({"message": format!("#{who} released the badge (state {state})")}))
}

fn takeover(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let checked = one_line(arg["checked"].as_str().unwrap_or(""), 300)?;
    if checked.is_empty() {
        return Err("takeover needs --checked TEXT: what was checked on the badge".into());
    }
    let mut st = load(inner, &logs)?;
    let from = match own_lease(&logs, None, "take over")? {
        Some((_f, who, _)) => {
            std::fs::remove_file(logs.join(LOCK)).map_err(|e| e.to_string())?;
            who
        }
        None => st.holder.ok_or("nothing to take over: the bench lock is free")?,
    };
    st.holder = None;
    st.state = "good".into();
    st.note = format!("takeover of #{from}, checked: {checked}");
    st.updated = host::now();
    save(inner, &logs, &st)?;
    Ok(json!({"message": format!("the lease of #{from} is cleared; the badge state is recorded as good ({checked})")}))
}

fn one_line(s: &str, max: usize) -> Result<String, String> {
    let s = s.trim();
    if s.len() > max || s.chars().any(char::is_control) {
        return Err(format!("text must be one line of at most {max} bytes"));
    }
    Ok(s.to_string())
}

fn sha_ok(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn request(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let issue = arg["issue"].as_u64().filter(|n| (1..1_000_000).contains(n)).ok_or("issue must be a number")? as u32;
    let title = one_line(arg["title"].as_str().unwrap_or(""), 200)?;
    if title.is_empty() {
        return Err("a request needs a title".into());
    }
    let sha = |k: &str| -> Result<Option<String>, String> {
        match arg[k].as_str() {
            None => Ok(None),
            Some(s) if sha_ok(s) => Ok(Some(s.into())),
            Some(s) => Err(format!("{k}: {s:?} is not a commit sha (lowercase hex, 7 to 40)")),
        }
    };
    let needs = arg["needs"].as_str().map(|s| one_line(s, 500)).transpose()?;
    let artefact = match (arg["artefact"]["path"].as_str(), arg["artefact"]["sha256"].as_str()) {
        (Some(p), Some(h)) => Some(Artefact { path: p.into(), sha256: h.into() }),
        _ => None,
    };
    let id = requests(inner)?.iter().map(|r| r.id).max().unwrap_or(0) + 1;
    let r = Req {
        id,
        issue,
        title,
        p4: sha("p4")?,
        c6: sha("c6")?,
        artefact,
        needs,
        person: arg["person"].as_bool().unwrap_or(false),
        created: host::now(),
        status: "open".into(),
        log: None,
        note: None,
        done: None,
    };
    inner.store.put("bench_req", &format!("{id:06}"), &r).map_err(|e| e.to_string())?;
    Ok(json!({"id": id, "message": format!("request {id} for #{issue}: {}", r.title)}))
}

fn result(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let id = arg["request"].as_u64().ok_or("which request?")?;
    let verdict = arg["verdict"].as_str().filter(|v| matches!(*v, "pass" | "fail")).ok_or("pass or fail")?;
    let mut r = inner
        .store
        .get::<Req>("bench_req", &format!("{id:06}"))
        .map_err(|e| e.to_string())?
        .ok_or(format!("no request {id}"))?;
    if r.status != "open" {
        return Err(format!("request {id} already has its result: {}", r.status));
    }
    r.status = verdict.into();
    r.log = Some(arg["log"].as_str().ok_or("a result needs --log PATH")?.into());
    r.note = arg["note"].as_str().map(|s| one_line(s, 500)).transpose()?;
    r.done = Some(host::now());
    inner.store.put("bench_req", &format!("{id:06}"), &r).map_err(|e| e.to_string())?;
    Ok(json!({"message": format!("request {id} ({}): {verdict}", r.title)}))
}

fn badge(inner: &mut Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let mut st = load(inner, &logs)?;
    let pairs = arg["facts"].as_array().ok_or("key=value words")?;
    for p in pairs {
        let (k, v) = p.as_str().and_then(|s| s.split_once('=')).ok_or("each word is key=value")?;
        if !FACTS.contains(&k) {
            return Err(format!("no badge fact {k:?}; the facts are {}", FACTS.join(", ")));
        }
        let v = one_line(v, 200)?;
        if v.is_empty() {
            st.facts.remove(k);
        } else {
            st.facts.insert(k.into(), v);
        }
    }
    st.updated = host::now();
    save(inner, &logs, &st)?;
    Ok(json!({"message": format!("badge facts: {}", facts_line(&st))}))
}

fn facts_line(st: &State) -> String {
    if st.facts.is_empty() {
        return "none recorded".into();
    }
    st.facts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
}

fn show(inner: &Inner, arg: &Value) -> Result<Value, String> {
    let logs = dir_of(arg)?;
    let (now, st) = (host::now(), load(inner, &logs)?);
    let text =
        std::fs::read(logs.join(LOCK)).ok().map(|b| String::from_utf8_lossy(&b[..b.len().min(200)]).into_owned());
    let lease = match text.as_deref().map(parse) {
        None if st.holder.is_some() => json!({"kind": "vanished", "issue": st.holder}),
        None => json!({"kind": "free"}),
        Some(View::Agent(n, e)) => json!({"kind": "agent", "issue": n, "expires": e, "left_s": e as i64 - now as i64}),
        Some(View::Run) => json!({"kind": "run"}),
        Some(View::Main) => json!({"kind": "main"}),
    };
    let all = requests(inner)?;
    let open: Vec<&Req> = all.iter().filter(|r| r.status == "open").collect();
    let done: Vec<&Req> = all.iter().rev().filter(|r| r.status != "open").take(5).collect();
    let v =
        json!({"lease": lease, "state": st.word(), "note": st.note, "facts": st.facts, "open": open, "results": done});
    Ok(json!({"show": v}))
}

pub fn answer(inner: &mut Inner, op: &str, arg: &Value) -> Option<Reply> {
    let r = match op {
        "bench.show" => show(inner, arg),
        "bench.claim" => claim(inner, arg),
        "bench.beat" => beat(inner, arg),
        "bench.release" => release(inner, arg),
        "bench.takeover" => takeover(inner, arg),
        "bench.request" => request(inner, arg),
        "bench.result" => result(inner, arg),
        "bench.badge" => badge(inner, arg),
        _ => return None,
    };
    Some(r.map_or_else(Reply::err, Reply::ok))
}

// ---------------------------------------------------------------- the client side

fn logs_dir() -> Res<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join("badge-logs"))
}

fn sha256_of(p: &Path) -> Res<String> {
    let mut f = File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", p.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn real(p: &Path) -> Res<String> {
    let c = p.canonicalize().map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(c.to_string_lossy().into_owned())
}

fn left(s: i64) -> String {
    format!("{} min", mins(s.unsigned_abs()))
}

fn render(v: &Value) -> String {
    let l = &v["lease"];
    let lease = match l["kind"].as_str().unwrap_or("?") {
        "free" => "free".to_string(),
        "main" => "main holds the bench".into(),
        "run" => "a lichen-bench run holds it (or left a stale lock: claim takes that over)".into(),
        "vanished" => format!("#{} held it, the lock is gone without a release (takeover needs a check)", l["issue"]),
        _ => {
            let s = l["left_s"].as_i64().unwrap_or(0);
            if s > 0 {
                format!("#{} for {} more", l["issue"], left(s))
            } else {
                format!("#{} (expired {} ago: only a takeover with a check frees it)", l["issue"], left(s))
            }
        }
    };
    let mut out = vec![format!("lease: {lease}"), format!("badge state: {}", v["state"].as_str().unwrap_or("?"))];
    if let Some(n) = v["note"].as_str().filter(|n| !n.is_empty()) {
        out.push(format!("note: {n}"));
    }
    let facts: Vec<String> = v["facts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, x)| format!("{k}={}", x.as_str().unwrap_or("?")))
        .collect();
    out.push(format!("runs: {}", if facts.is_empty() { "nothing recorded".into() } else { facts.join(" ") }));
    for (title, rows) in [("open requests", &v["open"]), ("latest results", &v["results"])] {
        let rows = rows.as_array().cloned().unwrap_or_default();
        out.push(format!("{title}: {}", if rows.is_empty() { "none" } else { "" }));
        for r in rows {
            let extra = if r["person"] == true { " [needs a person]" } else { "" };
            out.push(format!(
                "  {} #{} {} ({}){extra}",
                r["id"],
                r["issue"],
                r["title"].as_str().unwrap_or(""),
                r["status"].as_str().unwrap_or("")
            ));
        }
    }
    out.join("\n")
}

/// The lease, the badge and the open requests, for the reports.
pub fn snapshot() -> Res<Value> {
    Ok(ask("bench.show", json!({"logs": logs_dir()?}))?["show"].clone())
}

/// What `bench` prints, for the reports.
pub fn text(snapshot: &Value) -> String {
    render(snapshot)
}

pub fn cli(cmd: Option<Cmd>, json: bool) -> Res<i32> {
    let mut arg = json!({"logs": logs_dir()?});
    let put = |a: &mut Value, k: &str, v: Value| a[k] = v;
    let op = match cmd.unwrap_or(Cmd::Show) {
        Cmd::Show => "bench.show",
        Cmd::Claim { issue, minutes } => {
            put(&mut arg, "issue", json!(issue));
            put(&mut arg, "minutes", json!(minutes));
            "bench.claim"
        }
        Cmd::Beat { issue } => {
            put(&mut arg, "issue", json!(issue));
            "bench.beat"
        }
        Cmd::Release { issue, state, note } => {
            put(&mut arg, "issue", json!(issue));
            put(&mut arg, "state", json!(state));
            put(&mut arg, "note", json!(note));
            "bench.release"
        }
        Cmd::Takeover { checked } => {
            put(&mut arg, "checked", json!(checked));
            "bench.takeover"
        }
        Cmd::Request { issue, title, p4, c6, artefact, needs, person } => {
            let art = match artefact {
                Some(p) => Some(json!({"path": real(&p)?, "sha256": sha256_of(&p)?})),
                None => None,
            };
            for (k, v) in [("issue", json!(issue)), ("title", json!(title)), ("p4", json!(p4)), ("c6", json!(c6))] {
                put(&mut arg, k, v);
            }
            for (k, v) in [("artefact", json!(art)), ("needs", json!(needs)), ("person", json!(person))] {
                put(&mut arg, k, v);
            }
            "bench.request"
        }
        Cmd::Result { request, verdict, log, note } => {
            for (k, v) in [
                ("request", json!(request)),
                ("verdict", json!(verdict)),
                ("log", json!(real(&log)?)),
                ("note", json!(note)),
            ] {
                put(&mut arg, k, v);
            }
            "bench.result"
        }
        Cmd::Badge { facts } => {
            put(&mut arg, "facts", json!(facts));
            "bench.badge"
        }
    };
    let v = ask(op, arg)?;
    if json {
        println!("{v}");
    } else if let Some(s) = v.get("show") {
        println!("{}", render(s));
    } else {
        println!("{}", v["message"].as_str().unwrap_or("ok"));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_file_forms_are_told_apart() {
        assert_eq!(parse("agent 726 1700000000\n"), View::Agent(726, 1_700_000_000));
        assert_eq!(parse("agent 726 1700000000"), View::Agent(726, 1_700_000_000));
        assert_eq!(parse("lichen-bench 4242\n"), View::Run);
        for other in [
            "",
            "main\n",
            "agent 726\n",
            "agent 726 17 extra\n",
            "agent  726 17\n",
            "agent -1 17\n",
            "agent 1000000 17\n",
        ] {
            assert_eq!(parse(other), View::Main, "{other:?}");
        }
    }

    #[test]
    fn only_a_badge_logs_directory_is_accepted() {
        assert!(dir_of(&json!({"logs": "/home/x/badge-logs"})).is_ok());
        for bad in ["badge-logs", "/home/x", "/home/x/badge-logs/..", "/etc"] {
            assert!(dir_of(&json!({"logs": bad})).is_err(), "{bad}");
        }
        assert!(dir_of(&json!({})).is_err());
    }

    #[test]
    fn shas_and_lines_are_checked() {
        assert!(sha_ok("abc1234") && sha_ok(&"f".repeat(40)));
        assert!(!sha_ok("abc12") && !sha_ok("ABC1234") && !sha_ok(&"f".repeat(41)) && !sha_ok("abc123g"));
        assert!(
            one_line("fine text", 20).is_ok()
                && one_line("two\nlines", 20).is_err()
                && one_line("long long long", 4).is_err()
        );
    }
}
