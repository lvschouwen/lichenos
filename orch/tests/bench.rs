//! The bench lease and the request book (#900), against the real binary. Every test has its own HOME (so its own
//! badge-logs), its own LICHEN_ORCH_DIR (so its own daemon unit) and tiny limits: nothing here reaches the real
//! ~/badge-logs or the real daemon.
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Env {
    home: PathBuf,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

impl Env {
    fn new(name: &str) -> Env {
        let home = std::env::temp_dir().join(format!("orch-bench-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        Env { home }
    }
    fn lock(&self) -> PathBuf {
        self.home.join("badge-logs/bench.lock")
    }
    fn orch(&self, args: &[&str]) -> (bool, String) {
        let o = Command::new(env!("CARGO_BIN_EXE_lichen-orch"))
            .args(args)
            .env("HOME", &self.home)
            .env("LICHEN_ORCH_DIR", self.home.join("state"))
            .env("LICHEN_ORCH_LIMITS", "disk=100,tmp=100")
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        (o.status.success(), text)
    }
    fn ok(&self, args: &[&str]) -> String {
        let (ok, t) = self.orch(args);
        assert!(ok, "{args:?} failed: {t}");
        t
    }
    fn refused(&self, args: &[&str], why: &str) -> String {
        let (ok, t) = self.orch(args);
        assert!(!ok && t.contains(why), "{args:?}: expected a refusal with {why:?}, got ok={ok}: {t}");
        t
    }
    fn file(&self) -> String {
        fs::read_to_string(self.lock()).unwrap()
    }
    fn put(&self, text: &str) {
        fs::create_dir_all(self.home.join("badge-logs")).unwrap();
        fs::write(self.lock(), text).unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.orch(&["quit"]);
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn a_claim_is_the_lock_file_and_a_second_claimer_waits() {
    let e = Env::new("claim");
    assert!(e.ok(&["bench"]).contains("lease: free"));
    assert!(e.ok(&["bench", "claim", "726", "45"]).contains("#726 holds the badge for 45 min"));
    let f = e.file();
    let exp: u64 = f.trim_end().strip_prefix("agent 726 ").unwrap().parse().unwrap();
    assert!((exp as i64 - (now() + 45 * 60) as i64).abs() < 30, "{f}");
    assert!(f.ends_with('\n'));
    e.refused(&["bench", "claim", "627"], "#726 holds the badge for");
    assert!(e.ok(&["bench", "claim", "726", "90"]).contains("90 min"));
    assert!(e.ok(&["bench", "show"]).contains("lease: #726 for"));
    e.refused(&["bench", "claim", "726", "121"], "minutes");
    e.refused(&["bench", "release", "627"], "not #627's");
    assert!(e.ok(&["bench", "beat", "726"]).contains("#726 holds the badge"));
    assert!(e.ok(&["bench", "release", "726", "--state", "good", "--note", "idle"]).contains("released"));
    assert!(!e.lock().exists());
    let shown = e.ok(&["bench"]);
    assert!(
        shown.contains("lease: free") && shown.contains("badge state: good") && shown.contains("note: idle"),
        "{shown}"
    );
}

#[test]
fn main_and_a_dead_run_are_told_apart() {
    let e = Env::new("main");
    e.put("");
    e.refused(&["bench", "claim", "5"], "main holds the bench");
    e.put("from main, by hand\n");
    e.refused(&["bench", "claim", "5"], "main holds the bench");
    e.refused(&["bench", "takeover", "--checked", "looked"], "main holds the bench");
    // a lichen-bench lock whose flock is free: the run died
    e.put("lichen-bench 4242\n");
    assert!(e.ok(&["bench", "claim", "5"]).contains("stale lichen-bench lock"));
    assert!(e.file().starts_with("agent 5 "));
}

#[test]
fn a_lapsed_lease_of_another_owner_is_not_granted_because_time_passed() {
    let e = Env::new("lapsed");
    e.ok(&["bench", "claim", "7", "10"]);
    let before = format!("agent 7 {}\n", now() - 3600);
    e.put(&before);
    let t = e.refused(&["bench", "claim", "8"], "never granted because time passed");
    assert!(t.contains("takeover"), "{t}");
    assert!(e.ok(&["bench"]).contains("expired"));
    assert_eq!(e.file(), before, "the refusal left the file alone");
    // the owner itself just continues
    assert!(e.ok(&["bench", "beat", "7"]).contains("#7"));
    assert!(e.ok(&["bench", "claim", "7"]).contains("#7 holds"));
    // lapse again, then main checks the badge
    e.put(&format!("agent 7 {}\n", now() - 60));
    e.refused(&["bench", "takeover", "--checked", ""], "--checked");
    assert!(e.ok(&["bench", "takeover", "--checked", "console answers, slots A/B as recorded"]).contains("cleared"));
    assert!(!e.lock().exists());
    assert!(e.ok(&["bench"]).contains("badge state: good"));
    assert!(e.ok(&["bench", "claim", "8"]).contains("#8 holds"));
}

#[test]
fn a_released_good_badge_lets_a_later_claim_pass_a_lapsed_file_only_while_nothing_runs() {
    let e = Env::new("good");
    e.ok(&["bench", "claim", "7"]);
    e.ok(&["bench", "release", "7", "--state", "good"]);
    // somebody else's expired lease appears (an old tool wrote it); the last state is good
    e.put(&format!("agent 6 {}\n", now() - 600));
    // (a) a bench operation runs: it holds the flock of the file
    let held = File::open(e.lock()).unwrap();
    held.lock().unwrap();
    e.refused(&["bench", "claim", "9"], "a bench run holds the badge");
    assert!(e.file().starts_with("agent 6 "));
    drop(held);
    // (b) free and good: granted, and the new lease says unknown until released
    assert!(e.ok(&["bench", "claim", "9"]).contains("taken over"));
    assert!(e.file().starts_with("agent 9 "));
    assert!(e.ok(&["bench"]).contains("badge state: unknown"));
}

#[test]
fn a_lease_that_vanished_needs_a_check_too() {
    let e = Env::new("vanished");
    e.ok(&["bench", "claim", "7"]);
    fs::remove_file(e.lock()).unwrap();
    assert!(e.ok(&["bench"]).contains("gone without a release"));
    e.refused(&["bench", "claim", "8"], "takeover --checked");
    assert!(e.ok(&["bench", "release", "8"]).contains("no claim to release"));
    e.ok(&["bench", "takeover", "--checked", "looked"]);
    e.ok(&["bench", "claim", "8"]);
}

#[test]
fn a_claim_that_lapsed_without_release_leaves_the_state_unknown() {
    let e = Env::new("unknown");
    e.ok(&["bench", "claim", "7"]);
    e.ok(&["bench", "release", "7", "--state", "good"]);
    e.ok(&["bench", "claim", "7"]);
    assert!(e.ok(&["bench"]).contains("badge state: unknown"));
    e.put(&format!("agent 7 {}\n", now() - 5));
    e.refused(&["bench", "claim", "8"], "state of the badge is unknown");
}

#[test]
fn requests_results_and_badge_facts() {
    let e = Env::new("book");
    let art = e.home.join("fw.bin");
    fs::write(&art, b"image bytes").unwrap();
    let log = e.home.join("run.log");
    fs::write(&log, b"ok\n").unwrap();
    let a = art.to_str().unwrap();
    e.refused(&["bench", "request", "12", "--title", "x", "--p4", "NOTASHA"], "not a commit sha");
    let t = e.ok(&[
        "bench",
        "request",
        "12",
        "--title",
        "boot A/B",
        "--p4",
        "abc1234",
        "--artefact",
        a,
        "--needs",
        "SD",
        "--person",
    ]);
    assert!(t.contains("request 1 for #12"), "{t}");
    e.ok(&["bench", "request", "13", "--title", "second"]);
    let shown = e.ok(&["bench"]);
    assert!(shown.contains("1 #12 boot A/B (open) [needs a person]"), "{shown}");
    let json = e.ok(&["--json", "bench"]);
    // the artefact is stored with its sha256 (of the 11 bytes above)
    let want = {
        let o = Command::new("sha256sum").arg(&art).output().unwrap();
        String::from_utf8_lossy(&o.stdout).split(' ').next().unwrap().to_string()
    };
    assert!(json.contains(&want), "{json}");
    e.refused(&["bench", "result", "9", "pass", "--log", log.to_str().unwrap()], "no request 9");
    e.refused(&["bench", "result", "1", "pass", "--log", "/no/such/log"], "No such file");
    e.ok(&["bench", "result", "1", "pass", "--log", log.to_str().unwrap(), "--note", "fine"]);
    e.refused(&["bench", "result", "1", "fail", "--log", log.to_str().unwrap()], "already has its result");
    let shown = e.ok(&["bench"]);
    assert!(shown.contains("latest results") && shown.contains("(pass)") && shown.contains("(open)"), "{shown}");
    e.ok(&["bench", "badge", "p4_a=abc1234", "c6=def5678", "note=bench A"]);
    e.refused(&["bench", "badge", "wifi=x"], "no badge fact");
    e.refused(&["bench", "badge", "p4_a"], "key=value");
    assert!(e.ok(&["bench"]).contains("p4_a=abc1234"));
    e.ok(&["bench", "badge", "p4_a="]);
    assert!(!e.ok(&["bench"]).contains("p4_a="));
}
