use clap::{Parser, Subcommand};
use lichen_orch::client::{self, Opts, Res};
use lichen_orch::{bench, daemon, exec, host, integrate, lanes, model::Work, report, view};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "lichen-orch",
    about = "Lichen host-side coordinator (docs/orchestration.md)",
    disable_help_subcommand = true
)]
struct Cli {
    /// print one JSON document instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    word: Word,
}

#[derive(Subcommand)]
enum Word {
    /// submit work, follow it and exit with its status
    Run {
        /// the worktree (default: the one around the current directory)
        #[arg(long)]
        tree: Option<PathBuf>,
        /// run even when this exact content is already green
        #[arg(long)]
        fresh: bool,
        /// do not wait; `wait <id>` follows it later
        #[arg(long)]
        detach: bool,
        #[command(subcommand)]
        work: RunWork,
    },
    /// follow a job to its end and exit with its status
    Wait { id: u64 },
    /// open jobs and the last finished ones
    Jobs {
        #[arg(short = 'n', default_value_t = 15)]
        ended: usize,
    },
    /// only what waits, with the reason
    Queue,
    /// a job's log
    Logs {
        id: u64,
        /// only the last N lines
        #[arg(short = 'n')]
        tail: Option<usize>,
    },
    /// end a job and everything it started
    Cancel { id: u64 },
    #[command(flatten)]
    Report(report::Cmd),
    /// tasks and who works on them (an issue, its branch, worktree, reviews, blockers)
    Lanes {
        #[command(subcommand)]
        cmd: Option<lanes::Cmd>,
    },
    /// the queue of changes on their way to main
    Integrate {
        #[command(subcommand)]
        cmd: Option<integrate::Cmd>,
    },
    /// the badge: lease, requested tests, what it runs, results
    Bench {
        #[command(subcommand)]
        cmd: Option<bench::Cmd>,
    },
    /// stop the daemon; running jobs go on and the next call starts it again
    Quit,
    #[command(hide = true)]
    Daemon,
    #[command(hide = true)]
    Exec { id: u64 },
}

#[derive(Subcommand)]
enum RunWork {
    /// ./build.sh ARGS
    Build {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// ./check.sh ARGS (none: the full gate)
    Check {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// ./WS/check.sh
    Sub { ws: String },
    /// cargo ARGS
    Cargo {
        /// the workspace directory
        #[arg(long, default_value = ".")]
        ws: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn text_or_json(json: bool, v: &serde_json::Value, text: impl FnOnce() -> String) {
    if json {
        println!("{v}");
    } else {
        println!("{}", text());
    }
}

fn go(cli: Cli) -> Res<i32> {
    let dir = client::orch_dir();
    match cli.word {
        Word::Daemon => daemon::serve(&dir).map(|()| 0).map_err(|e| e.to_string()),
        Word::Exec { id } => exec::exec(&dir, id).map_err(|e| e.to_string()),
        Word::Run { tree, fresh, detach, work } => {
            if host::inside_job(&daemon::unit_prefix(&dir)) {
                return Err("already inside a managed job: call the command itself".into());
            }
            let work = match work {
                RunWork::Build { args } => Work::Build { args },
                // two spellings of the full gate, one piece of work
                RunWork::Check { args } if args == ["--full"] => Work::Check { args: vec![] },
                RunWork::Check { args } => Work::Check { args },
                RunWork::Sub { ws } => Work::Sub { ws },
                RunWork::Cargo { ws, args } => Work::Cargo { ws, args },
            };
            let fresh = fresh || std::env::var_os("LICHEN_CHECK_FORCE").is_some_and(|v| !v.is_empty());
            client::run(work, &Opts { tree: tree.unwrap_or_else(|| ".".into()), fresh, detach, json: cli.json })
        }
        Word::Wait { id } => {
            let j = client::follow(id, !cli.json)?;
            if cli.json {
                println!("{}", json!(j));
            }
            Ok(j.exit_code())
        }
        Word::Jobs { ended } => {
            if cli.json {
                println!("{}", client::ask("jobs", json!({}))?);
            } else {
                println!("{}", view::job_list(ended)?);
            }
            Ok(0)
        }
        Word::Queue => {
            let q: Vec<_> =
                view::jobs()?.into_iter().filter(|(j, _)| j.state == lichen_orch::model::State::Queued).collect();
            text_or_json(cli.json, &q.iter().map(|(_, v)| v.clone()).collect(), || {
                let l: Vec<_> = q.iter().map(|(j, v)| view::job_line(j, v)).collect();
                if l.is_empty() {
                    "nothing waits".into()
                } else {
                    l.join("\n")
                }
            });
            Ok(0)
        }
        Word::Logs { id, tail } => {
            let p = exec::job_dir(&dir, id).join("log");
            let t = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let t = String::from_utf8_lossy(&t);
            let skip = tail.map_or(0, |n| t.lines().count().saturating_sub(n));
            t.lines().skip(skip).for_each(|l| println!("{l}"));
            Ok(0)
        }
        Word::Cancel { id } => {
            let v = client::ask("cancel", json!({"id": id, "who": client::owner()}))?;
            text_or_json(cli.json, &v, || format!("job {id}: {}", v["state"].as_str().unwrap_or("?")));
            Ok(0)
        }
        Word::Report(cmd) => report::cli(cmd, cli.json),
        Word::Lanes { cmd } => lanes::cli(cmd, cli.json),
        Word::Integrate { cmd } => integrate::cli(cmd, cli.json),
        Word::Bench { cmd } => bench::cli(cmd, cli.json),
        Word::Quit => client::ask("quit", json!({})).map(|_| 0),
    }
}

fn main() -> ExitCode {
    // a reader that left (`| head`) ends the program, not a panic
    match go(Cli::parse()) {
        Ok(c) => ExitCode::from(c.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("lichen-orch: {e}");
            ExitCode::from(2)
        }
    }
}
