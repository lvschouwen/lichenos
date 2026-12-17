//! The queue of changes on their way to main (table "candidate"). `add` queues a branch tip; the daemon's tick freezes
//! the oldest waiting items into one candidate, rebases them in its own worktree, gates them there and records the
//! verdict; `land` (a person, in the client, so the pre-push hook has a terminal) pushes it. Review, gate, hardware and
//! release acceptance stay separate fields: nothing here infers one from another.
use crate::client::{ask, Res};
use crate::daemon::{Inner, Submit};
use crate::ext::{Apply, Task};
use crate::lanes::{self, LState, Lane, Mark};
use crate::model::{State, Work};
use crate::proto::Reply;
use crate::{content, gitx, host, landing, reviews};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// At most this many items share one gate.
const BATCH: usize = 3;
/// A landing that was never finished (the client died) is a green candidate again after this.
const LANDING_S: u64 = 600;
/// A failed fetch or a lost gate waits this long before the next try, so a broken remote is not hit every turn.
const BACKOFF_S: u64 = 60;
/// Landed records kept for the list.
const KEEP_LANDED: usize = 10;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub branch: String,
    pub tip: String,
    pub issues: Vec<u64>,
    /// the tip after the rebase onto origin/main
    #[serde(default)]
    pub rebased: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CState {
    Waiting,
    Gating,
    Green,
    Red,
    Landing,
    Landed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Cand {
    pub id: u64,
    pub repo: String,
    pub items: Vec<Item>,
    pub state: CState,
    /// the members are fixed: no later item joins
    #[serde(default)]
    pub frozen: bool,
    /// gated alone (after a red combined gate)
    #[serde(default)]
    pub solo: bool,
    pub added: u64,
    #[serde(default)]
    pub since: u64,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub job: Option<u64>,
    #[serde(default)]
    pub dropped: Vec<(String, String)>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub retry_at: u64,
}

/// The candidate being prepared right now. In memory on purpose: a persisted "busy" would outlive a daemon restart.
static INFLIGHT: Mutex<Option<u64>> = Mutex::new(None);

fn inflight() -> Option<u64> {
    *INFLIGHT.lock().unwrap_or_else(|e| e.into_inner())
}
fn set_inflight(v: Option<u64>) {
    *INFLIGHT.lock().unwrap_or_else(|e| e.into_inner()) = v;
}

fn key(id: u64) -> String {
    format!("{id:08}")
}

pub fn all(inner: &Inner) -> Vec<Cand> {
    let mut v: Vec<Cand> = inner.store.all("candidate").unwrap_or_default();
    v.sort_by_key(|c| c.id);
    v
}

fn save(inner: &mut Inner, c: &Cand) {
    if let Err(e) = inner.store.put("candidate", &key(c.id), c) {
        eprintln!("lichen-orch: candidate {}: {e}", c.id);
    }
}

fn forget(inner: &mut Inner, id: u64) {
    if let Err(e) = inner.store.delete("candidate", &key(id)) {
        eprintln!("lichen-orch: candidate {id}: {e}");
    }
}

fn state_dir(inner: &Inner) -> PathBuf {
    inner.dir.parent().map(Path::to_path_buf).unwrap_or_else(|| inner.dir.clone())
}

pub fn integration_tree(state: &Path) -> PathBuf {
    state.join("integration")
}

// ---- pure decisions ----------------------------------------------------------------------------------------

/// Why a branch may not be queued. Empty = it may.
pub fn refusals(
    branch: &str,
    range: &gitx::Range,
    issues: &[u64],
    lanes: &[Lane],
    queued: &[Cand],
    state: &Path,
) -> Vec<String> {
    let mut why = vec![];
    if range.count == 0 {
        why.push(format!("{branch} has no commits that origin/main lacks"));
    }
    why.extend(range.wip.iter().map(|s| format!("wip commit: {s}")));
    why.extend(range.no_issue.iter().map(|s| format!("code without (#N) in its subject: {s}")));
    if queued.iter().any(|c| c.state != CState::Landed && c.items.iter().any(|i| i.branch == branch)) {
        why.push(format!("{branch} is queued already"));
    }
    let mut all_issues: Vec<u64> = issues.iter().chain(&range.issues).copied().collect();
    all_issues.sort_unstable();
    all_issues.dedup();
    for i in &all_issues {
        why.extend(reviews::not_ok(state, *i));
        let lane = lanes.iter().find(|l| l.issue == *i);
        if lane.is_some_and(|l| l.review_required) && reviews::of_issue(state, *i).is_empty() {
            why.push(format!("lane #{i} requires a review and has no record"));
        }
        for d in lane.map(|l| l.depends_on.as_slice()).unwrap_or_default() {
            if !lanes.iter().any(|l| l.issue == *d && l.state == LState::Landed) {
                why.push(format!("lane #{i} depends on #{d}, which has not landed"));
            }
        }
    }
    why
}

/// The ids of the waiting items one candidate takes: the oldest, then up to BATCH-1 more of its kind.
pub fn pick(waiting: &[Cand]) -> Vec<u64> {
    let Some(first) = waiting.first() else { return vec![] };
    if first.solo {
        return vec![first.id];
    }
    waiting.iter().filter(|c| !c.solo && c.repo == first.repo).take(BATCH).map(|c| c.id).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    Green,
    Red,
    /// the job ended without a verdict (lost, cancelled, pruned): try again
    Again,
    Wait,
}

pub fn gate_of(job: Option<State>) -> Gate {
    match job {
        Some(State::Passed) => Gate::Green,
        Some(State::Failed) => Gate::Red,
        Some(State::Queued | State::Running | State::Stopping) => Gate::Wait,
        Some(State::Cancelled | State::Lost) | None => Gate::Again,
    }
}

/// A multi-item candidate as single waiting items, oldest first, each gated alone.
pub fn split(c: &Cand, first_id: u64, solo: bool) -> Vec<Cand> {
    c.items
        .iter()
        .enumerate()
        .map(|(n, i)| Cand {
            id: first_id + n as u64,
            items: vec![Item { rebased: None, ..i.clone() }],
            state: CState::Waiting,
            frozen: false,
            solo: solo || c.solo,
            since: c.since,
            base: None,
            head: None,
            job: None,
            dropped: vec![],
            note: String::new(),
            retry_at: 0,
            ..c.clone()
        })
        .collect()
}

/// May this caller land? A person, or the main session; not an agent's job and not a lane's owner.
pub fn may_land(owner: Option<&str>, user: Option<&str>, inside_job: bool) -> Result<(), String> {
    let me = owner.filter(|o| !o.is_empty());
    match (inside_job, me) {
        (true, _) => Err("landing is for a person or the main session, not for a job".into()),
        (false, Some(o)) if o != "main" && Some(o) != user => {
            Err(format!("landing is for a person or the main session; LICHEN_ORCH_OWNER is {o:?}"))
        }
        _ => Ok(()),
    }
}

// ---- the daemon's words ------------------------------------------------------------------------------------

fn next_id(inner: &Inner) -> u64 {
    all(inner).last().map_or(1, |c| c.id + 1)
}

fn add(inner: &mut Inner, arg: &Value) -> Reply {
    let (Some(branch), Some(repo)) = (arg["branch"].as_str(), arg["repo"].as_str()) else {
        return Reply::err("add needs a branch and a repo");
    };
    let Ok(range) = serde_json::from_value::<gitx::Range>(arg["range"].clone()) else {
        return Reply::err("add needs the branch's commits");
    };
    let mut issues: Vec<u64> = serde_json::from_value(arg["issues"].clone()).unwrap_or_default();
    let ls = lanes::all(inner);
    issues.extend(ls.iter().filter(|l| l.branch == branch).map(|l| l.issue));
    issues.sort_unstable();
    issues.dedup();
    let why = refusals(branch, &range, &issues, &ls, &all(inner), &state_dir(inner));
    if !why.is_empty() {
        return Reply::err(format!("{branch} is not queued:\n  {}", why.join("\n  ")));
    }
    let c = Cand {
        id: next_id(inner),
        repo: repo.into(),
        items: vec![Item { branch: branch.into(), tip: range.tip, issues, rebased: None }],
        state: CState::Waiting,
        frozen: false,
        solo: false,
        added: host::now(),
        since: host::now(),
        base: None,
        head: None,
        job: None,
        dropped: vec![],
        note: String::new(),
        retry_at: 0,
    };
    save(inner, &c);
    Reply::ok(json!(c))
}

fn drop_cand(inner: &mut Inner, id: u64) -> Reply {
    let Some(c) = all(inner).into_iter().find(|c| c.id == id) else { return Reply::err(format!("no candidate {id}")) };
    if inflight() == Some(id) || c.state == CState::Landing {
        return Reply::err(format!(
            "candidate {id} is being {}: wait",
            if c.state == CState::Landing { "landed" } else { "prepared" }
        ));
    }
    if let (CState::Gating, Some(j)) = (c.state, c.job) {
        let _ = inner.cancel(j, "integrate drop");
    }
    forget(inner, id);
    Reply::ok(json!({"id": id}))
}

fn land_begin(inner: &mut Inner, id: u64) -> Reply {
    let Some(mut c) = all(inner).into_iter().find(|c| c.id == id) else {
        return Reply::err(format!("no candidate {id}"));
    };
    if c.state != CState::Green {
        return Reply::err(format!("candidate {id} is not green (it is {:?}: {})", c.state, c.note));
    }
    // reviews are read again here: a verdict may have changed since the gate
    let st = state_dir(inner);
    let mut why = vec![];
    for i in c.items.iter().flat_map(|i| i.issues.iter()) {
        why.extend(reviews::not_ok(&st, *i));
    }
    if !why.is_empty() {
        return Reply::err(format!("candidate {id} may not land:\n  {}", why.join("\n  ")));
    }
    c.state = CState::Landing;
    c.since = host::now();
    save(inner, &c);
    Reply::ok(json!({"cand": c, "tree": integration_tree(&st)}))
}

/// The client's report on a landing: "landed", "requeue" (origin/main moved) or "keep" (the push failed; try again).
fn land_end(inner: &mut Inner, arg: &Value) -> Reply {
    let id = arg["id"].as_u64().unwrap_or(0);
    let Some(mut c) = all(inner).into_iter().find(|c| c.id == id) else {
        return Reply::err(format!("no candidate {id}"));
    };
    let reason = arg["reason"].as_str().unwrap_or("").to_string();
    match arg["outcome"].as_str() {
        Some("landed") => {
            c.state = CState::Landed;
            c.note = reason;
            let head = c.head.clone().unwrap_or_default();
            for i in &c.items {
                for mut l in
                    lanes::all(inner).into_iter().filter(|l| i.issues.contains(&l.issue) && l.branch == i.branch)
                {
                    l.state = LState::Landed;
                    l.evidence.gate = Some(Mark { sha: head.clone(), note: format!("candidate {id} green") });
                    l.updated = host::now();
                    let _ = lanes::save(inner, &l);
                }
            }
            save(inner, &c);
        }
        Some("requeue") => {
            let first = next_id(inner);
            forget(inner, id);
            for n in split(&c, first, c.solo) {
                save(inner, &n);
            }
        }
        _ => {
            c.state = CState::Green;
            c.note = reason;
            save(inner, &c);
        }
    }
    Reply::ok(json!({"id": id}))
}

pub fn answer(inner: &mut Inner, op: &str, arg: &Value) -> Option<Reply> {
    let id = arg["id"].as_u64().unwrap_or(0);
    Some(match op {
        "integrate.list" => Reply::ok(json!({"candidates": all(inner), "inflight": inflight()})),
        "integrate.add" => add(inner, arg),
        "integrate.drop" => drop_cand(inner, id),
        "integrate.land_begin" => land_begin(inner, id),
        "integrate.land_end" => land_end(inner, arg),
        _ => return None,
    })
}

/// Settle gates, release stuck landings, then hand out at most one preparation (one integration tree).
pub fn tick(inner: &mut Inner) -> Vec<Task> {
    let now = host::now();
    let mut cs = all(inner);
    for c in cs.iter_mut() {
        let before = (c.state, c.job);
        match (c.state, c.job) {
            (CState::Gating, job) => match gate_of(job.and_then(|j| inner.jobs.get(&j)).map(|j| j.state)) {
                Gate::Wait => {}
                Gate::Green => c.state = CState::Green,
                Gate::Red => c.state = CState::Red,
                Gate::Again => {
                    c.state = CState::Waiting;
                    c.note = "the gate ended without a verdict; trying again".into();
                    c.retry_at = now + BACKOFF_S;
                }
            },
            (CState::Landing, _) if now.saturating_sub(c.since) > LANDING_S => c.state = CState::Green,
            _ => {}
        }
        if before != (c.state, c.job) {
            c.since = now;
            if c.state == CState::Red && c.items.len() > 1 {
                // which item broke it? gate each alone
                let first = next_id(inner);
                forget(inner, c.id);
                for n in split(c, first, true) {
                    save(inner, &n);
                }
                return vec![];
            }
            save(inner, c);
        }
    }
    let landed: Vec<u64> = cs.iter().filter(|c| c.state == CState::Landed).map(|c| c.id).collect();
    for id in landed.iter().take(landed.len().saturating_sub(KEEP_LANDED)) {
        forget(inner, *id);
    }
    if inflight().is_some() || cs.iter().any(|c| matches!(c.state, CState::Gating | CState::Green | CState::Landing)) {
        return vec![];
    }
    let waiting: Vec<&Cand> = cs.iter().filter(|c| c.state == CState::Waiting).collect();
    let target = match waiting.iter().find(|c| c.frozen) {
        Some(c) if c.retry_at > now => return vec![],
        Some(c) => (*c).clone(),
        None => {
            let unfrozen: Vec<Cand> = waiting.iter().map(|c| (*c).clone()).collect();
            let ids = pick(&unfrozen);
            let Some(mut c) = unfrozen.iter().find(|c| ids.first() == Some(&c.id)).cloned() else { return vec![] };
            c.items = unfrozen.iter().filter(|w| ids.contains(&w.id)).flat_map(|w| w.items.clone()).collect();
            c.frozen = true;
            for id in ids.iter().skip(1) {
                forget(inner, *id);
            }
            save(inner, &c);
            c
        }
    };
    set_inflight(Some(target.id));
    let st = state_dir(inner);
    vec![Box::new(move || prepare_and_gate(target, st))]
}

/// Slow, no lock: rebase in the integration worktree and name the gate's content. The Apply submits the gate.
fn prepare_and_gate(c: Cand, state: PathBuf) -> Apply {
    let tree = integration_tree(&state);
    let prep = landing::prepare(Path::new(&c.repo), &tree, &c.items, &state);
    let key = prep
        .as_ref()
        .ok()
        .and_then(|p| {
            (!p.items.is_empty())
                .then(|| content::key(&tree, &Work::Check { args: vec![] }, &content::job_env(std::env::vars())))
        })
        .flatten();
    Box::new(move |inner: &mut Inner| {
        set_inflight(None);
        let Some(mut c) = all(inner).into_iter().find(|x| x.id == c.id) else { return };
        let now = host::now();
        c.since = now;
        match prep {
            Err(e) => {
                c.note = e;
                c.retry_at = now + BACKOFF_S;
            }
            Ok(p) => {
                c.dropped.extend(p.dropped);
                c.base = Some(p.base);
                c.head = p.items.last().and_then(|i| i.rebased.clone());
                c.items = p.items;
                if c.items.is_empty() {
                    c.state = CState::Red;
                    c.note = "nothing is left to gate: every item conflicts".into();
                } else {
                    let s = Submit {
                        work: Work::Check { args: vec![] },
                        tree,
                        owner: "lichen-orch".into(),
                        env: content::job_env(std::env::vars()),
                        key,
                        fresh: false,
                        detached: true,
                    };
                    match inner.submit(s) {
                        Ok((job, _)) => {
                            c.job = Some(job);
                            c.state = CState::Gating;
                            c.note.clear();
                        }
                        Err(e) => {
                            c.note = format!("the gate was not accepted: {e}");
                            c.retry_at = now + BACKOFF_S;
                        }
                    }
                }
            }
        }
        save(inner, &c);
    })
}

// ---- the words of the command line -------------------------------------------------------------------------

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// the queue: waiting items, the candidate in its gate, green ones to land
    List,
    /// queue a branch's tip (refused: wip commits, code without (#N), reviews not ok, dependencies not landed)
    Add {
        branch: String,
        /// an issue this branch carries besides those its lane and commits name
        #[arg(long = "issue")]
        issues: Vec<u64>,
    },
    /// take a waiting item or a candidate out
    Drop { id: u64 },
    /// push a green candidate to origin/main (a person or the main session)
    Land { id: u64 },
}

pub fn line(c: &Cand) -> String {
    let items: Vec<String> = c.items.iter().map(|i| format!("{}@{}", i.branch, &i.tip[..i.tip.len().min(8)])).collect();
    let state = match c.state {
        CState::Waiting if c.frozen => "preparing",
        CState::Waiting => "waiting",
        CState::Gating => "gating",
        CState::Green => "green",
        CState::Red => "red",
        CState::Landing => "landing",
        CState::Landed => "landed",
    };
    let job = c.job.map(|j| format!(" job {j}")).unwrap_or_default();
    let note = if c.note.is_empty() { String::new() } else { format!("  [{}]", c.note) };
    let dropped: String = c.dropped.iter().map(|(b, r)| format!("\n        out: {b}: {r}")).collect();
    format!("{:>4} {:<9} {}{job}{note}{dropped}", c.id, state, items.join(", "))
}

pub fn list() -> Res<Vec<Cand>> {
    let v = ask("integrate.list", json!({}))?;
    serde_json::from_value(v["candidates"].clone()).map_err(|e| e.to_string())
}

pub fn cli(cmd: Option<Cmd>, json: bool) -> Res<i32> {
    match cmd.unwrap_or(Cmd::List) {
        Cmd::List => {
            let v = list()?;
            if json {
                println!("{}", json!(v));
            } else if v.is_empty() {
                println!("nothing queued");
            } else {
                v.iter().for_each(|c| println!("{}", line(c)));
            }
        }
        Cmd::Add { branch, issues } => {
            let here = gitx::toplevel(Path::new(".")).ok_or("not in a git worktree")?;
            let repo = gitx::main_checkout(&here).unwrap_or(here);
            let range = gitx::range(&repo, &format!("refs/heads/{branch}"))?;
            let c = ask("integrate.add", json!({"repo": repo, "branch": branch, "issues": issues, "range": range}))?;
            let c: Cand = serde_json::from_value(c).map_err(|e| e.to_string())?;
            println!("{}", if json { json!(c).to_string() } else { format!("queued: {}", line(&c)) });
        }
        Cmd::Drop { id } => {
            ask("integrate.drop", json!({"id": id}))?;
            println!("candidate {id} dropped (no branch was touched)");
        }
        Cmd::Land { id } => return landing::land(id, json),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: u64, branch: &str, solo: bool) -> Cand {
        Cand {
            id,
            repo: "/r".into(),
            items: vec![Item { branch: branch.into(), tip: "abcdef123456".into(), issues: vec![], rebased: None }],
            state: CState::Waiting,
            frozen: false,
            solo,
            added: id,
            since: 0,
            base: None,
            head: None,
            job: None,
            dropped: vec![],
            note: String::new(),
            retry_at: 0,
        }
    }

    fn good() -> gitx::Range {
        gitx::Range { tip: "abc".into(), count: 1, ..gitx::Range::default() }
    }

    #[test]
    fn refusals_name_each_reason() {
        let d = std::env::temp_dir().join(format!("orch-int-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(reviews::dir(&d)).unwrap();
        std::fs::write(reviews::dir(&d).join("7-r.md"), "## verdict\npending\n").unwrap();
        let ok = |i: u64, st: LState, dep: Vec<u64>, req: bool| Lane {
            issue: i,
            state: st,
            depends_on: dep,
            review_required: req,
            ..Lane::default()
        };
        assert!(refusals("b", &good(), &[1], &[], &[], &d).is_empty());
        let bad = gitx::Range { wip: vec!["a wip".into()], no_issue: vec!["b fix".into()], count: 0, ..good() };
        assert_eq!(refusals("b", &bad, &[], &[], &[], &d).len(), 3);
        assert!(refusals("b", &good(), &[7], &[], &[], &d)[0].contains("not ok"));
        let lanes = [
            ok(1, LState::Active, vec![2], false),
            ok(2, LState::Active, vec![], false),
            ok(3, LState::Active, vec![], true),
        ];
        assert!(refusals("b", &good(), &[1], &lanes, &[], &d)[0].contains("#2"));
        assert!(refusals("b", &good(), &[3], &lanes, &[], &d)[0].contains("requires a review"));
        let landed = [ok(1, LState::Active, vec![2], false), ok(2, LState::Landed, vec![], false)];
        assert!(refusals("b", &good(), &[1], &landed, &[], &d).is_empty());
        assert!(refusals("b", &good(), &[], &[], &[cand(1, "b", false)], &d)[0].contains("queued already"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_candidate_takes_the_oldest_three_and_a_solo_item_goes_alone() {
        let w: Vec<Cand> = (1..=5).map(|i| cand(i, &format!("b{i}"), false)).collect();
        assert_eq!(pick(&w), vec![1, 2, 3]);
        let mut s = w.clone();
        s[0].solo = true;
        assert_eq!(pick(&s), vec![1]);
        s[0].solo = false;
        s[1].solo = true;
        assert_eq!(pick(&s), vec![1, 3, 4], "a solo item waits for its own turn");
        assert!(pick(&[]).is_empty());
    }

    #[test]
    fn gate_verdicts_follow_the_job_and_only_a_verdict_counts() {
        assert_eq!(gate_of(Some(State::Passed)), Gate::Green);
        assert_eq!(gate_of(Some(State::Failed)), Gate::Red);
        assert_eq!(gate_of(Some(State::Running)), Gate::Wait);
        assert_eq!(gate_of(Some(State::Lost)), Gate::Again);
        assert_eq!(gate_of(None), Gate::Again);
    }

    #[test]
    fn a_red_candidate_splits_into_single_items_in_order() {
        let mut c = cand(4, "a", false);
        c.items.push(cand(5, "b", false).items.remove(0));
        c.state = CState::Red;
        c.frozen = true;
        let s = split(&c, 10, true);
        assert_eq!(
            (s[0].id, s[1].id, s[0].items[0].branch.as_str(), s[1].items[0].branch.as_str()),
            (10, 11, "a", "b")
        );
        assert!(s.iter().all(|x| x.solo && !x.frozen && x.state == CState::Waiting && x.items.len() == 1));
    }

    #[test]
    fn only_a_person_or_main_lands() {
        assert!(may_land(None, Some("lucas"), false).is_ok());
        assert!(may_land(Some("main"), Some("lucas"), false).is_ok());
        assert!(may_land(Some("lucas"), Some("lucas"), false).is_ok());
        assert!(may_land(Some("wt-2"), Some("lucas"), false).is_err());
        assert!(may_land(None, None, true).is_err());
    }
}
