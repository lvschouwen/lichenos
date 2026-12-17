//! The git work of integration: rebasing a candidate in the daemon's own worktree, and landing a green one.
//! Every destructive call goes through `checked`, which proves the directory is the integration worktree and not a
//! lane's tree or the main checkout.
use crate::client::{ask, Res};
use crate::gitx::{self, git, run, run_err};
use crate::host;
use crate::integrate::{integration_tree, may_land, Cand, Item};
use serde_json::json;
use std::path::{Path, PathBuf};

pub struct Prep {
    pub base: String,
    /// the items that rebased, with their new tips
    pub items: Vec<Item>,
    pub dropped: Vec<(String, String)>,
}

/// The integration worktree, or an error: never anything else.
fn checked(tree: &Path, repo: &Path) -> Result<PathBuf, String> {
    let real = tree.canonicalize().map_err(|e| format!("{}: {e}", tree.display()))?;
    let top = gitx::toplevel(&real).and_then(|t| t.canonicalize().ok());
    let main = gitx::main_checkout(&real).and_then(|t| t.canonicalize().ok());
    let is_repo = repo.canonicalize().ok() == Some(real.clone());
    if top.as_deref() != Some(real.as_path()) || main.as_deref() == Some(real.as_path()) || is_repo {
        return Err(format!("{} is not the integration worktree: nothing was changed there", tree.display()));
    }
    if real.file_name().and_then(|n| n.to_str()) != Some("integration") {
        return Err(format!("{} is not named integration", real.display()));
    }
    Ok(real)
}

/// `-c user.*` arguments when the repository has no committer of its own: the daemon's environment is bare.
fn identity(tree: &Path) -> Vec<String> {
    if run(tree, &["config", "user.email"]).is_some_and(|e| !e.is_empty()) {
        return vec![];
    }
    ["-c", "user.name=lichen-orch", "-c", "user.email=lichen-orch@localhost"].map(String::from).to_vec()
}

fn ensure_tree(repo: &Path, tree: &Path) -> Result<PathBuf, String> {
    if !tree.join(".git").exists() {
        if tree.exists() && std::fs::read_dir(tree).map_or(true, |mut d| d.next().is_some()) {
            return Err(format!("{} exists and is not a worktree", tree.display()));
        }
        run(repo, &["worktree", "prune"]);
        run_err(repo, &["worktree", "add", "--detach", &tree.to_string_lossy(), "origin/main"])?;
    }
    checked(tree, repo)
}

/// Fetch, put the integration worktree on origin/main and rebase the items one after another. A conflict drops that
/// item only, with the reason; the worktree is left on the last good tip.
pub fn prepare(repo: &Path, tree: &Path, items: &[Item], _state: &Path) -> Result<Prep, String> {
    run_err(repo, &["fetch", "origin"])?;
    let tree = ensure_tree(repo, tree)?;
    let base = gitx::rev(&tree, "origin/main").ok_or("no origin/main")?;
    run_err(&tree, &["checkout", "-q", "-f", "--detach", &base])?;
    run_err(&tree, &["clean", "-fdq"])?; // not -x: target/ stays warm
    let who = identity(&tree);
    let mut cur = base.clone();
    let (mut ok, mut dropped) = (vec![], vec![]);
    for item in items {
        let mut args: Vec<&str> = who.iter().map(String::as_str).collect();
        args.extend(["rebase", "--onto", &cur, "origin/main", &item.tip]);
        match run_err(&tree, &args) {
            Ok(_) => {
                cur = gitx::rev(&tree, "HEAD").ok_or("no HEAD after a rebase")?;
                ok.push(Item { rebased: Some(cur.clone()), ..item.clone() });
            }
            Err(e) => {
                let _ = run(&tree, &["rebase", "--abort"]);
                run_err(&tree, &["checkout", "-q", "-f", "--detach", &cur])?;
                run_err(&tree, &["clean", "-fdq"])?;
                dropped.push((
                    item.branch.clone(),
                    format!("conflict when rebased onto {}: {e}", &base[..8.min(base.len())]),
                ));
            }
        }
    }
    Ok(Prep { base, items: ok, dropped })
}

pub enum Fail {
    /// origin/main moved: the items wait for the next candidate
    Requeue(String),
    /// the candidate stays green; the reason is shown
    Keep(String),
}

/// Move a lane's branch to its rebased tip, only when it still is at the recorded tip and no changes would be lost.
pub fn move_branch(repo: &Path, item: &Item) -> String {
    let (Some(new), r) = (item.rebased.as_deref(), format!("refs/heads/{}", item.branch)) else {
        return "no new tip".into();
    };
    let Some(cur) = gitx::rev(repo, &r) else { return "branch is gone".into() };
    if cur == new {
        return "already there".into();
    }
    if cur != item.tip {
        return "left alone: the branch moved on since it was queued".into();
    }
    let wt = gitx::worktrees(repo).into_iter().find(|w| w.branch.as_deref() == Some(&item.branch));
    let done = |r: Result<String, String>| {
        r.map(|_| "moved to the rebased tip".to_string()).unwrap_or_else(|e| format!("left alone: {e}"))
    };
    match wt {
        None => done(run_err(repo, &["update-ref", &r, new, &item.tip])),
        Some(w) => {
            let dirty = run(&w.path, &["status", "--porcelain", "-uno"]).is_none_or(|s| !s.is_empty());
            if dirty || w.head != item.tip {
                return format!("left alone: checked out in {} with changes", w.path.display());
            }
            // --keep refuses when a change would be lost; the branch moves with the checkout
            done(run_err(&w.path, &["reset", "--keep", new]))
        }
    }
}

fn land_git(c: &Cand, tree: &Path) -> Result<Vec<(String, String)>, Fail> {
    let repo = Path::new(&c.repo);
    let tree = checked(tree, repo).map_err(Fail::Keep)?;
    let head = c.head.as_deref().ok_or(Fail::Keep("the candidate has no head".into()))?;
    if gitx::rev(&tree, "HEAD").as_deref() != Some(head) {
        return Err(Fail::Keep("the integration worktree is not at the candidate's head".into()));
    }
    run_err(&tree, &["fetch", "origin"]).map_err(Fail::Keep)?;
    let main = gitx::rev(&tree, "origin/main");
    if main.as_deref() != Some(head) {
        if main != c.base {
            return Err(Fail::Requeue("origin/main moved since the gate".into()));
        }
        // the normal pre-push hook runs here and may take minutes; its output is the user's
        let st = git(&tree).args(["push", "origin", "HEAD:main"]).status().map_err(|e| Fail::Keep(e.to_string()))?;
        if !st.success() {
            return Err(Fail::Keep("git push was refused (see its output above)".into()));
        }
    }
    Ok(c.items.iter().map(|i| (i.branch.clone(), move_branch(repo, i))).collect())
}

pub fn land(id: u64, json: bool) -> Res<i32> {
    may_land(
        std::env::var("LICHEN_ORCH_OWNER").ok().as_deref(),
        std::env::var("USER").ok().as_deref(),
        host::inside_job(&crate::daemon::unit_prefix(&crate::client::orch_dir())),
    )?;
    let b = ask("integrate.land_begin", json!({"id": id}))?;
    let c: Cand = serde_json::from_value(b["cand"].clone()).map_err(|e| e.to_string())?;
    let tree = b["tree"].as_str().map_or_else(|| integration_tree(&crate::client::state_dir()), PathBuf::from);
    let (outcome, reason, moved) = match land_git(&c, &tree) {
        Ok(m) => ("landed", format!("pushed {}", c.head.as_deref().unwrap_or("?")), m),
        Err(Fail::Requeue(r)) => ("requeue", r, vec![]),
        Err(Fail::Keep(r)) => ("keep", r, vec![]),
    };
    ask("integrate.land_end", json!({"id": id, "outcome": outcome, "reason": reason}))?;
    if json {
        println!("{}", json!({"id": id, "outcome": outcome, "reason": reason, "branches": moved}));
    } else {
        println!("candidate {id}: {outcome}: {reason}");
        moved.iter().for_each(|(b, r)| println!("  {b}: {r}"));
    }
    Ok(if outcome == "landed" { 0 } else { 1 })
}
