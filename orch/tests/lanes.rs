//! The real binary against temp git repos with a bare "origin" and a fake check.sh: lanes, the integration queue,
//! landing, the reports and `retire`. Each test has its own state dir (so its own daemon and units) and quits it.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_lichen-orch");

struct Fx {
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            c.env_remove(k);
        }
    }
    let o = c.arg("-C").arg(dir).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str, msg: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-qm", msg]);
}

impl Fx {
    fn new(name: &str) -> Fx {
        let root = std::env::temp_dir().join(format!("lo{}{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (origin, repo, state) = (root.join("origin.git"), root.join("repo"), root.join("st"));
        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["clone", "-q", origin.to_str().unwrap(), "repo"]);
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")] {
            git(&repo, &["config", k, v]);
        }
        git(&repo, &["switch", "-qc", "main"]);
        // red when the tree holds red.marker: a branch can make its own gate fail
        commit(&repo, "check.sh", "#!/bin/sh\n[ -e red.marker ] && exit 1\nexit 0\n", "chore: gate (#1)");
        std::fs::set_permissions(repo.join("check.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        git(&repo, &["commit", "-qam", "chore: mode (#1)"]);
        commit(&repo, "Cargo.toml", "[workspace]\n", "chore: manifest (#1)");
        commit(&repo, "shared.txt", "one\ntwo\n", "chore: shared (#1)");
        git(&repo, &["push", "-q", "origin", "main"]);
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", root.join("hook-ran").display())).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Fx { root, repo, state }
    }

    /// A branch off the current main, then main moves on, so every rebase really rewrites.
    fn branch(&self, name: &str, file: &str, text: &str, msg: &str) {
        git(&self.repo, &["switch", "-qc", name, "main"]);
        commit(&self.repo, file, text, msg);
        git(&self.repo, &["switch", "-q", "main"]);
    }

    fn orch(&self, args: &[&str]) -> (i32, String, String) {
        let o: Output = Command::new(BIN)
            .args(args)
            .current_dir(&self.repo)
            .env("LICHEN_ORCH_DIR", &self.state)
            .env("LICHEN_ORCH_LIMITS", "disk=100,tmp=100")
            .env_remove("LICHEN_ORCH_OWNER")
            .env_remove("LICHEN_CHECK_FORCE")
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into(),
            String::from_utf8_lossy(&o.stderr).into(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (c, o, e) = self.orch(args);
        assert_eq!(c, 0, "{args:?}: {o}{e}");
        o
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut a = vec!["--json"];
        a.extend(args);
        serde_json::from_str(&self.ok(&a)).unwrap()
    }

    fn cands(&self) -> Vec<serde_json::Value> {
        self.json(&["integrate", "list"]).as_array().cloned().unwrap_or_default()
    }

    /// Wait (the host is busy) for a candidate matching `want`.
    fn wait_cand(&self, what: &str, want: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let end = Instant::now() + Duration::from_secs(240);
        loop {
            if let Some(c) = self.cands().into_iter().find(&want) {
                return c;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {:?}", self.cands());
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn rev(&self, r: &str) -> String {
        git(&self.repo, &["rev-parse", r])
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.orch(&["quit"]);
        std::thread::sleep(Duration::from_millis(400));
        let _ = Command::new("git").arg("-C").arg(&self.repo).args(["worktree", "prune"]).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn branches(c: &serde_json::Value) -> Vec<String> {
    c["items"].as_array().unwrap().iter().map(|i| i["branch"].as_str().unwrap().to_string()).collect()
}

#[test]
fn lanes_are_validated_and_exclusive() {
    let fx = Fx::new("l");
    fx.ok(&[
        "lanes",
        "set",
        "7",
        "title=first",
        "owner=wt-1",
        "branch=feat/7-x",
        "state=active",
        "worktree=/w/one",
        "next=write it",
    ]);
    let (c, _, e) = fx.orch(&["lanes", "set", "8", "owner=wt-1"]);
    assert_ne!(c, 0);
    assert!(e.contains("#7"), "names the holder: {e}");
    let (c, _, e) = fx.orch(&["lanes", "set", "8", "worktree=/w/one"]);
    assert!(c != 0 && e.contains("#7"), "{e}");
    let (c, _, e) = fx.orch(&["lanes", "set", "8", "state=bogus"]);
    assert!(c != 0 && e.contains("state"), "{e}");
    fx.ok(&["lanes", "set", "7", "gate=abcdef1:green"]);
    let l = fx.json(&["lanes", "show", "7"]);
    assert_eq!(l[0]["lane"]["evidence"]["gate"]["sha"], "abcdef1");
    assert_eq!(l[0]["lane"]["state"], "active");
    // the branch does not exist: the live read says so, the record is untouched
    assert!(fx.ok(&["lanes"]).contains("no branch"));
    fx.ok(&["lanes", "drop", "7"]);
    assert!(fx.ok(&["lanes"]).contains("no lanes"));
}

/// Queue a branch and wait until its candidate is green. While it is, no later item joins a candidate, so the
/// items added next are certain to wait together (an add wakes the daemon, which freezes at once).
fn hold(fx: &Fx, branch: &str) -> serde_json::Value {
    fx.ok(&["integrate", "add", branch]);
    fx.wait_cand("the held candidate green", |c| c["state"] == "green" && branches(c) == [branch])
}

#[test]
fn add_refuses_wip_code_without_an_issue_reviews_not_ok_and_unlanded_dependencies() {
    let fx = Fx::new("r");
    fx.branch("feat/wip", "a.rs", "1\n", "wip: half (#2)");
    fx.branch("feat/noissue", "b.rs", "1\n", "feat: no issue named");
    fx.branch("feat/docs", "n.md", "1\n", "docs: only a note");
    fx.branch("feat/rev", "c.rs", "1\n", "feat: c (#5)");
    fx.branch("feat/dep", "d.rs", "1\n", "feat: d (#6)");
    let refuse = |b: &str, want: &str| {
        let (c, _, e) = fx.orch(&["integrate", "add", b]);
        assert!(c != 0 && e.contains(want), "{b}: {e}");
    };
    refuse("feat/wip", "wip commit");
    refuse("feat/noissue", "without (#N)");
    std::fs::create_dir_all(fx.state.join("reviews")).unwrap();
    std::fs::write(
        fx.state.join("reviews/5-rev.md"),
        "## findings\n- [H1] severity=high status=open\n## verdict\nok-after: H1\n",
    )
    .unwrap();
    refuse("feat/rev", "not ok");
    fx.ok(&["lanes", "set", "6", "branch=feat/dep", "depends_on=9"]);
    refuse("feat/dep", "#9, which has not landed");
    fx.ok(&["lanes", "set", "9", "state=landed"]);
    // a note needs no issue; once queued it is queued
    let held = hold(&fx, "feat/docs");
    refuse("feat/docs", "queued already");
    fx.ok(&["integrate", "add", "feat/dep"]);
    fx.ok(&["integrate", "drop", &held["id"].to_string()]);
}

#[test]
fn a_candidate_is_rebased_gated_and_landed_with_the_hook_and_a_conflict_drops_only_its_item() {
    let fx = Fx::new("g");
    fx.branch("feat/a", "a.rs", "a\n", "feat: a (#11)");
    fx.branch("feat/c", "shared.txt", "one\nTWO\n", "feat: c edits shared (#13)");
    commit(&fx.repo, "shared.txt", "one\nother\n", "chore: shared moves (#1)");
    git(&fx.repo, &["push", "-q", "origin", "main"]);
    let old_a = fx.rev("feat/a");
    fx.ok(&["lanes", "set", "11", "branch=feat/a", "state=ready"]);
    let c = hold(&fx, "feat/a");
    assert!(fx.state.join("integration/.git").exists(), "its own worktree");
    let id = c["id"].to_string();
    // c queues behind the green candidate and conflicts once it is rebased onto the new main
    fx.ok(&["integrate", "add", "feat/c"]);
    // an agent may not land
    let o = Command::new(BIN)
        .args(["integrate", "land", &id])
        .current_dir(&fx.repo)
        .env("LICHEN_ORCH_DIR", &fx.state)
        .env("LICHEN_ORCH_OWNER", "wt-3")
        .output()
        .unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("person or the main session"));
    let out = fx.ok(&["integrate", "land", &id]);
    assert!(out.contains("landed"), "{out}");
    assert!(fx.root.join("hook-ran").exists(), "the normal pre-push hook ran");
    git(&fx.repo, &["fetch", "-q", "origin"]);
    assert_eq!(git(&fx.repo, &["rev-parse", "origin/main"]), c["head"].as_str().unwrap());
    assert_ne!(fx.rev("feat/a"), old_a, "the branch moved to its rebased tip");
    git(&fx.repo, &["merge-base", "--is-ancestor", "feat/a", "origin/main"]);
    let lane = &fx.json(&["lanes", "show", "11"])[0]["lane"];
    assert_eq!(lane["state"], "landed");
    assert_eq!(lane["evidence"]["gate"]["sha"].as_str().unwrap().len(), 40);
    assert!(lane["evidence"]["hardware"].is_null(), "landing proves the gate, nothing else");
    let red = fx.wait_cand("the conflicting item", |c| c["state"] == "red" && branches(c).is_empty());
    assert!(red["dropped"][0][0] == "feat/c" && red["dropped"][0][1].as_str().unwrap().contains("conflict"), "{red}");
    let rec = fx.ok(&["recover"]);
    assert!(rec.lines().count() < 60 && rec.contains("candidate"), "{rec}");
}

#[test]
fn a_red_combined_gate_is_gated_item_by_item_and_a_moved_main_requeues_the_landing() {
    let fx = Fx::new("x");
    fx.branch("feat/hold", "h.rs", "h\n", "feat: h (#20)");
    fx.branch("feat/good", "g.rs", "g\n", "feat: g (#21)");
    fx.branch("feat/bad", "red.marker", "x\n", "feat: bad (#22)");
    let h = hold(&fx, "feat/hold");
    fx.ok(&["integrate", "add", "feat/good"]);
    fx.ok(&["integrate", "add", "feat/bad"]);
    fx.ok(&["integrate", "land", &h["id"].to_string()]);
    let g = fx.wait_cand("the good item alone, green", |c| c["state"] == "green" && branches(c) == ["feat/good"]);
    assert_eq!(g["solo"], true, "gated alone after the combined gate was red");
    let bad = fx.cands().into_iter().find(|c| branches(c) == ["feat/bad"]).expect("the bad one is on its own");
    assert!(bad["solo"] == true);
    // origin moves under the green candidate: landing puts it back in the queue and pushes nothing
    let other = fx.root.join("other");
    git(&fx.root, &["clone", "-q", fx.root.join("origin.git").to_str().unwrap(), "other"]);
    for (k, v) in [("user.name", "t"), ("user.email", "t@example.com")] {
        git(&other, &["config", k, v]);
    }
    commit(&other, "moved.txt", "m\n", "chore: moved (#1)");
    git(&other, &["push", "-q", "origin", "main"]);
    let _ = std::fs::remove_file(fx.root.join("hook-ran"));
    let (c, o, _) = fx.orch(&["integrate", "land", &g["id"].to_string()]);
    assert_ne!(c, 0, "{o}");
    assert!(o.contains("requeue"), "{o}");
    assert!(!fx.root.join("hook-ran").exists(), "nothing was pushed");
    let again = fx.wait_cand("the item gated again", |c| {
        c["state"] == "green" && branches(c) == ["feat/good"] && c["id"] != g["id"]
    });
    assert_eq!(again["solo"], true);
}

#[test]
fn retire_removes_only_a_clean_worktree_whose_commits_are_safe() {
    let fx = Fx::new("w");
    let wt = fx.root.join("wt-clean");
    git(&fx.repo, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap(), "main"]);
    let list = fx.ok(&["worktrees"]);
    assert!(list.contains("wt-clean") && list.contains("abandoned"), "{list}");
    // unpushed work is unique work
    commit(&wt, "u.txt", "u\n", "feat: u (#3)");
    let (c, _, e) = fx.orch(&["retire", wt.to_str().unwrap()]);
    assert!(c != 0 && e.contains("exist on no remote"), "{e}");
    assert!(fx.ok(&["worktrees"]).contains("unique work"));
    git(&wt, &["push", "-q", "origin", "side"]);
    std::fs::write(wt.join("scratch"), "s").unwrap();
    let (c, _, e) = fx.orch(&["retire", wt.to_str().unwrap()]);
    assert!(c != 0 && e.contains("untracked"), "{e}");
    std::fs::remove_file(wt.join("scratch")).unwrap();
    fx.ok(&["lanes", "set", "3", &format!("worktree={}", wt.display())]);
    let (c, _, e) = fx.orch(&["retire", wt.to_str().unwrap()]);
    assert!(c != 0 && e.contains("lane"), "{e}");
    fx.ok(&["lanes", "drop", "3"]);
    let (c, _, e) = fx.orch(&["retire", fx.repo.to_str().unwrap()]);
    assert!(c != 0 && e.contains("main checkout"), "{e}");
    fx.ok(&["retire", wt.to_str().unwrap()]);
    assert!(!wt.exists());
    assert!(git(&fx.repo, &["branch", "--list", "side"]).contains("side"), "the branch stays");
    let d = fx.orch(&["doctor"]).1;
    assert!(d.contains("daemon"), "{d}");
}
