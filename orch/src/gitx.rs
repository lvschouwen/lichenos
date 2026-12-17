//! Git facts, read live and never stored (docs/orchestration.md decision 2), and the small pure rules about commits.
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A git command that sees nothing of the caller's GIT_* plumbing and never waits for a person.
pub fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            c.env_remove(k);
        }
    }
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_EDITOR", "true").arg("-C").arg(dir);
    c
}

/// Stdout without the trailing newline, None when git failed.
pub fn run(dir: &Path, args: &[&str]) -> Option<String> {
    let o = git(dir).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
}

/// Like `run`, but the error carries what git said.
pub fn run_err(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = git(dir).args(args).output().map_err(|e| format!("git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim_end().to_string())
    } else {
        let e = String::from_utf8_lossy(&o.stderr);
        let first = e.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed");
        Err(format!("git {}: {}", args.first().unwrap_or(&""), first.trim()))
    }
}

pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    run(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

pub fn rev(dir: &Path, what: &str) -> Option<String> {
    run(dir, &["rev-parse", "--verify", "--quiet", &format!("{what}^{{commit}}")])
}

/// The main checkout: the first entry of the worktree list, the same for every worktree of the repo.
pub fn main_checkout(dir: &Path) -> Option<PathBuf> {
    worktrees(dir).into_iter().next().map(|w| w.path)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Wt {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub prunable: bool,
}

/// `git worktree list --porcelain`: blocks separated by an empty line.
pub fn parse_worktrees(text: &str) -> Vec<Wt> {
    text.split("\n\n")
        .filter_map(|b| {
            let mut w = Wt { path: PathBuf::new(), head: String::new(), branch: None, prunable: false };
            for l in b.lines() {
                match l.split_once(' ') {
                    Some(("worktree", p)) => w.path = p.into(),
                    Some(("HEAD", h)) => w.head = h.into(),
                    Some(("branch", r)) => w.branch = Some(r.strip_prefix("refs/heads/").unwrap_or(r).into()),
                    _ if l == "prunable" || l.starts_with("prunable ") => w.prunable = true,
                    _ => {}
                }
            }
            (!w.path.as_os_str().is_empty()).then_some(w)
        })
        .collect()
}

pub fn worktrees(dir: &Path) -> Vec<Wt> {
    run(dir, &["worktree", "list", "--porcelain"]).map(|t| parse_worktrees(&t)).unwrap_or_default()
}

/// (changed tracked paths, untracked paths) from `status --porcelain`.
pub fn status_counts(porcelain: &str) -> (usize, usize) {
    let untracked = porcelain.lines().filter(|l| l.starts_with("??")).count();
    (porcelain.lines().filter(|l| !l.is_empty()).count() - untracked, untracked)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Facts {
    pub tip: String,
    pub dirty: usize,
    pub untracked: usize,
    /// commits the tip has that origin/main has not
    pub ahead: usize,
    /// commits no remote has
    pub unpushed: usize,
}

fn count(dir: &Path, args: &[&str]) -> usize {
    run(dir, &[&["rev-list", "--count"], args].concat()).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Facts of a branch of the repo; the worktree numbers only when it is checked out somewhere (`tree`).
pub fn facts(repo: &Path, refname: &str, tree: Option<&Path>) -> Option<Facts> {
    let tip = rev(repo, refname)?;
    let (dirty, untracked) =
        tree.and_then(|t| run(t, &["status", "--porcelain"])).map(|s| status_counts(&s)).unwrap_or((0, 0));
    Some(Facts {
        ahead: count(repo, &[&tip, "--not", "origin/main"]),
        unpushed: count(repo, &[&tip, "--not", "--remotes"]),
        tip,
        dirty,
        untracked,
    })
}

/// True when a stash entry was made on this branch (`On <b>:` or `WIP on <b>:`).
pub fn stashed_on(stash_list: &str, branch: &str) -> bool {
    let (a, b) = (format!("On {branch}:"), format!("WIP on {branch}:"));
    stash_list.lines().any(|l| l.contains(&a) || l.contains(&b))
}

/// `^\s*\[?wip` in any case, as the old gate had it.
pub fn is_wip(subject: &str) -> bool {
    let s = subject.trim_start();
    let s = s.strip_prefix('[').unwrap_or(s);
    s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("wip"))
}

/// "(#N" followed by `)` or `,`: the subject names its issue.
pub fn names_issue(subject: &str) -> bool {
    subject.match_indices("(#").any(|(i, _)| {
        let rest = &subject[i + 2..];
        let n = rest.chars().take_while(char::is_ascii_digit).count();
        n > 0 && rest[n..].starts_with([')', ','])
    })
}

/// Everything outside docs/ that is not a markdown note counts as code.
pub fn is_code(path: &str) -> bool {
    !(path.starts_with("docs/") || path.ends_with(".md"))
}

/// Issues named by `(#N)` in a subject.
pub fn issues_in(subject: &str) -> Vec<u64> {
    let mut v = vec![];
    for (i, _) in subject.match_indices('#') {
        let d: String = subject[i + 1..].chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = d.parse() {
            if subject[..i].ends_with('(') || subject[..i].ends_with(", ") {
                v.push(n);
            }
        }
    }
    v
}

/// What `integrate add` needs to know about a branch's own commits (those origin/main lacks).
#[derive(Debug, Default, Clone, Serialize, serde::Deserialize)]
pub struct Range {
    pub tip: String,
    pub count: usize,
    pub wip: Vec<String>,
    pub no_issue: Vec<String>,
    pub issues: Vec<u64>,
}

pub fn range(repo: &Path, refname: &str) -> Result<Range, String> {
    let tip = rev(repo, refname).ok_or(format!("no branch {refname}"))?;
    rev(repo, "origin/main").ok_or("no origin/main here: fetch first")?;
    // one record per commit: sha, subject, then its paths; merges have no paths of their own and are ignored
    let log =
        run_err(repo, &["log", "--no-merges", "--format=%x01%h %s", "--name-only", &format!("origin/main..{tip}")])?;
    let mut r = Range { tip, ..Range::default() };
    for rec in log.split('\u{1}').filter(|x| !x.trim().is_empty()) {
        let mut lines = rec.lines();
        let subject = lines.next().unwrap_or("");
        let text = subject.split_once(' ').map_or(subject, |x| x.1);
        r.count += 1;
        if is_wip(text) {
            r.wip.push(subject.into());
        }
        if !names_issue(text) && lines.any(|p| !p.is_empty() && is_code(p)) {
            r.no_issue.push(subject.into());
        }
        r.issues.extend(issues_in(text));
    }
    r.issues.sort_unstable();
    r.issues.dedup();
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wip_subjects_match_the_old_rule() {
        for s in ["wip", "WIP: x", "  [wip] x", "Wipe the log", "[WIP"] {
            assert!(is_wip(s), "{s}");
        }
        for s in ["feat: wip", "fix(x): y", "w", ""] {
            assert!(!is_wip(s), "{s}");
        }
    }

    #[test]
    fn issue_references() {
        assert!(names_issue("fix(x): y (#12)") && names_issue("fix: y (#12, #13)"));
        assert!(!names_issue("fix: y #12") && !names_issue("fix: (#)") && !names_issue("fix: (#12"));
        assert_eq!(issues_in("fix: y (#12, #13)"), vec![12, 13]);
        assert!(is_code("kernel/a.rs") && !is_code("docs/a.rs") && !is_code("README.md"));
    }

    #[test]
    fn worktree_list_and_status_and_stash_parse() {
        let t = "worktree /a\nHEAD abc\nbranch refs/heads/main\n\nworktree /b\nHEAD def\ndetached\nprunable gone\n";
        let w = parse_worktrees(t);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].branch.as_deref(), Some("main"));
        assert!(w[1].branch.is_none() && w[1].prunable);
        assert_eq!(status_counts(" M a\n?? b\nA  c\n?? d\n"), (2, 2));
        assert!(stashed_on("stash@{0}: On feat/x: y\nstash@{1}: WIP on z: q", "feat/x"));
        assert!(stashed_on("stash@{1}: WIP on z: q", "z") && !stashed_on("stash@{0}: On feat/xy: y", "feat/x"));
    }
}
