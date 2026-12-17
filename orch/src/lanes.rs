//! Lanes: one record per issue in work (table "lane", key = the issue number). The record holds decisions and claims;
//! git facts (tip, dirty, ahead, unpushed) are read live by the client and never stored.
use crate::client::{ask, Res};
use crate::daemon::Inner;
use crate::proto::Reply;
use crate::{gitx, host};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LState {
    #[default]
    Planned,
    Active,
    Paused,
    Review,
    Ready,
    Landed,
    Blocked,
}

impl LState {
    pub const ALL: [(&'static str, LState); 7] = [
        ("planned", LState::Planned),
        ("active", LState::Active),
        ("paused", LState::Paused),
        ("review", LState::Review),
        ("ready", LState::Ready),
        ("landed", LState::Landed),
        ("blocked", LState::Blocked),
    ];
    pub fn word(self) -> &'static str {
        Self::ALL.iter().find(|(_, s)| *s == self).map_or("?", |(w, _)| w)
    }
    pub fn open(self) -> bool {
        self != LState::Landed
    }
}

/// One acceptance fact: the commit it holds for and a note. Review, gate, hardware and release stay separate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub sha: String,
    pub note: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub gate: Option<Mark>,
    pub hardware: Option<Mark>,
    pub release: Option<Mark>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Lane {
    pub issue: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub state: LState,
    #[serde(default)]
    pub depends_on: Vec<u64>,
    #[serde(default)]
    pub blocked_by: String,
    #[serde(default)]
    pub review_required: bool,
    #[serde(default)]
    pub evidence: Evidence,
    #[serde(default)]
    pub next: String,
    #[serde(default)]
    pub updated: u64,
}

const KEYS: &str =
    "title owner branch worktree base state depends_on blocked_by review_required gate hardware release next";

fn one_line(k: &str, v: &str) -> Result<(), String> {
    if v.chars().any(char::is_control) {
        return Err(format!("{k}: one line, no control characters"));
    }
    Ok(())
}

fn word(k: &str, v: &str, extra: &str) -> Result<(), String> {
    let ok = !v.is_empty()
        && !v.starts_with(['-', '.'])
        && !v.contains("..")
        && v.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c) || extra.contains(c));
    ok.then_some(()).ok_or(format!("{k}: {v:?} is not a plain name"))
}

fn mark(v: &str) -> Result<Option<Mark>, String> {
    if v == "-" {
        return Ok(None);
    }
    let (sha, note) = v.split_once(':').unwrap_or((v, ""));
    if !(7..=40).contains(&sha.len()) || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("{sha:?} is not a commit (7 to 40 hex digits; evidence is SHA[:note], - clears)"));
    }
    Ok(Some(Mark { sha: sha.to_lowercase(), note: note.trim().into() }))
}

/// Set one key, validated. `others` are the other lanes, for the exclusive claims.
pub fn set_key(l: &mut Lane, k: &str, v: &str, others: &[Lane]) -> Result<(), String> {
    one_line(k, v)?;
    let held = |pick: &dyn Fn(&Lane) -> bool, what: &str| -> Result<(), String> {
        match others.iter().find(|o| o.issue != l.issue && o.state.open() && pick(o)) {
            Some(o) => Err(format!("{what} is held by lane #{} ({})", o.issue, o.title)),
            None => Ok(()),
        }
    };
    match k {
        "title" => l.title = v.into(),
        "owner" => {
            if !v.is_empty() {
                word(k, v, "")?;
                // main directs several lanes at once; an agent has one
                if v != "main" {
                    held(&|o| o.owner == v, &format!("owner {v}"))?;
                }
            }
            l.owner = v.into();
        }
        "branch" => {
            if !v.is_empty() {
                word(k, v, "/")?;
            }
            l.branch = v.into();
        }
        "worktree" => {
            if v.is_empty() || v == "-" {
                l.worktree = None;
            } else {
                if !Path::new(v).is_absolute() {
                    return Err(format!("worktree: {v:?} is not an absolute path"));
                }
                let v = v.trim_end_matches('/');
                held(&|o| o.worktree.as_deref() == Some(v), &format!("worktree {v}"))?;
                l.worktree = Some(v.into());
            }
        }
        "base" => {
            if !v.is_empty() {
                word(k, v, "/")?;
            }
            l.base = v.into();
        }
        "state" => {
            l.state = LState::ALL
                .iter()
                .find(|(w, _)| *w == v)
                .map(|(_, s)| *s)
                .ok_or_else(|| format!("state: {v:?} is none of {}", LState::ALL.map(|(w, _)| w).join(", ")))?
        }
        "depends_on" => {
            let mut d = vec![];
            for p in v.split(',').map(str::trim).filter(|p| !p.is_empty() && *p != "-") {
                d.push(
                    p.trim_start_matches('#')
                        .parse::<u64>()
                        .map_err(|_| format!("depends_on: {p:?} is no issue number"))?,
                );
            }
            if d.contains(&l.issue) {
                return Err("depends_on: a lane cannot wait for itself".into());
            }
            l.depends_on = d;
        }
        "blocked_by" => l.blocked_by = v.into(),
        "review_required" => {
            l.review_required = match v {
                "true" | "yes" | "1" => true,
                "false" | "no" | "0" => false,
                _ => return Err(format!("review_required: {v:?} is true or false")),
            }
        }
        "gate" => l.evidence.gate = mark(v)?,
        "hardware" => l.evidence.hardware = mark(v)?,
        "release" => l.evidence.release = mark(v)?,
        "next" => l.next = v.into(),
        _ => return Err(format!("unknown key {k:?} (keys: {KEYS})")),
    }
    Ok(())
}

/// `key=value` words to pairs; the value may be empty and may hold '='.
pub fn pairs(words: &[String]) -> Result<Vec<(String, String)>, String> {
    words
        .iter()
        .map(|w| w.split_once('=').map(|(k, v)| (k.into(), v.into())).ok_or(format!("{w:?} is not key=value")))
        .collect()
}

pub fn all(inner: &Inner) -> Vec<Lane> {
    let mut v: Vec<Lane> = inner.store.all("lane").unwrap_or_default();
    v.sort_by_key(|l| l.issue);
    v
}

pub fn get(inner: &Inner, issue: u64) -> Option<Lane> {
    inner.store.get("lane", &key(issue)).ok().flatten()
}

pub fn key(issue: u64) -> String {
    format!("{issue:08}")
}

pub fn save(inner: &mut Inner, l: &Lane) -> Result<(), String> {
    inner.store.put("lane", &key(l.issue), l).map_err(|e| e.to_string())
}

/// Unit-testable core of `lane.set`: the new record, nothing stored.
pub fn updated(
    old: Option<Lane>,
    issue: u64,
    kv: &[(String, String)],
    others: &[Lane],
    now: u64,
) -> Result<Lane, String> {
    let mut l = old.unwrap_or(Lane { issue, ..Lane::default() });
    for (k, v) in kv {
        set_key(&mut l, k, v, others)?;
    }
    l.updated = now;
    Ok(l)
}

pub fn answer(inner: &mut Inner, op: &str, arg: &Value) -> Option<Reply> {
    let issue = arg["issue"].as_u64().unwrap_or(0);
    Some(match op {
        "lane.list" => Reply::ok(json!(all(inner))),
        "lane.show" => get(inner, issue).map_or(Reply::err(format!("no lane #{issue}")), |l| Reply::ok(json!(l))),
        "lane.drop" => match get(inner, issue) {
            None => Reply::err(format!("no lane #{issue}")),
            Some(_) => match inner.store.delete("lane", &key(issue)) {
                Ok(()) => Reply::ok(json!({"issue": issue})),
                Err(e) => Reply::err(e.to_string()),
            },
        },
        "lane.set" => {
            if issue == 0 {
                return Some(Reply::err("an issue number is needed"));
            }
            let kv: Vec<(String, String)> = serde_json::from_value(arg["kv"].clone()).unwrap_or_default();
            let others = all(inner);
            match updated(get(inner, issue), issue, &kv, &others, host::now()) {
                Err(e) => Reply::err(e),
                Ok(l) => match save(inner, &l) {
                    Ok(()) => Reply::ok(json!(l)),
                    Err(e) => Reply::err(e),
                },
            }
        }
        _ => return None,
    })
}

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// every lane with its live git facts
    List,
    /// create or change a lane: KEY=VALUE words (keys: title owner branch worktree base state depends_on blocked_by
    /// review_required gate hardware release next; evidence is SHA[:note], - clears)
    Set { issue: u64, words: Vec<String> },
    /// one lane in full
    Show { issue: u64 },
    /// forget a lane's record (the branch and worktree stay)
    Drop { issue: u64 },
}

/// A lane with what git says now.
pub struct Row {
    pub lane: Lane,
    pub facts: Option<gitx::Facts>,
}

pub fn rows(repo: Option<&Path>, lanes: Vec<Lane>) -> Vec<Row> {
    let wts = repo.map(gitx::worktrees).unwrap_or_default();
    lanes
        .into_iter()
        .map(|lane| {
            let facts = repo.filter(|_| !lane.branch.is_empty()).and_then(|r| {
                let tree = wts.iter().find(|w| w.branch.as_deref() == Some(&lane.branch)).map(|w| w.path.as_path());
                gitx::facts(r, &format!("refs/heads/{}", lane.branch), tree)
            });
            Row { lane, facts }
        })
        .collect()
}

pub fn line(r: &Row) -> String {
    let l = &r.lane;
    let g = r.facts.as_ref().map_or("no branch".to_string(), |f| {
        let mut s = format!("{} +{}", &f.tip[..f.tip.len().min(8)], f.ahead);
        if f.unpushed > 0 {
            s += &format!(" unpushed {}", f.unpushed);
        }
        if f.dirty + f.untracked > 0 {
            s += &format!(" dirty {}+{}", f.dirty, f.untracked);
        }
        s
    });
    let blocked = if l.blocked_by.is_empty() { String::new() } else { format!(" [blocked: {}]", l.blocked_by) };
    format!("#{:<5} {:<8} {:<10} {:<24} {g}{blocked}  -> {}", l.issue, l.state.word(), l.owner, l.branch, l.next)
}

fn detail(r: &Row) -> String {
    let l = &r.lane;
    let m = |x: &Option<Mark>| x.as_ref().map_or("-".into(), |m| format!("{} {}", m.sha, m.note));
    let wt = l.worktree.clone().unwrap_or_else(|| "-".into());
    let dep = l.depends_on.iter().map(|d| format!("#{d}")).collect::<Vec<_>>().join(" ");
    format!(
        "{}\n  title {}\n  worktree {wt}  base {}\n  depends_on {dep}\n  review_required {}\n  gate {}\n  hardware {}\n  release {}",
        line(r),
        l.title,
        l.base,
        l.review_required,
        m(&l.evidence.gate),
        m(&l.evidence.hardware),
        m(&l.evidence.release)
    )
}

fn live(v: Value) -> Res<Vec<Lane>> {
    serde_json::from_value(v).map_err(|e| e.to_string())
}

pub fn cli(cmd: Option<Cmd>, json: bool) -> Res<i32> {
    let repo = gitx::toplevel(Path::new("."));
    let out = |rows: &[Row], full: bool| {
        if json {
            let v: Vec<Value> = rows.iter().map(|r| json!({"lane": r.lane, "git": r.facts})).collect();
            println!("{}", json!(v));
        } else if rows.is_empty() {
            println!("no lanes");
        } else {
            rows.iter().for_each(|r| println!("{}", if full { detail(r) } else { line(r) }));
        }
    };
    match cmd.unwrap_or(Cmd::List) {
        Cmd::List => out(&rows(repo.as_deref(), live(ask("lane.list", json!({}))?)?), false),
        Cmd::Show { issue } => {
            let l: Lane =
                serde_json::from_value(ask("lane.show", json!({"issue": issue}))?).map_err(|e| e.to_string())?;
            out(&rows(repo.as_deref(), vec![l]), true);
        }
        Cmd::Set { issue, words } => {
            let kv = pairs(&words)?;
            let l: Lane = serde_json::from_value(ask("lane.set", json!({"issue": issue, "kv": kv}))?)
                .map_err(|e| e.to_string())?;
            out(&rows(repo.as_deref(), vec![l]), true);
        }
        Cmd::Drop { issue } => {
            ask("lane.drop", json!({"issue": issue}))?;
            if !json {
                println!("lane #{issue} forgotten (branch and worktree untouched)");
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(issue: u64, owner: &str, wt: Option<&str>, st: LState) -> Lane {
        Lane {
            issue,
            title: format!("t{issue}"),
            owner: owner.into(),
            worktree: wt.map(Into::into),
            state: st,
            ..Lane::default()
        }
    }
    fn kv(s: &[(&str, &str)]) -> Vec<(String, String)> {
        s.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn keys_are_validated() {
        let set = |k: &str, v: &str| set_key(&mut Lane::default(), k, v, &[]);
        assert!(set("state", "ready").is_ok() && set("state", "done").is_err());
        assert!(set("branch", "feat/900-x").is_ok() && set("branch", "-x").is_err() && set("branch", "a b").is_err());
        assert!(set("worktree", "/w/a").is_ok() && set("worktree", "rel").is_err());
        assert!(set("depends_on", "1, #2").is_ok() && set("depends_on", "x").is_err());
        assert!(set("gate", "abcdef1:green on 1").is_ok() && set("gate", "xyz").is_err() && set("gate", "-").is_ok());
        assert!(set("review_required", "maybe").is_err() && set("nope", "1").is_err() && set("next", "a\nb").is_err());
    }

    #[test]
    fn an_owner_or_worktree_another_open_lane_holds_is_refused_and_names_it() {
        let others = [lane(5, "alice", Some("/w/a"), LState::Active), lane(6, "bob", Some("/w/b"), LState::Landed)];
        let mut l = lane(7, "", None, LState::Planned);
        let e = set_key(&mut l, "owner", "alice", &others).unwrap_err();
        assert!(e.contains("#5"), "{e}");
        assert!(set_key(&mut l, "worktree", "/w/a/", &others).unwrap_err().contains("#5"));
        assert!(set_key(&mut l, "owner", "bob", &others).is_ok(), "a landed lane holds nothing");
        assert!(set_key(&mut l, "worktree", "/w/b", &others).is_ok());
        // a lane keeps its own claim when set again
        let mine = lane(5, "alice", Some("/w/a"), LState::Active);
        assert!(set_key(&mut mine.clone(), "owner", "alice", &[mine]).is_ok());
    }

    #[test]
    fn a_failed_set_changes_nothing_and_a_good_one_stamps_the_time() {
        let old = lane(3, "x", None, LState::Active);
        assert!(updated(Some(old.clone()), 3, &kv(&[("state", "ready"), ("bogus", "1")]), &[], 9).is_err());
        let l = updated(Some(old), 3, &kv(&[("state", "ready"), ("next", "land it")]), &[], 9).unwrap();
        assert_eq!((l.state, l.updated, l.owner.as_str()), (LState::Ready, 9, "x"));
        assert!(pairs(&["a=b=c".into()]).unwrap()[0].1 == "b=c" && pairs(&["abc".into()]).is_err());
    }
}
