//! Jobs as systemd transient user units. The unit's cgroup is the job's process tree: it ends when the kernel says it is
//! empty, a stop reaches every descendant, and neither the client nor the daemon has to stay alive for it.
use crate::host;
use crate::model::Job;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Longest run before systemd ends a job: a hung test must not hold a tree for ever.
const MAX_RUN_S: u32 = 3 * 3600;
pub const SCCACHE_UNIT: &str = "lichen-sccache";
const SCCACHE_PORT: u16 = 4226;

/// Run a helper, but never hang the daemon on it.
fn run(c: &mut Command) -> Result<Output, String> {
    let name = format!("{:?}", c.get_program());
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    let end = Instant::now() + Duration::from_secs(20);
    // the helpers print a few lines at most, well below a pipe's buffer
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{name} did not answer in 20 s"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().map_err(|e| e.to_string())
}

/// What systemd knows about a unit.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub active: bool,
    pub cgroup: String,
    /// `success`, `exit-code`, `signal`, `oom-kill`, `timeout`, ...
    pub result: String,
}

fn parse(text: &str) -> Info {
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").to_string();
    let state = get("ActiveState=");
    Info {
        active: matches!(state.as_str(), "active" | "activating" | "deactivating" | "reloading"),
        cgroup: get("ControlGroup="),
        result: get("Result="),
    }
}

pub fn query(unit: &str) -> Result<Info, String> {
    let o = run(Command::new("systemctl").args(["--user", "show", unit, "-p", "ActiveState,ControlGroup,Result"]))?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    Ok(parse(&String::from_utf8_lossy(&o.stdout)))
}

/// Start the job's unit (or adopt it when a daemon that died had started it) and return its cgroup.
pub fn start(job: &Job, dir: &Path, exe: &Path) -> Result<String, String> {
    let known = query(&job.unit)?;
    if known.active {
        return Ok(known.cgroup);
    }
    let log = dir.join("jobs").join(job.id.to_string()).join("log");
    let need = job.need.mem_mb;
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--quiet", "--service-type=exec", "--slice=background.slice"]);
    c.arg(format!("--unit={}", job.unit));
    c.arg(format!("--setenv=LICHEN_ORCH_DIR={}", dir.parent().unwrap_or(dir).display()));
    for p in [
        format!("StandardOutput=append:{}", log.display()),
        format!("StandardError=append:{}", log.display()),
        "KillMode=control-group".into(),
        "TimeoutStopSec=10".into(),
        "OOMPolicy=kill".into(),
        format!("RuntimeMaxSec={MAX_RUN_S}"),
        // The reservation, enforced: reclaim at twice, kill at three times. Both count page cache, hence the floors.
        format!("MemoryHigh={}M", (need * 2).max(4096)),
        format!("MemoryMax={}M", (need * 3).max(8192)),
        "MemorySwapMax=1G".into(),
        format!("CPUWeight={}", [200, 100, 50, 30][job.work.priority().min(3) as usize]),
    ] {
        c.arg("-p").arg(p);
    }
    c.arg("--").arg(exe).arg("exec").arg(job.id.to_string());
    let o = run(&mut c)?;
    if !o.status.success() {
        return Err(format!("systemd-run: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    for _ in 0..25 {
        if let Ok(i) = query(&job.unit) {
            return Ok(i.cgroup); // empty when it has already ended
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // a job whose processes cannot be found again must not run
    stop(&job.unit)?;
    Err("systemd does not answer about the unit it started".into())
}

/// Ask for the end of every process in the unit; SIGKILL follows after 10 s. Returns at once.
pub fn stop(unit: &str) -> Result<(), String> {
    let o = run(Command::new("systemctl").args(["--user", "stop", "--no-block", unit]))?;
    o.status.success().then_some(()).ok_or_else(|| String::from_utf8_lossy(&o.stderr).trim().to_string())
}

/// Drop a failed unit's leftover record.
pub fn forget(unit: &str) {
    let _ = run(Command::new("systemctl").args(["--user", "reset-failed", unit]));
}

pub fn sccache_up() -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], SCCACHE_PORT));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

/// One sccache server for the whole host, in a unit of its own. Started by a job's compiler instead, it would live in
/// that job's cgroup, die with it and break every other build. A server someone else runs is used, never replaced.
pub fn ensure_sccache() {
    if sccache_up() {
        return;
    }
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--quiet", "--collect", "--slice=background.slice", "--service-type=exec"]);
    c.arg(format!("--unit={SCCACHE_UNIT}"));
    for e in ["SCCACHE_START_SERVER=1", "SCCACHE_NO_DAEMON=1", "SCCACHE_IDLE_TIMEOUT=0"] {
        c.arg(format!("--setenv={e}"));
    }
    if let Some(p) = std::env::var_os("PATH") {
        c.arg(format!("--setenv=PATH={}", p.to_string_lossy()));
    }
    // it keeps the TMPDIR it starts with (#839): the default /tmp, never a job's own
    if run(c.args(["-p", "MemoryHigh=12G", "--", "sccache"])).is_ok_and(|o| o.status.success()) {
        for _ in 0..50 {
            if sccache_up() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// True while a compiler the sccache server started still writes below one of these directories: it runs outside the
/// job's cgroup, so the cgroup being empty does not cover it.
pub fn sccache_writes(dirs: &[std::path::PathBuf]) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else { return true };
    for p in procs.flatten() {
        let pid = p.file_name().to_string_lossy().to_string();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cmd) = std::fs::read(p.path().join("cmdline")) else { continue };
        let args: Vec<String> = cmd.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let compiler = args.first().is_some_and(|a| a.ends_with("rustc") || a.ends_with("/cc"));
        if !compiler || host::cgroup_of(&pid).is_some_and(|c| c.contains("/lichen-job-")) {
            continue; // a job's own processes are judged by its cgroup
        }
        let hit = |a: &String| dirs.iter().any(|d| a.contains(&*d.to_string_lossy()));
        if args.iter().any(hit) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemds_answer_parses() {
        let i = parse("Result=oom-kill\nControlGroup=/x/y.service\nActiveState=deactivating\n");
        assert_eq!(i, Info { active: true, cgroup: "/x/y.service".into(), result: "oom-kill".into() });
        assert!(!parse("ActiveState=inactive\nControlGroup=\n").active);
    }
}
