//! What a job is: the typed work it does, what it needs and what became of it.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The separate cargo workspaces with a `check.sh` of their own.
pub const WORKSPACES: [&str; 6] = ["boot", "c6", "sdk", "coreapps", "bench", "orch"];
const CARGO_WORDS: [&str; 5] = ["test", "check", "clippy", "build", "fmt"];

/// The work a job may do. Typed on purpose: the daemon runs the tree's own entry points and cargo, never a command line
/// a client made up, so it is no way around the guards that judge an agent's shell commands.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Work {
    /// `./build.sh <args>`
    Build { args: Vec<String> },
    /// `./check.sh <args>`; no arguments is the full gate
    Check { args: Vec<String> },
    /// `./<ws>/check.sh`
    Sub { ws: String },
    /// `cargo <test|check|clippy|build|fmt> <args>` in the root (ws ".") or one workspace
    Cargo { ws: String, args: Vec<String> },
}

impl Work {
    pub fn validate(&self) -> Result<(), String> {
        let args = match self {
            Work::Build { args } | Work::Check { args } => args,
            Work::Sub { ws } => return known_ws(ws),
            Work::Cargo { ws, args } => {
                if ws != "." {
                    known_ws(ws)?;
                }
                match args.first() {
                    Some(w) if CARGO_WORDS.contains(&w.as_str()) => {}
                    _ => return Err(format!("cargo runs only {}", CARGO_WORDS.join(", "))),
                }
                if args.iter().any(|a| a == "--config" || a.starts_with("--config=")) {
                    return Err("cargo --config is not accepted".into());
                }
                args
            }
        };
        match args.iter().find(|a| !plain(a)) {
            Some(a) => Err(format!("argument {a:?} has characters a job does not accept")),
            None => Ok(()),
        }
    }

    pub fn command(&self) -> Vec<String> {
        let with = |head: &str, args: &[String]| {
            let mut v = vec![head.to_string()];
            v.extend_from_slice(args);
            v
        };
        match self {
            Work::Build { args } => with("./build.sh", args),
            Work::Check { args } => with("./check.sh", args),
            Work::Sub { .. } => vec!["./check.sh".into()],
            Work::Cargo { args, .. } => with("cargo", args),
        }
    }

    /// The directory below the tree the command runs in.
    pub fn dir(&self) -> &str {
        match self {
            Work::Sub { ws } | Work::Cargo { ws, .. } => ws,
            _ => ".",
        }
    }

    pub fn is_full_gate(&self) -> bool {
        matches!(self, Work::Check { args } if args.is_empty())
    }

    /// The group whose measured cost predicts this job's.
    pub fn class(&self) -> String {
        match self {
            Work::Build { args } => format!("build {}", args.join(" ")),
            Work::Check { .. } if self.is_full_gate() => "check full".into(),
            Work::Check { .. } => "check affected".into(),
            Work::Sub { ws } => format!("sub {ws}"),
            Work::Cargo { ws, args } => format!("cargo {} {ws}", args[0]),
        }
    }

    /// The output directories the job writes without a lock of its own. Two jobs that share one never run together.
    /// A plain cargo command claims nothing: cargo locks its target directory itself.
    pub fn writes(&self, tree: &Path) -> Vec<PathBuf> {
        match self {
            Work::Build { .. } => vec![tree.join("target")],
            Work::Check { .. } => std::iter::once(tree.join("target"))
                .chain(WORKSPACES.iter().map(|w| tree.join(w).join("target")))
                .collect(),
            Work::Sub { ws } => vec![tree.join(ws).join("target")],
            Work::Cargo { .. } => vec![],
        }
    }

    /// True when all that matters of a run is its verdict, so a run in another tree with the same content will do.
    /// A build leaves files its caller wants; `cargo build` and `fmt` change the tree or the target.
    pub fn verdict_only(&self) -> bool {
        match self {
            Work::Check { .. } | Work::Sub { .. } => true,
            Work::Build { .. } => false,
            Work::Cargo { args, .. } => matches!(args[0].as_str(), "test" | "clippy" | "check"),
        }
    }

    pub fn light(&self) -> bool {
        matches!(self, Work::Cargo { .. })
    }

    /// 0 runs first. A gate is long and nobody edits against it, so it yields to the builds someone waits for.
    pub fn priority(&self) -> u8 {
        match self {
            Work::Cargo { .. } => 0,
            Work::Build { .. } | Work::Sub { .. } => 1,
            Work::Check { .. } if self.is_full_gate() => 3,
            Work::Check { .. } => 2,
        }
    }

    /// The reservation before anything was measured.
    pub fn default_need(&self) -> Need {
        match self {
            Work::Build { .. } => Need { mem_mb: 3000, cpus: 2, tmp_mb: 100, disk_mb: 2000 },
            Work::Check { .. } if self.is_full_gate() => Need { mem_mb: 6000, cpus: 4, tmp_mb: 1000, disk_mb: 8000 },
            Work::Check { .. } => Need { mem_mb: 5000, cpus: 4, tmp_mb: 500, disk_mb: 3000 },
            Work::Sub { .. } => Need { mem_mb: 4000, cpus: 3, tmp_mb: 500, disk_mb: 2000 },
            Work::Cargo { .. } => Need { mem_mb: 2500, cpus: 2, tmp_mb: 200, disk_mb: 1000 },
        }
    }
}

fn known_ws(ws: &str) -> Result<(), String> {
    if WORKSPACES.contains(&ws) {
        Ok(())
    } else {
        Err(format!("unknown workspace {ws:?} ({})", WORKSPACES.join(", ")))
    }
}

/// Letters, digits and the punctuation cargo and the scripts use. No shell runs the command, so this is about typos and
/// control characters in records, not about quoting.
fn plain(a: &str) -> bool {
    !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "_.,:=/+-@ ".contains(c))
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    pub mem_mb: u64,
    pub cpus: u32,
    pub tmp_mb: u64,
    pub disk_mb: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    /// cancel was asked; the unit still has processes
    Stopping,
    Passed,
    Failed,
    Cancelled,
    /// ended without a result: killed, out of memory, reboot
    Lost,
}

impl State {
    pub fn ended(self) -> bool {
        matches!(self, State::Passed | State::Failed | State::Cancelled | State::Lost)
    }
    pub fn live(self) -> bool {
        matches!(self, State::Running | State::Stopping)
    }
    pub fn word(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Passed => "passed",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Lost => "lost",
        }
    }
}

/// What the shim writes just before it exits (`jobs/<id>/result.json`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub exit: i32,
    pub ended: u64,
    /// highest sampled anonymous plus shared memory of the whole unit (page cache left out: it is reclaimable)
    pub peak_mb: u64,
    pub cpu_s: u64,
    /// content key when the command started and when it ended; equal and present = the run vouches for that content
    pub key_start: Option<String>,
    pub key_end: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub work: Work,
    pub tree: PathBuf,
    pub owner: String,
    /// the variables the command gets on top of the fixed base (see content::job_env)
    pub env: Vec<(String, String)>,
    /// content key at submission; None = cannot be named, so never shared and never reused
    pub key: Option<String>,
    pub state: State,
    pub need: Need,
    pub queued: u64,
    #[serde(default)]
    pub started: Option<u64>,
    #[serde(default)]
    pub ended: Option<u64>,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub cgroup: String,
    /// `-j` for cargo: the job's share of the host at its start, at least its reservation
    #[serde(default)]
    pub parallel: u32,
    #[serde(default)]
    pub boot: String,
    /// why it waits, or why it ended the way it did
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub outcome: Option<Outcome>,
    /// run on when nobody watches any more, also while it is still queued
    #[serde(default)]
    pub detached: bool,
}

impl Job {
    /// The exit status a client of this job returns.
    pub fn exit_code(&self) -> i32 {
        match (self.state, &self.outcome) {
            (State::Passed, _) => 0,
            (State::Failed, Some(o)) => o.exit.max(1),
            (State::Cancelled, _) => 130,
            _ => 70,
        }
    }
    /// The content this run proved green, if any.
    pub fn vouches_for(&self) -> Option<&str> {
        let o = self.outcome.as_ref()?;
        (self.state == State::Passed && o.key_start.is_some() && o.key_start == o.key_end)
            .then_some(o.key_start.as_deref())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn only_known_work_is_accepted() {
        assert!(Work::Build { args: s(&["esp32p4", "prod"]) }.validate().is_ok());
        assert!(Work::Cargo { ws: ".".into(), args: s(&["test", "-p", "lichen-kcore"]) }.validate().is_ok());
        assert!(Work::Cargo { ws: ".".into(), args: s(&["run"]) }.validate().is_err());
        assert!(Work::Cargo { ws: ".".into(), args: vec![] }.validate().is_err());
        assert!(Work::Cargo { ws: ".".into(), args: s(&["build", "--config", "x"]) }.validate().is_err());
        assert!(Work::Sub { ws: "../x".into() }.validate().is_err());
        assert!(Work::Build { args: s(&["esp32p4;ssh"]) }.validate().is_err());
        assert!(Work::Build { args: s(&["a\nb"]) }.validate().is_err());
    }

    #[test]
    fn a_check_writes_every_workspace_and_a_cargo_command_claims_nothing() {
        let t = Path::new("/t");
        let w = Work::Check { args: vec![] }.writes(t);
        assert!(w.contains(&"/t/target".into()) && w.contains(&"/t/c6/target".into()));
        assert!(Work::Cargo { ws: ".".into(), args: s(&["test"]) }.writes(t).is_empty());
    }
}
