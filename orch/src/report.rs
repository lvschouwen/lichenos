//! The reports over everything: status, recover, worktrees, handover, doctor, and `retire`. One snapshot is gathered
//! (each source fails on its own and says so), then rendered by pure functions.
use crate::client::{ask, orch_dir, state_dir, Res};
use crate::integrate::{self, CState, Cand};
use crate::lanes::{self, LState};
use crate::model::{Job, State};
use crate::worktrees::{self, Row as Wt};
use crate::{gitx, host, reviews, unit, view};
use serde_json::{json, Value};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// one screen: what runs, what waits, what needs a decision
    Status,
    /// everything a fresh session needs to go on, with numbered next actions
    Recover,
    /// every worktree with its branch, owner, dirty state, unpushed work and running jobs (read-only)
    Worktrees,
    /// remove one worktree, only when it is clean and nothing in it exists nowhere else (no force)
    Retire { path: PathBuf },
    /// the state as markdown, for an issue comment or the next session
    Handover,
    /// check the coordinator itself: daemon, installed version, sccache, units, leftovers
    Doctor,
}

pub struct RevRow {
    pub name: String,
    pub issue: u64,
    pub verdict: String,
    pub ok: bool,
}

pub struct Snap {
    pub jobs: Vec<Job>,
    pub lanes: Vec<lanes::Row>,
    pub cands: Vec<Cand>,
    pub reviews: Vec<RevRow>,
    pub wts: Vec<Wt>,
    pub bench: Option<Value>,
    pub warnings: Vec<String>,
}

/// Reviews worth a person's attention: not ok, and about an open lane or a commit origin/main lacks.
fn pending_reviews(state: &Path, repo: Option<&Path>, lanes: &[lanes::Lane]) -> Vec<RevRow> {
    reviews::all(state)
        .into_iter()
        .filter(|(_, r)| !reviews::verdict_ok(r))
        .filter_map(|(name, r)| {
            let issue: u64 = name.split('-').next()?.parse().ok()?;
            let open = lanes.iter().any(|l| l.issue == issue && l.state.open());
            let unmerged =
                r.meta.get("range").map(|x| reviews::range_end(x)).filter(|c| !c.is_empty()).is_some_and(|c| {
                    repo.and_then(|d| gitx::run(d, &["merge-base", "--is-ancestor", &c, "origin/main"]).map(|_| false))
                        .is_none()
                });
            (open || unmerged).then_some(RevRow { name, issue, verdict: r.verdict, ok: false })
        })
        .collect()
}

pub fn gather() -> Res<Snap> {
    let mut warnings = vec![];
    let jobs: Vec<Job> = view::jobs()?.into_iter().map(|(j, _)| j).collect();
    let repo = gitx::toplevel(Path::new("."));
    let lane_recs = ask("lane.list", json!({}))
        .and_then(|v| serde_json::from_value::<Vec<lanes::Lane>>(v).map_err(|e| e.to_string()));
    let lane_recs = lane_recs.unwrap_or_else(|e| {
        warnings.push(format!("lanes: {e}"));
        vec![]
    });
    let cands = integrate::list().unwrap_or_else(|e| {
        warnings.push(format!("integrate: {e}"));
        vec![]
    });
    let wts = match &repo {
        Some(r) => worktrees::gather(r, &lane_recs, &jobs),
        None => {
            warnings.push("not in a git worktree: no git facts".into());
            vec![]
        }
    };
    let revs = pending_reviews(&state_dir(), repo.as_deref(), &lane_recs);
    let lanes = lanes::rows(repo.as_deref(), lane_recs);
    let bench = crate::bench::snapshot().map_err(|e| warnings.push(format!("bench: {e}"))).ok();
    Ok(Snap { jobs, lanes, cands, reviews: revs, wts, bench, warnings })
}

/// What to do next, most urgent first.
pub fn actions(s: &Snap) -> Vec<String> {
    let mut a = vec![];
    let mut cands: Vec<&Cand> = s.cands.iter().collect();
    cands.sort_by_key(|c| c.state != CState::Green); // a landing first
    for c in cands {
        match c.state {
            CState::Green => a.push(format!("land candidate {} (lichen-orch integrate land {})", c.id, c.id)),
            CState::Red => a.push(format!(
                "candidate {} is red{}: fix it, then queue again, or integrate drop {}",
                c.id,
                c.job.map(|j| format!(" (job {j}: lichen-orch logs {j} -n 40)")).unwrap_or_default(),
                c.id
            )),
            CState::Landing => a.push(format!("candidate {} is landing: finish it or wait", c.id)),
            _ => {}
        }
    }
    for j in s.jobs.iter().filter(|j| matches!(j.state, State::Lost)) {
        a.push(format!("job {} was lost ({}): run it again if it mattered", j.id, j.reason));
    }
    for r in s.lanes.iter().filter(|r| r.lane.state.open()) {
        let l = &r.lane;
        if !l.branch.is_empty() && r.facts.is_none() {
            a.push(format!(
                "lane #{}: branch {} does not exist: fix the record (lane set {} branch=...)",
                l.issue, l.branch, l.issue
            ));
        }
        if let Some(p) = &l.worktree {
            if !s.wts.iter().any(|w| w.path == Path::new(p)) && !s.wts.is_empty() {
                a.push(format!("lane #{}: worktree {p} is not a worktree any more", l.issue));
            }
        }
        if l.state == LState::Blocked {
            a.push(format!("lane #{} is blocked: {}", l.issue, l.blocked_by));
        }
        if l.state == LState::Ready && !s.cands.iter().any(|c| c.items.iter().any(|i| i.branch == l.branch)) {
            a.push(format!("lane #{} is ready: lichen-orch integrate add {}", l.issue, l.branch));
        }
        if r.facts.as_ref().is_some_and(|f| f.unpushed > 0) && l.state != LState::Active {
            a.push(format!("lane #{} has unpushed commits and is {}", l.issue, l.state.word()));
        }
    }
    for r in &s.reviews {
        a.push(format!("review {} is {}", r.name, r.verdict));
    }
    for w in s.wts.iter().filter(|w| !w.main) {
        if w.flags.iter().any(|f| f.starts_with("unique")) {
            a.push(format!("{}: work with no lane: record it (lane set) or finish it", w.path.display()));
        } else if w.flags.iter().any(|f| f == "abandoned") {
            a.push(format!("{} is abandoned: lichen-orch retire {}", w.path.display(), w.path.display()));
        }
        if w.lanes.len() > 1 {
            a.push(format!("{}: {} lanes claim it", w.path.display(), w.lanes.len()));
        }
    }
    a
}

fn counts<'a>(it: impl Iterator<Item = &'a str>) -> String {
    let mut m: Vec<(String, usize)> = vec![];
    for w in it {
        match m.iter_mut().find(|(k, _)| k == w) {
            Some(e) => e.1 += 1,
            None => m.push((w.into(), 1)),
        }
    }
    if m.is_empty() {
        "none".into()
    } else {
        m.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")
    }
}

pub fn status_text(s: &Snap) -> String {
    let open: Vec<&Job> = s.jobs.iter().filter(|j| !j.state.ended()).collect();
    let mut o = vec![format!("jobs:   {}", counts(open.iter().map(|j| j.state.word())))];
    o.extend(open.iter().take(5).map(|j| format!("          {} {} {}", j.id, j.state.word(), j.work.class())));
    o.push(format!("lanes:  {}", counts(s.lanes.iter().map(|r| r.lane.state.word()))));
    o.push(format!(
        "queue:  {}",
        counts(s.cands.iter().map(|c| if c.state == CState::Waiting && c.frozen {
            "preparing"
        } else {
            state_word(c)
        }))
    ));
    if let Some(b) = &s.bench {
        let t = crate::bench::text(b);
        o.push(format!("bench:  {}", t.lines().take(2).collect::<Vec<_>>().join(", ")));
    }
    let a = actions(s);
    o.push(if a.is_empty() { "nothing needs a decision".into() } else { "needs a decision:".into() });
    o.extend(a.iter().take(6).map(|x| format!("  - {x}")));
    o.extend(s.warnings.iter().map(|w| format!("  ! {w}")));
    o.join("\n")
}

fn state_word(c: &Cand) -> &'static str {
    match c.state {
        CState::Waiting => "waiting",
        CState::Gating => "gating",
        CState::Green => "green",
        CState::Red => "red",
        CState::Landing => "landing",
        CState::Landed => "landed",
    }
}

pub fn recover_text(s: &Snap, md: bool) -> String {
    let h = |t: &str| if md { format!("\n## {t}") } else { format!("\n{t}:") };
    let mut o = vec![if md { "# Handover".to_string() } else { "lichen-orch recover".to_string() }];
    o.push(h("jobs"));
    let open: Vec<&Job> = s.jobs.iter().filter(|j| !j.state.ended()).collect();
    o.extend(open.iter().map(|j| format!("  {} {} {} in {}", j.id, j.state.word(), j.work.class(), j.tree.display())));
    if open.is_empty() {
        o.push("  none open".into());
    }
    o.push(h("lanes"));
    let live: Vec<_> = s.lanes.iter().filter(|r| r.lane.state.open()).collect();
    o.extend(live.iter().map(|r| format!("  {}", lanes::line(r))));
    o.push(format!("  ({} landed)", s.lanes.len() - live.len()));
    o.push(h("candidates"));
    o.extend(s.cands.iter().filter(|c| c.state != CState::Landed).map(|c| format!("  {}", integrate::line(c))));
    o.push(h("reviews pending or not ok"));
    o.extend(s.reviews.iter().map(|r| format!("  {}: {}", r.name, r.verdict)));
    o.push(h("worktrees"));
    o.extend(s.wts.iter().filter(|w| !w.main).map(|w| format!("  {}", worktrees::line(w))));
    if let Some(b) = &s.bench {
        o.push(h("bench"));
        o.extend(crate::bench::text(b).lines().map(|l| format!("  {l}")));
    }
    o.push(h("next"));
    let a = actions(s);
    o.extend(a.iter().enumerate().map(|(n, x)| format!("  {}. {x}", n + 1)));
    if a.is_empty() {
        o.push("  nothing is waiting for a decision".into());
    }
    o.extend(s.warnings.iter().map(|w| format!("  ! {w}")));
    o.join("\n")
}

pub fn snap_json(s: &Snap) -> Value {
    json!({
        "jobs": s.jobs.iter().filter(|j| !j.state.ended()).collect::<Vec<_>>(),
        "lanes": s.lanes.iter().map(|r| json!({"lane": r.lane, "git": r.facts})).collect::<Vec<_>>(),
        "candidates": s.cands,
        "reviews": s.reviews.iter().map(|r| json!({"name": r.name, "issue": r.issue, "verdict": r.verdict, "ok": r.ok})).collect::<Vec<_>>(),
        "worktrees": s.wts,
        "bench": s.bench,
        "actions": actions(s),
        "warnings": s.warnings,
    })
}

/// (ok, what, detail) per check.
type Check = (bool, &'static str, String);

fn doctor_checks() -> Vec<Check> {
    let mut c: Vec<Check> = vec![];
    let sock = crate::client::socket(&orch_dir());
    let up = UnixStream::connect(&sock).is_ok();
    c.push((
        up,
        "daemon",
        if up { format!("answers on {}", sock.display()) } else { "not running (the next command starts it)".into() },
    ));
    let mut open_units = vec![];
    if up {
        if let Ok(p) = ask("ping", json!({})) {
            let exe = p["exe"].as_str().unwrap_or("?").to_string();
            let installed = state_dir().join("bin/lichen-orch");
            let test = std::env::var_os("LICHEN_ORCH_DIR").is_some();
            let same =
                test || installed.canonicalize().ok().is_some_and(|i| Path::new(&exe).canonicalize().ok() == Some(i));
            c.push((
                same,
                "binary",
                if test {
                    "test instance: not compared".into()
                } else {
                    format!("daemon runs {exe}, installed is {}", installed.display())
                },
            ));
        }
        open_units = view::jobs()
            .unwrap_or_default()
            .into_iter()
            .filter(|(j, _)| !j.state.ended())
            .map(|(j, _)| j.unit)
            .collect();
        if let Ok(h) = ask("host", json!({})) {
            let (d, t) = (h["disk_free_mb"].as_u64().unwrap_or(0), h["tmp_free_mb"].as_u64().unwrap_or(0));
            c.push((d >= 5000 && t >= 500, "disk", format!("{d} MB free for builds, {t} MB in tmp")));
        }
    }
    let sc = unit::sccache_up();
    c.push((sc, "sccache", if sc { "unit is up".into() } else { "unit is down (the next job starts it)".into() }));
    let prefix = match std::env::var_os("LICHEN_ORCH_DIR") {
        Some(d) => format!("lichen-job-t{}-", crate::content::short(&d.to_string_lossy())),
        None => "lichen-job-".into(),
    };
    let ours = |n: &str| {
        n.starts_with(&prefix)
            && (std::env::var_os("LICHEN_ORCH_DIR").is_some()
                || n[prefix.len()..].starts_with(|ch: char| ch.is_ascii_digit()))
    };
    let units = std::process::Command::new("systemctl")
        .args(["--user", "list-units", "lichen-job-*", "--all", "--plain", "--no-legend"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split_whitespace().next().map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let stray: Vec<String> = units
        .iter()
        .map(|u| u.trim_end_matches(".service").to_string())
        .filter(|u| ours(u) && !open_units.contains(u))
        .collect();
    c.push((
        stray.is_empty(),
        "units",
        if stray.is_empty() { "no leftover job units".into() } else { format!("leftover: {}", stray.join(", ")) },
    ));
    let tmp: Vec<String> = std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| ours(n) && !open_units.contains(n))
        .collect();
    c.push((
        tmp.is_empty(),
        "temp dirs",
        if tmp.is_empty() {
            "none left".into()
        } else {
            format!("leftover in {}: {}", std::env::temp_dir().display(), tmp.join(", "))
        },
    ));
    c
}

pub fn cli(cmd: Cmd, json: bool) -> Res<i32> {
    let emit = |v: Value, text: String| println!("{}", if json { v.to_string() } else { text });
    match cmd {
        Cmd::Status => {
            let s = gather()?;
            emit(snap_json(&s), status_text(&s));
        }
        Cmd::Recover => {
            let s = gather()?;
            emit(snap_json(&s), recover_text(&s, false));
        }
        Cmd::Handover => {
            let s = gather()?;
            emit(snap_json(&s), recover_text(&s, true));
        }
        Cmd::Worktrees => {
            let s = gather()?;
            emit(json!(s.wts), s.wts.iter().map(worktrees::line).collect::<Vec<_>>().join("\n"));
        }
        Cmd::Retire { path } => {
            // fail closed: the lanes and the jobs are asked, and an unreachable daemon refuses
            let s = gather()?;
            if let Some(w) = s.warnings.iter().find(|w| w.starts_with("lanes") || w.starts_with("not in")) {
                return Err(format!("not retiring anything: {w}"));
            }
            let int = integrate::integration_tree(&state_dir());
            let msg = worktrees::retire(&path, &s.wts, &int)?;
            emit(json!({"retired": path}), msg);
        }
        Cmd::Doctor => {
            let c = doctor_checks();
            let v: Vec<Value> = c.iter().map(|(ok, n, d)| json!({"check": n, "ok": ok, "detail": d})).collect();
            emit(
                json!(v),
                c.iter()
                    .map(|(ok, n, d)| format!("{} {n:<10} {d}", if *ok { "ok  " } else { "FAIL" }))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            return Ok(i32::from(c.iter().any(|(ok, ..)| !ok)));
        }
    }
    let _ = host::now();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> Snap {
        Snap { jobs: vec![], lanes: vec![], cands: vec![], reviews: vec![], wts: vec![], bench: None, warnings: vec![] }
    }

    fn cand(id: u64, st: CState) -> Cand {
        Cand {
            id,
            repo: "/r".into(),
            items: vec![],
            state: st,
            frozen: true,
            solo: false,
            added: 0,
            since: 0,
            base: None,
            head: None,
            job: Some(4),
            dropped: vec![],
            note: String::new(),
            retry_at: 0,
        }
    }

    #[test]
    fn next_actions_put_a_landing_before_housekeeping() {
        let mut s = snap();
        s.wts.push(Wt { path: "/w/x".into(), flags: vec!["abandoned".into()], ..Wt::default() });
        s.cands = vec![cand(2, CState::Red), cand(1, CState::Green)];
        let a = actions(&s);
        assert!(a[0].contains("land candidate 1") && a[1].contains("red") && a[2].contains("retire /w/x"), "{a:?}");
    }

    #[test]
    fn a_missing_branch_and_a_vanished_worktree_are_reconciled() {
        let mut s = snap();
        s.wts.push(Wt { path: "/w/main".into(), main: true, ..Wt::default() });
        let l =
            lanes::Lane { issue: 5, branch: "gone".into(), worktree: Some("/w/gone".into()), ..lanes::Lane::default() };
        s.lanes.push(lanes::Row { lane: l, facts: None });
        let a = actions(&s);
        assert!(
            a.iter().any(|x| x.contains("branch gone does not exist"))
                && a.iter().any(|x| x.contains("/w/gone is not a worktree")),
            "{a:?}"
        );
    }

    #[test]
    fn the_reports_stay_short_and_say_when_nothing_waits() {
        let s = snap();
        assert!(status_text(&s).contains("nothing needs a decision"));
        assert!(recover_text(&s, false).lines().count() < 30);
        assert!(recover_text(&s, true).contains("## lanes"));
        assert_eq!(counts(["a", "b", "a"].into_iter()), "2 a, 1 b");
    }
}
