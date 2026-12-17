//! The client side: reach the daemon (starting it when needed), submit work and follow it.
use crate::daemon::Submit;
use crate::model::{Job, State, Work};
use crate::proto::{Reply, Request, VERSION};
use crate::{content, host};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub type Res<T> = Result<T, String>;

/// The records directory every orchestration tool shares.
pub fn state_dir() -> PathBuf {
    match std::env::var_os("LICHEN_ORCH_DIR") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state/lichen-orch"),
    }
}

/// The daemon's own directory below it.
pub fn orch_dir() -> PathBuf {
    state_dir().join("orch")
}

/// The daemon's socket: in the user's runtime directory, which is private and short. A socket's path has at most 107
/// bytes, and a state directory below some nested temp directory is longer.
pub fn socket(orch_dir: &Path) -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(run) => {
            PathBuf::from(run).join(format!("lichen-orch-{}.sock", content::short(&orch_dir.to_string_lossy())))
        }
        None => orch_dir.join("sock"),
    }
}

/// The binary the daemon runs from: the one main installed, never the build of some worktree. A test instance (its own
/// LICHEN_ORCH_DIR) runs the binary under test.
fn daemon_exe() -> Res<PathBuf> {
    if std::env::var_os("LICHEN_ORCH_DIR").is_some() {
        return std::env::current_exe().map_err(|e| e.to_string());
    }
    let p = state_dir().join("bin/lichen-orch");
    p.is_file()
        .then_some(p)
        .ok_or("lichen-orch is not installed: run tools/orch-install.sh in the main checkout".into())
}

fn start_daemon() -> Res<()> {
    let exe = daemon_exe()?;
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--quiet", "--collect", "-p", "Restart=on-failure", "-p", "RestartSec=1"]);
    let test = std::env::var_os("LICHEN_ORCH_DIR").map(|d| content::short(&d.to_string_lossy()));
    c.arg(format!("--unit=lichen-orchd{}", test.map(|t| format!("-{t}")).unwrap_or_default()));
    for k in ["LICHEN_ORCH_DIR", "LICHEN_ORCH_LIMITS", "PATH", "CARGO_HOME", "RUSTUP_HOME"] {
        if let Some(v) = std::env::var_os(k) {
            c.arg(format!("--setenv={k}={}", v.to_string_lossy()));
        }
    }
    // two clients may race to start it; the unit name lets one win and the loser just connects
    c.arg("--").arg(exe).arg("daemon").output().map(|_| ()).map_err(|e| format!("systemd-run: {e}"))
}

fn connect() -> Res<UnixStream> {
    let sock = socket(&orch_dir());
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    start_daemon()?;
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(&sock) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() > end => {
                return Err(format!(
                    "the daemon does not answer on {} ({e}); see: journalctl --user -u 'lichen-orchd*' -n 20",
                    sock.display()
                ))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn send(op: &str, arg: Value) -> Res<BufReader<UnixStream>> {
    let mut s = connect()?;
    let req = serde_json::to_string(&Request { v: VERSION, op: op.into(), arg }).map_err(|e| e.to_string())?;
    writeln!(s, "{req}").map_err(|e| e.to_string())?;
    Ok(BufReader::new(s))
}

fn next(r: &mut impl BufRead) -> Res<Option<Value>> {
    let mut l = String::new();
    if r.read_line(&mut l).map_err(|e| e.to_string())? == 0 {
        return Ok(None);
    }
    let r: Reply = serde_json::from_str(&l).map_err(|e| format!("the daemon's answer does not parse: {e}"))?;
    if r.ok {
        Ok(Some(r.data))
    } else {
        Err(r.error)
    }
}

pub fn ask(op: &str, arg: Value) -> Res<Value> {
    next(&mut send(op, arg)?)?.ok_or("the daemon closed the connection".into())
}

pub fn owner() -> String {
    std::env::var("LICHEN_ORCH_OWNER").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "?".into())
}

pub struct Opts {
    pub tree: PathBuf,
    pub fresh: bool,
    pub detach: bool,
    pub json: bool,
}

/// Submit work and follow it to its end; the exit status is the job's.
pub fn run(work: Work, o: &Opts) -> Res<i32> {
    work.validate()?;
    let tree = content::toplevel(&o.tree).ok_or(format!("{} is not in a git worktree", o.tree.display()))?;
    let env = content::job_env(std::env::vars());
    for round in 0.. {
        let key = content::key(&tree, &work, &env);
        let s = Submit {
            work: work.clone(),
            tree: tree.clone(),
            owner: owner(),
            env: env.clone(),
            key: key.clone(),
            fresh: o.fresh,
            detached: o.detach,
        };
        let a = ask("submit", json!(s))?;
        let (id, how) = (a["id"].as_u64().unwrap_or(0), a["how"].as_str().unwrap_or("?").to_string());
        let job: Job = serde_json::from_value(a["job"].clone()).map_err(|e| e.to_string())?;
        let name = format!("job {id} ({})", job.work.class());
        match how.as_str() {
            "reused" => {
                let ago = host::now().saturating_sub(job.ended.unwrap_or(0)) / 60;
                eprintln!(
                    "lichen-orch: green already: {name} passed on this exact content {ago} min ago (--fresh reruns)"
                );
            }
            "joined" => eprintln!("lichen-orch: joined {name}, the same work is {}", job.state.word()),
            _ => eprintln!("lichen-orch: {name} in {}", tree.display()),
        }
        if o.detach || how == "reused" {
            if o.json {
                println!("{a}");
            }
            return Ok(0);
        }
        let end = follow(id, !o.json)?;
        // a shared run that turned out to have started from other content says nothing about ours
        let other =
            how == "joined" && end.state == State::Passed && key.is_some() && end.vouches_for() != key.as_deref();
        if other && round == 0 {
            eprintln!("lichen-orch: {name} ran on other content than this tree has now; running again");
            continue;
        }
        if o.json {
            println!("{}", json!(end));
        }
        return Ok(end.exit_code());
    }
    unreachable!()
}

/// Print a job's log from the start and its waiting reasons until it ends. A daemon restart in between is bridged.
pub fn follow(id: u64, show: bool) -> Res<Job> {
    let mut log = Tail::new(&crate::exec::job_dir(&orch_dir(), id).join("log"), show);
    let (mut said, mut misses) = (String::new(), 0);
    loop {
        let mut r = send("wait", json!({ "id": id }))?;
        // wake up often enough to print the log as it grows
        let _ = r.get_ref().set_read_timeout(Some(Duration::from_millis(300)));
        let mut line = String::new();
        loop {
            log.pump();
            match r.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue, // keeps a partial line
                Err(_) => break,
            }
            let a: Reply = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            line.clear();
            misses = 0;
            if !a.ok {
                return Err(a.error);
            }
            let j: Job = serde_json::from_value(a.data).map_err(|e| e.to_string())?;
            if j.state.ended() {
                log.pump();
                let why = if j.reason.is_empty() { String::new() } else { format!(": {}", j.reason) };
                let took = j.ended.unwrap_or(0).saturating_sub(j.started.or(j.ended).unwrap_or(0));
                eprintln!("lichen-orch: job {id} {} in {took} s{why}", j.state.word());
                return Ok(j);
            }
            // the figures in a reason change all the time; say it again only when its kind changes
            let kind: String = j.reason.chars().filter(|c| !c.is_ascii_digit()).collect();
            if j.state == State::Queued && !j.reason.is_empty() && kind != said {
                eprintln!("lichen-orch: job {id} waits: {}", j.reason);
                said = kind;
            }
        }
        misses += 1;
        if misses > 20 {
            return Err(format!("lost the daemon; the job goes on: lichen-orch wait {id}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

struct Tail {
    path: PathBuf,
    at: u64,
    show: bool,
}

impl Tail {
    fn new(path: &Path, show: bool) -> Tail {
        Tail { path: path.into(), at: 0, show }
    }
    fn pump(&mut self) {
        if !self.show {
            return;
        }
        let Ok(mut f) = std::fs::File::open(&self.path) else { return };
        if f.seek(SeekFrom::Start(self.at)).is_err() {
            return;
        }
        let mut buf = vec![];
        if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            self.at += buf.len() as u64;
            let mut o = io::stdout().lock();
            let _ = o.write_all(&buf).and_then(|()| o.flush());
        }
    }
}
