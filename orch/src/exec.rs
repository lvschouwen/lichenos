//! The shim: the main process of a job's unit. It names the content, runs the command, measures the unit and leaves
//! `result.json`, written whole before it exits. Killed before that, it leaves nothing, and nothing is never green.
use crate::content;
use crate::daemon;
use crate::host;
use crate::model::{Job, Outcome};
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Write a file so that a reader sees all of it or none, also after a crash.
pub fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(&tmp, path)
}

pub fn job_dir(dir: &Path, id: u64) -> std::path::PathBuf {
    dir.join("jobs").join(id.to_string())
}

/// The job's private TMPDIR. The daemon removes it once the unit is empty, so a killed job leaves none behind.
pub fn tmp_dir(unit: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(unit)
}

pub fn exec(dir: &Path, id: u64) -> io::Result<i32> {
    let jd = job_dir(dir, id);
    let job: Job = serde_json::from_str(&std::fs::read_to_string(jd.join("spec.json"))?)?;
    let tmp = tmp_dir(&job.unit);
    std::fs::create_dir_all(&tmp)?;
    let cg = host::cgroup_of("self").unwrap_or_default();
    let peak = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = std::thread::spawn({
        let (cg, peak, done) = (cg.clone(), peak.clone(), done.clone());
        move || {
            while !done.load(Ordering::Relaxed) {
                peak.fetch_max(host::cgroup_mem_mb(&cg), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    });
    let key_start = content::key(&job.tree, &job.work, &job.env);
    let argv = job.work.command();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(job.tree.join(job.work.dir()))
        .env_clear()
        .envs(job.env.iter().cloned())
        .env("TMPDIR", &tmp)
        .env("TERM", "dumb")
        .env("CARGO_BUILD_JOBS", job.parallel.max(1).to_string())
        // a tree from before #900 still takes the old host lock in its scripts: give it one of its own
        .env("LICHEN_LOCK_DIR", &jd);
    if let (false, Some(d)) = (daemon::is_default(dir), dir.parent()) {
        // a client inside a job of a test instance must reach that instance, never the real one
        cmd.env("LICHEN_ORCH_DIR", d);
    }
    let exit = match cmd.status() {
        Ok(s) => s.code().unwrap_or(128 + std::os::unix::process::ExitStatusExt::signal(&s).unwrap_or(0)),
        Err(e) => {
            println!("lichen-orch: cannot run {argv:?}: {e}");
            127
        }
    };
    let key_end = if exit == 0 { content::key(&job.tree, &job.work, &job.env) } else { None };
    done.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let o = Outcome {
        exit,
        ended: host::now(),
        peak_mb: peak.load(Ordering::Relaxed),
        cpu_s: host::cgroup_cpu_s(&cg),
        key_start,
        key_end,
    };
    write_whole(&jd.join("result.json"), &serde_json::to_string(&o)?)?;
    Ok(exit)
}
