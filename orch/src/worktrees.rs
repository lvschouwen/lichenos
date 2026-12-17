//! Worktrees: what stands where, whose it is, whether anything in it exists nowhere else, and the one safe way to
//! remove one (`retire`, which has no force).
use crate::client::Res;
use crate::gitx::{self, run, Wt};
use crate::lanes::Lane;
use crate::model::Job;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Serialize, Debug, Clone, Default)]
pub struct Row {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
    pub main: bool,
    pub lanes: Vec<u64>,
    pub owner: String,
    pub base: String,
    pub dirty: usize,
    pub untracked: usize,
    /// commits no remote and not main has
    pub unpushed: usize,
    /// commits on top of origin/main
    pub ahead: usize,
    pub stashed: bool,
    pub jobs: Vec<u64>,
    pub flags: Vec<String>,
}

fn count(dir: &Path, args: &[&str]) -> usize {
    run(dir, &[&["rev-list", "--count"], args].concat()).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Commits in this worktree's HEAD that no remote has and that are not on main: the ones a removal would lose.
pub fn lost_commits(path: &Path) -> usize {
    count(path, &["HEAD", "--not", "--remotes", "main"])
}

/// Lanes that claim a worktree: by its path, or by the branch checked out in it.
pub fn claimants<'a>(w: &Wt, lanes: &'a [Lane]) -> Vec<&'a Lane> {
    lanes
        .iter()
        .filter(|l| l.state.open())
        .filter(|l| {
            l.worktree.as_deref().is_some_and(|p| Path::new(p) == w.path)
                || (!l.branch.is_empty() && w.branch.as_deref() == Some(&l.branch))
        })
        .collect()
}

/// The flags of one row. Abandoned = no lane and nothing that exists only here.
pub fn flags(r: &Row) -> Vec<String> {
    let mut f = vec![];
    let unique = r.dirty + r.untracked + r.unpushed > 0 || r.stashed;
    if !r.main && r.lanes.is_empty() {
        f.push(if unique { "unique work, no lane" } else { "abandoned" }.to_string());
    }
    if r.lanes.len() > 1 {
        f.push(format!("{} lanes on one tree", r.lanes.len()));
    }
    f
}

pub fn gather(from: &Path, lanes: &[Lane], jobs: &[Job]) -> Vec<Row> {
    let stash = run(from, &["stash", "list"]).unwrap_or_default();
    gitx::worktrees(from)
        .into_iter()
        .enumerate()
        .filter(|(_, w)| !w.prunable)
        .map(|(n, w)| {
            let claim = claimants(&w, lanes);
            let (dirty, untracked) =
                run(&w.path, &["status", "--porcelain"]).map(|s| gitx::status_counts(&s)).unwrap_or((0, 0));
            let mut r = Row {
                branch: w.branch.clone(),
                head: w.head.chars().take(8).collect(),
                main: n == 0,
                lanes: claim.iter().map(|l| l.issue).collect(),
                owner: claim.iter().map(|l| l.owner.as_str()).filter(|o| !o.is_empty()).collect::<Vec<_>>().join(","),
                base: claim
                    .first()
                    .map(|l| l.base.clone())
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| "origin/main".into()),
                dirty,
                untracked,
                unpushed: lost_commits(&w.path),
                ahead: count(&w.path, &["HEAD", "--not", "origin/main"]),
                stashed: w.branch.as_deref().is_some_and(|b| gitx::stashed_on(&stash, b)),
                jobs: jobs.iter().filter(|j| !j.state.ended() && j.tree == w.path).map(|j| j.id).collect(),
                path: w.path,
                flags: vec![],
            };
            r.flags = flags(&r);
            r
        })
        .collect()
}

pub fn line(r: &Row) -> String {
    let name = r.branch.clone().unwrap_or_else(|| format!("({})", r.head));
    let lane = if r.lanes.is_empty() {
        "-".to_string()
    } else {
        r.lanes.iter().map(|l| format!("#{l}")).collect::<Vec<_>>().join(",")
    };
    let mut extra = String::new();
    if r.dirty + r.untracked > 0 {
        extra += &format!(" dirty {}+{}", r.dirty, r.untracked);
    }
    if r.unpushed > 0 {
        extra += &format!(" unpushed {}", r.unpushed);
    }
    if r.stashed {
        extra += " stash";
    }
    if !r.jobs.is_empty() {
        extra += &format!(" jobs {:?}", r.jobs);
    }
    let fl = if r.flags.is_empty() { String::new() } else { format!("  <- {}", r.flags.join("; ")) };
    format!(
        "{} {} lane {lane} {} base {}{extra}{fl}",
        r.path.display(),
        name,
        if r.owner.is_empty() { "-" } else { &r.owner },
        r.base
    )
}

/// Why a worktree may not be removed. Empty = it may. No force exists.
pub fn retire_refusals(r: &Row, is_integration: bool) -> Vec<String> {
    let mut why = vec![];
    if r.main {
        why.push("it is the main checkout".into());
    }
    if is_integration {
        why.push("it is the integration worktree (the daemon owns it)".into());
    }
    if r.dirty + r.untracked > 0 {
        why.push(format!("it has uncommitted work ({} changed, {} untracked)", r.dirty, r.untracked));
    }
    if r.stashed {
        why.push("a stash entry was made on its branch".into());
    }
    if r.unpushed > 0 {
        why.push(format!("{} commit(s) exist on no remote and not on main", r.unpushed));
    }
    if !r.jobs.is_empty() {
        why.push(format!("jobs {:?} run in it", r.jobs));
    }
    if !r.lanes.is_empty() {
        why.push(format!(
            "open lane(s) {} hold it",
            r.lanes.iter().map(|l| format!("#{l}")).collect::<Vec<_>>().join(", ")
        ));
    }
    why
}

/// Remove one worktree with plain `git worktree remove` (no --force: git itself refuses a dirty tree too).
pub fn retire(path: &Path, rows: &[Row], integration: &Path) -> Res<String> {
    let want = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
    let row = rows
        .iter()
        .find(|r| r.path.canonicalize().ok().as_deref() == Some(want.as_path()))
        .ok_or(format!("{} is not a worktree of this repository", want.display()))?;
    let is_int = integration.canonicalize().ok().as_deref() == Some(want.as_path());
    let why = retire_refusals(row, is_int);
    if !why.is_empty() {
        return Err(format!("{} stays:\n  {}", want.display(), why.join("\n  ")));
    }
    let main = rows.iter().find(|r| r.main).map(|r| r.path.clone()).ok_or("no main checkout")?;
    gitx::run_err(&main, &["worktree", "remove", &want.to_string_lossy()])?;
    Ok(format!("removed {} (its branch stays)", want.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Row {
        Row { path: "/w/a".into(), branch: Some("b".into()), ..Row::default() }
    }

    #[test]
    fn flags_tell_abandoned_from_unique_work_and_double_claims() {
        assert_eq!(flags(&row()), vec!["abandoned"]);
        assert_eq!(flags(&Row { unpushed: 1, ..row() }), vec!["unique work, no lane"]);
        assert_eq!(flags(&Row { stashed: true, ..row() }), vec!["unique work, no lane"]);
        assert!(flags(&Row { lanes: vec![1], ..row() }).is_empty());
        assert!(flags(&Row { lanes: vec![1, 2], ..row() })[0].contains("2 lanes"));
        assert!(flags(&Row { main: true, ..row() }).is_empty());
    }

    #[test]
    fn retire_refuses_everything_that_could_lose_work() {
        assert!(retire_refusals(&row(), false).is_empty());
        for r in [
            Row { main: true, ..row() },
            Row { dirty: 1, ..row() },
            Row { untracked: 1, ..row() },
            Row { stashed: true, ..row() },
            Row { unpushed: 2, ..row() },
            Row { jobs: vec![3], ..row() },
            Row { lanes: vec![9], ..row() },
        ] {
            assert_eq!(retire_refusals(&r, false).len(), 1, "{r:?}");
        }
        assert_eq!(retire_refusals(&row(), true).len(), 1);
    }
}
