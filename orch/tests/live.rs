//! The coordinator against the real systemd user manager, with throwaway trees whose scripts sleep instead of build.
//! Every test has its own state directory, so its daemon, units and journal are its own.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_lichen-orch");

struct World {
    dir: PathBuf,
    limits: String,
}

impl World {
    fn new(name: &str, limits: &str) -> World {
        let dir = PathBuf::from(format!("/tmp/orch-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state")).unwrap();
        World { dir, limits: format!("disk=0,tmp=0,{limits}") }
    }

    /// A git tree with a Lichen tree's entry points. `build.sh` logs its span and writes its output directory.
    fn tree(&self, name: &str) -> PathBuf {
        let t = self.dir.join(name);
        std::fs::create_dir_all(&t).unwrap();
        let build = "#!/bin/bash\necho \"start $1 $(date +%s%N)\" >> ../spans-${PWD##*/}\nsleep \"${2:-1}\"\nmkdir -p target; echo \"$1\" > target/out\necho \"end $1 $(date +%s%N)\" >> ../spans-${PWD##*/}\necho built \"$1\"\n";
        // the gate runs a nested build, and can be told to fail, to leave a daemon behind, or to change its tree
        let check = "#!/bin/bash\necho gate >> ../gates\n[ -e nested ] && ./build.sh nested 0\n[ -e orphan ] && { setsid sleep 300 & echo $! > ../orphan.pid; }\n[ -e slow ] && sleep 2\n[ -e mutate ] && echo x >> data\n[ ! -e bad ]\n";
        for (f, text) in
            [("build.sh", build), ("check.sh", check), ("Cargo.toml", ""), (".gitignore", "target\n"), ("data", "1\n")]
        {
            std::fs::write(t.join(f), text).unwrap();
        }
        assert!(Command::new("chmod")
            .arg("+x")
            .args([t.join("build.sh"), t.join("check.sh")])
            .status()
            .unwrap()
            .success());
        for a in [&["init", "-q"][..], &["add", "-A"], &["commit", "-q", "-m", "x"]] {
            let mut c = Command::new("git");
            for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("GIT_")) {
                c.env_remove(k);
            }
            c.arg("-C").arg(&t).args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ]);
            assert!(c.args(a).status().unwrap().success());
        }
        t
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args).env("LICHEN_ORCH_DIR", self.dir.join("state")).env("LICHEN_ORCH_LIMITS", &self.limits);
        c.env_remove("LICHEN_CHECK_FORCE").stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }
    fn orch(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn run(&self, tree: &Path, args: &[&str]) -> Child {
        self.cmd(&[&["run", "--tree", tree.to_str().unwrap()], args].concat()).spawn().unwrap()
    }
    /// Submit without waiting and return the id.
    fn detach(&self, tree: &Path, args: &[&str]) -> u64 {
        let o = self.orch(&[&["--json", "run", "--detach", "--tree", tree.to_str().unwrap()], args].concat());
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", text(&o)));
        v["id"].as_u64().unwrap()
    }
    fn job(&self, id: u64) -> Value {
        let o = self.orch(&["--json", "jobs"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", text(&o)));
        v.as_array().unwrap().iter().find(|j| j["id"] == id).cloned().unwrap_or(Value::Null)
    }
    fn until(&self, id: u64, state: &str) -> Value {
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            let j = self.job(id);
            if j["state"] == state {
                return j;
            }
            assert!(Instant::now() < end, "job {id} is not {state}: {j}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn daemon_pid(&self) -> u32 {
        let u = format!("lichen-orchd-{}", lichen_orch::content::short(&self.dir.join("state").to_string_lossy()));
        let o = Command::new("systemctl").args(["--user", "show", &u, "-p", "MainPID", "--value"]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
    }
    fn spans(&self, tree: &str) -> Vec<(String, String, u128)> {
        let t = std::fs::read_to_string(self.dir.join(format!("spans-{tree}"))).unwrap_or_default();
        let row = |l: &str| {
            let f: Vec<&str> = l.split(' ').collect();
            (f[0].to_string(), f[1].to_string(), f[2].parse().unwrap())
        };
        t.lines().map(row).collect()
    }
    fn gates(&self) -> usize {
        std::fs::read_to_string(self.dir.join("gates")).unwrap_or_default().lines().count()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let o = self.orch(&["--json", "jobs"]);
        for j in serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
        {
            if !matches!(j["state"].as_str(), Some("passed" | "failed" | "cancelled" | "lost")) {
                let id = j["id"].to_string();
                self.orch(&["cancel", &id]);
                self.orch(&["wait", &id]);
            }
        }
        self.orch(&["quit"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}
fn alive(pid: &str) -> bool {
    Path::new("/proc").join(pid).exists()
}

#[test]
fn independent_trees_overlap_and_one_output_directory_never_does() {
    let w = World::new("overlap", "jobs=4");
    let (a, b) = (w.tree("a"), w.tree("b"));
    let mut runs =
        [w.run(&a, &["build", "one", "1"]), w.run(&b, &["build", "one", "1"]), w.run(&a, &["build", "two", "1"])];
    for r in &mut runs {
        assert!(r.wait().unwrap().success());
    }
    let (sa, sb) = (w.spans("a"), w.spans("b"));
    assert_eq!(
        sa.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
        ["start", "end", "start", "end"],
        "serial in one tree"
    );
    let overlap = |s: &[(String, String, u128)]| s[0].2 < sb[1].2 && sb[0].2 < s[1].2;
    assert!(overlap(&sa[..2]) || overlap(&sa[2..]), "two trees at the same time: {sa:?} {sb:?}");
}

#[test]
fn the_job_limit_holds_and_waiting_says_why() {
    let w = World::new("limit", "jobs=1");
    let (a, b) = (w.tree("a"), w.tree("b"));
    let first = w.detach(&a, &["build", "one", "1"]);
    w.until(first, "running");
    let second = w.detach(&b, &["build", "one", "0"]);
    std::thread::sleep(Duration::from_millis(400));
    let j = w.job(second);
    assert_eq!(j["state"], "queued");
    assert!(j["reason"].as_str().unwrap().contains("heavy jobs run"), "{j}");
    w.until(second, "passed");
}

#[test]
fn a_short_host_admits_nothing() {
    let w = World::new("short", "avail=99999999");
    let id = w.detach(&w.tree("a"), &["build", "one", "0"]);
    std::thread::sleep(Duration::from_millis(600));
    let j = w.job(id);
    assert!(j["state"] == "queued" && j["reason"].as_str().unwrap().contains("host memory"), "{j}");
}

#[test]
fn equal_content_is_shared_while_it_runs_and_reused_when_green() {
    let w = World::new("dedup", "jobs=4");
    let (a, b) = (w.tree("a"), w.tree("b"));
    for t in [&a, &b] {
        std::fs::write(t.join("slow"), "").unwrap(); // untracked, so the trees are dirty and still equal
    }
    let first = w.detach(&a, &["check"]);
    w.until(first, "running");
    let o = w.run(&b, &["check"]).wait_with_output().unwrap();
    assert!(o.status.success() && text(&o).contains("joined"), "{}", text(&o));
    let o = w.run(&b, &["check"]).wait_with_output().unwrap();
    assert!(o.status.success() && text(&o).contains("green already"), "{}", text(&o));
    assert_eq!(w.gates(), 1, "one run served three requests");
    std::fs::write(b.join("data"), "2\n").unwrap();
    assert!(w.run(&b, &["check"]).wait().unwrap().success());
    assert_eq!(w.gates(), 2, "other content is another job");
    assert!(w.run(&b, &["check", "--full"]).wait().unwrap().success());
    assert_eq!(w.gates(), 2, "--full is the same gate");
    assert!(w.cmd(&["run", "--fresh", "--tree", b.to_str().unwrap(), "check"]).status().unwrap().success());
    assert_eq!(w.gates(), 3, "--fresh runs again");
}

#[test]
fn a_red_or_self_changing_gate_is_never_reused() {
    let w = World::new("red", "jobs=4");
    let a = w.tree("a");
    std::fs::write(a.join("bad"), "").unwrap();
    for _ in 0..2 {
        assert_eq!(w.run(&a, &["check"]).wait().unwrap().code(), Some(1), "the script's own status");
    }
    assert_eq!(w.gates(), 2);
    let b = w.tree("b");
    std::fs::write(b.join("mutate"), "").unwrap();
    for _ in 0..2 {
        assert!(w.run(&b, &["check"]).wait().unwrap().success());
    }
    assert_eq!(w.gates(), 4, "the tree changed under the run, so it vouches for nothing");
}

#[test]
fn a_nested_build_runs_inside_the_gate() {
    let w = World::new("nested", "jobs=1");
    let a = w.tree("a");
    std::fs::write(a.join("nested"), "").unwrap();
    std::fs::write(
        a.join("build.sh"),
        "#!/bin/bash\ngrep -q /lichen-job- /proc/self/cgroup && echo inside\n\"$ORCH\" run build x; echo \"nested submit: $?\"\n"
            .replace("$ORCH", BIN),
    )
    .unwrap();
    let o = w.run(&a, &["check"]).wait_with_output().unwrap();
    let t = text(&o);
    assert!(
        t.contains("inside") && t.contains("already inside a managed job") && t.contains("nested submit: 2"),
        "{t}"
    );
}

#[test]
fn cancel_ends_every_descendant_before_the_tree_is_free() {
    let w = World::new("cancel", "jobs=4");
    let a = w.tree("a");
    std::fs::write(a.join("orphan"), "").unwrap();
    std::fs::write(a.join("slow"), "").unwrap();
    std::fs::write(a.join("check.sh"), "#!/bin/bash\ntrap '' TERM\nsetsid bash -c 'trap \"\" TERM; echo $$ > ../orphan.pid; while :; do sleep 1; done' &\nwhile :; do sleep 1; done\n").unwrap();
    let id = w.detach(&a, &["check"]);
    w.until(id, "running");
    let pid_file = w.dir.join("orphan.pid");
    while !pid_file.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
    let next = w.detach(&a, &["build", "after", "0"]);
    assert!(w.orch(&["cancel", &id.to_string()]).status.success());
    // everything ignores SIGTERM: while it lives, the job is stopping and the tree stays taken
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(&pid));
    assert_eq!(w.job(id)["state"], "stopping");
    assert_eq!(w.job(next)["state"], "queued");
    w.until(id, "cancelled");
    assert!(!alive(&pid), "the detached descendant is gone too");
    w.until(next, "passed");
}

#[test]
fn a_process_left_behind_by_a_finished_job_is_ended() {
    let w = World::new("orphan", "jobs=4");
    let a = w.tree("a");
    std::fs::write(a.join("orphan"), "").unwrap();
    assert!(w.run(&a, &["check"]).wait().unwrap().success());
    let pid = std::fs::read_to_string(w.dir.join("orphan.pid")).unwrap().trim().to_string();
    assert!(!alive(&pid), "the job only ends when its cgroup is empty");
}

#[test]
fn a_killed_client_loses_nothing() {
    let w = World::new("client", "jobs=4");
    let a = w.tree("a");
    let mut c = w.run(&a, &["build", "one", "2"]);
    while w.spans("a").is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    c.kill().unwrap();
    c.wait().unwrap();
    // asking again joins the run that is still going
    let o = w.run(&a, &["build", "one", "2"]).wait_with_output().unwrap();
    assert!(o.status.success() && text(&o).contains("joined") && text(&o).contains("built one"), "{}", text(&o));
    assert_eq!(w.spans("a").len(), 2, "one build");
}

#[test]
fn a_killed_daemon_comes_back_with_its_queue_and_its_running_jobs() {
    let w = World::new("crash", "jobs=1");
    let (a, b) = (w.tree("a"), w.tree("b"));
    let mut watching = w.run(&a, &["build", "one", "3"]);
    while w.spans("a").is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let queued = w.detach(&b, &["build", "two", "0"]);
    let pid = w.daemon_pid();
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
    assert!(watching.wait().unwrap().success(), "the client bridges the restart and gets the real status");
    assert_ne!(w.daemon_pid(), pid);
    w.until(queued, "passed");
    assert_eq!((w.spans("a").len(), w.spans("b").len()), (2, 2), "nothing ran twice");
}

#[test]
fn a_result_written_while_no_daemon_lived_is_found() {
    let w = World::new("away", "jobs=4");
    let a = w.tree("a");
    std::fs::write(a.join("bad"), "").unwrap();
    std::fs::write(a.join("slow"), "").unwrap();
    let id = w.detach(&a, &["check"]);
    w.until(id, "running");
    assert!(w.orch(&["quit"]).status.success());
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(w.orch(&["wait", &id.to_string()]).status.code(), Some(1));
    assert_eq!(w.job(id)["state"], "failed");
}

#[test]
fn a_job_whose_shim_was_killed_is_lost_not_green() {
    let w = World::new("lost", "jobs=4");
    let a = w.tree("a");
    let id = w.detach(&a, &["build", "one", "30"]);
    let j = w.until(id, "running");
    let unit = j["unit"].as_str().unwrap();
    assert!(Command::new("systemctl").args(["--user", "kill", "-s", "KILL", unit]).status().unwrap().success());
    let j = w.until(id, "lost");
    assert!(j["reason"].as_str().unwrap().contains("signal"), "{j}");
    assert_eq!(w.orch(&["wait", &id.to_string()]).status.code(), Some(70));
}

#[test]
fn a_queued_job_can_be_cancelled_and_never_starts() {
    let w = World::new("dequeue", "jobs=1");
    let (a, b) = (w.tree("a"), w.tree("b"));
    let first = w.detach(&a, &["build", "one", "1"]);
    w.until(first, "running");
    let second = w.detach(&b, &["build", "two", "0"]);
    assert!(w.orch(&["cancel", &second.to_string()]).status.success());
    w.until(first, "passed");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(w.job(second)["state"], "cancelled");
    assert!(w.spans("b").is_empty());
}

#[test]
fn only_typed_work_in_a_lichen_tree_is_accepted() {
    let w = World::new("typed", "");
    let a = w.tree("a");
    let bad = |args: &[&str]| {
        let o = w.run(&a, args).wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    };
    bad(&["cargo", "run"]);
    bad(&["sub", "../../etc"]);
    bad(&["build", "x;y"]);
    std::fs::remove_file(a.join("Cargo.toml")).unwrap();
    bad(&["build", "x"]);
}

#[test]
fn a_daemon_without_its_state_directory_leaves() {
    let w = World::new("gone", "");
    w.orch(&["jobs"]);
    let pid = w.daemon_pid().to_string();
    assert!(alive(&pid));
    std::fs::remove_dir_all(&w.dir).unwrap();
    w.cmd(&["jobs"]).output().unwrap(); // any request wakes it before its idle minute is over
    let end = Instant::now() + Duration::from_secs(5);
    while alive(&pid) {
        assert!(Instant::now() < end, "still there");
        std::thread::sleep(Duration::from_millis(50));
    }
}
