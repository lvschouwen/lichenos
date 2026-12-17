//! What the read-only words print.
use crate::client::{ask, Res};
use crate::model::{Job, State};
use serde_json::{json, Value};

pub fn jobs() -> Res<Vec<(Job, Value)>> {
    let v = ask("jobs", json!({}))?;
    let rows = v.as_array().cloned().unwrap_or_default();
    rows.into_iter().map(|r| serde_json::from_value(r.clone()).map(|j| (j, r)).map_err(|e| e.to_string())).collect()
}

fn secs(s: u64) -> String {
    if s < 120 {
        format!("{s}s")
    } else {
        format!("{}m", s / 60)
    }
}

pub fn job_line(j: &Job, v: &Value) -> String {
    let now = crate::host::now();
    let time = match j.state {
        State::Queued => format!("waits {}", secs(now.saturating_sub(j.queued))),
        s if s.live() => {
            let typ = v["typical_s"].as_u64().map(|t| format!(" of ~{}", secs(t))).unwrap_or_default();
            format!(
                "{}{typ}, {} MB",
                secs(now.saturating_sub(j.started.unwrap_or(now))),
                v["used_mb"].as_u64().unwrap_or(0)
            )
        }
        _ => {
            let e = j.ended.unwrap_or(now);
            format!("{}, {} ago", secs(e.saturating_sub(j.started.unwrap_or(e))), secs(now.saturating_sub(e)))
        }
    };
    let tree = j.tree.file_name().unwrap_or_default().to_string_lossy();
    let why = if j.reason.is_empty() { String::new() } else { format!("  [{}]", j.reason) };
    format!("{:>5} {:<9} {:<26} {tree:<14} {time}{why}", j.id, j.state.word(), j.work.class())
}

/// Open jobs first, then the last `ended` finished ones.
pub fn job_list(ended: usize) -> Res<String> {
    let all = jobs()?;
    let (done, open): (Vec<_>, Vec<_>) = all.iter().partition(|(j, _)| j.state.ended());
    let mut out: Vec<String> = open.iter().map(|(j, v)| job_line(j, v)).collect();
    out.extend(done.iter().rev().take(ended).map(|(j, v)| job_line(j, v)));
    Ok(if out.is_empty() { "no jobs".into() } else { out.join("\n") })
}
