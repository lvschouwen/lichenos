//! The bench lock (#661): every badge-touching run holds `~/badge-logs/bench.lock` and `v3-load-ram.lock`.
//!
//! The existing convention (v2 main session, `tools/v3-load-ram.sh`): `bench.lock` EXISTING means main holds the bench,
//! and the agents' wrapper refuses while it does. lichen-bench keeps that meaning and adds a kernel flock:
//! - no `bench.lock`: create it (O_EXCL), flock it, check the path still names the file it locked, and remove it on
//!   exit (only if it is still that file), so `v3-load-ram.sh` refuses for exactly as long as the run lasts;
//! - an existing `bench.lock`: refused, unless the caller says it is main and made the file (`--i-hold-bench`); then
//!   it is flocked (a second lichen-bench under the same lock is refused) and left in place;
//! - `v3-load-ram.lock` is flocked too, so a load-ram run that started before main took the bench finishes first;
//! - a `bench.lock` lichen-bench made carries [`MARKER`]: when one is found with its flock free, the run that made it
//!   died without cleaning up (Ctrl-C, a lost terminal: Drop does not run on a signal) and it is taken over. Until the
//!   next lichen-bench run such a stale file keeps `v3-load-ram.sh` refusing, which errs on the safe side;
//! - `bench.run` says which command has the bench and since when, so that the refusal of the next run tells real work
//!   from a leftover (#971). A file of its own, because the content of `bench.lock` may be somebody's claim.
//!
//! The locks are local: lichen-bench runs where `tools/v3-load-ram.sh` runs, not on the flash host.
#[cfg(test)]
use crate::error::BenchError;
use crate::error::{refused, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const BENCH_LOCK: &str = "bench.lock";
pub const LOAD_RAM_LOCK: &str = "v3-load-ram.lock";
/// The record of the run that has the bench: `<command>, process <id>`, written at its start.
pub const RUN_INFO: &str = "bench.run";
/// The first bytes of a bench.lock lichen-bench created (main's own is empty or says something else).
pub const MARKER: &str = "lichen-bench ";

#[derive(Debug)]
pub struct BenchGuard {
    _bench: File,
    _load_ram: File,
    created: Option<Created>,
    run: PathBuf,
}

/// A bench.lock this run made (or took over): its path, device and inode, so Drop removes only that file.
type Created = (PathBuf, u64, u64);

pub fn default_dir() -> PathBuf {
    crate::port::home().join("badge-logs")
}

fn same_file(f: &File, path: &Path) -> Option<(u64, u64)> {
    let a = f.metadata().ok()?;
    let b = std::fs::metadata(path).ok()?;
    (a.dev() == b.dev() && a.ino() == b.ino()).then_some((a.dev(), a.ino()))
}

/// Take the kernel's lock on `f`, a file in `dir`, or say which run has it.
fn try_flock(f: &File, what: &str, dir: &Path) -> Result<()> {
    match f.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => {
            refused(format!("{what} is held by another run ({})", holder(dir).as_deref().unwrap_or("no record of it")))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(crate::error::io(what, e)),
    }
}

/// The run that has the bench by its own record, with the time since its start. None for a record whose process is
/// gone: that run was killed, and something else has the lock.
fn holder(dir: &Path) -> Option<String> {
    let path = dir.join(RUN_INFO);
    let text = std::fs::read_to_string(&path).ok()?;
    let (command, id) = text.trim_end().split_once(", process ")?;
    let id: u32 = id.parse().ok()?;
    if !Path::new("/proc").join(id.to_string()).exists() {
        return None;
    }
    let secs = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?.as_secs();
    Some(format!("lichen-bench {command}, process {id}, for {} min {} s", secs / 60, secs % 60))
}

fn create(bench_path: &Path, dir: &Path) -> Result<(File, Option<Created>)> {
    let mut f = match OpenOptions::new().write(true).create_new(true).open(bench_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return refused("bench.lock appeared while taking it: another run");
        }
        Err(e) => return Err(crate::error::io("bench.lock", e)),
    };
    let marked = try_flock(&f, "bench.lock", dir).and_then(|()| {
        use std::io::Write;
        writeln!(f, "{MARKER}{}", std::process::id()).map_err(|e| crate::error::io("bench.lock", e))
    });
    match (marked, same_file(&f, bench_path)) {
        (Ok(()), Some((dev, ino))) => Ok((f, Some((bench_path.to_path_buf(), dev, ino)))),
        (Err(e), _) => {
            let _ = std::fs::remove_file(bench_path);
            Err(e)
        }
        (Ok(()), None) => refused("bench.lock was replaced while taking it"),
    }
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The claim that `tools/agent-bench.sh` writes into `bench.lock` (`agent <issue> <end, epoch seconds>`), in words (#728).
/// The way past it is that script, so the words do not name `--i-hold-bench`, which would run right over the agent.
fn agents_claim(text: &str, now: u64) -> Option<String> {
    let mut words = text.strip_prefix("agent ")?.split_whitespace();
    let (issue, end) = (words.next()?, words.next()?.parse::<u64>().ok()?);
    Some(match end.saturating_sub(now) {
        0 => format!(
            "the claim of agent #{issue} has run out but still stands: tools/agent-bench.sh claim takes it over"
        ),
        left => format!(
            "agent #{issue} holds the badge for another {} min (tools/agent-bench.sh status)",
            left.div_ceil(60)
        ),
    })
}

/// An existing bench.lock: main's (refused unless `i_hold_bench`), or a stale one of ours (taken over).
fn existing(bench_path: &Path, dir: &Path, i_hold_bench: bool) -> Result<(File, Option<Created>)> {
    let text = std::fs::read_to_string(bench_path).unwrap_or_default();
    let ours = text.starts_with(MARKER);
    if !ours && !i_hold_bench {
        return refused(agents_claim(&text, epoch_secs()).unwrap_or_else(|| {
            format!(
                "main holds the bench ({} exists); if you are main and created it, add --i-hold-bench",
                bench_path.display()
            )
        }));
    }
    let f = File::open(bench_path).map_err(|e| crate::error::io("bench.lock", e))?;
    try_flock(&f, "bench.lock", dir)?;
    if !ours || i_hold_bench {
        // main says the file is its claim (it may have touched a stale one): never remove it
        return Ok((f, None));
    }
    eprintln!("lichen-bench: taking over a stale bench.lock ({})", text.trim());
    let Some((dev, ino)) = same_file(&f, bench_path) else {
        return refused("bench.lock was replaced while taking it");
    };
    Ok((f, Some((bench_path.to_path_buf(), dev, ino))))
}

/// Take the bench. `i_hold_bench`: main created `bench.lock` itself and runs this under it.
pub fn acquire(dir: &Path, i_hold_bench: bool) -> Result<BenchGuard> {
    std::fs::create_dir_all(dir).map_err(|e| crate::error::io("badge-logs", e))?;
    let bench_path = dir.join(BENCH_LOCK);
    let (bench, created) =
        if bench_path.exists() { existing(&bench_path, dir, i_hold_bench)? } else { create(&bench_path, dir)? };
    // From here the guard exists, so an early return below still removes a bench.lock this run created.
    let load_ram = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOAD_RAM_LOCK))
        .map_err(|e| crate::error::io("v3-load-ram.lock", e));
    let guard_cleanup = |created: Option<Created>| {
        if let Some((p, _, _)) = created {
            let _ = std::fs::remove_file(p);
        }
    };
    let load_ram = match load_ram {
        Ok(f) => f,
        Err(e) => {
            guard_cleanup(created);
            return Err(e);
        }
    };
    if let Err(e) = try_flock(&load_ram, "v3-load-ram.lock (a v3-load-ram run is active)", dir) {
        guard_cleanup(created);
        return Err(e);
    }
    let run = dir.join(RUN_INFO);
    let record = format!("{}, process {}\n", crate::transport::command_name(), std::process::id());
    if let Err(e) = std::fs::write(&run, record) {
        // the locks hold without it; only the next run's message says less
        eprintln!("lichen-bench: {RUN_INFO}: {e}");
    }
    Ok(BenchGuard { _bench: bench, _load_ram: load_ram, created, run })
}

impl Drop for BenchGuard {
    fn drop(&mut self) {
        // still under both locks, so the record is this run's own
        let _ = std::fs::remove_file(&self.run);
        if let Some((path, dev, ino)) = &self.created {
            // only the file this run made: never a bench.lock main put there afterwards
            if let Ok(m) = std::fs::metadata(path)
                && m.dev() == *dev
                && m.ino() == *ino
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl BenchGuard {
    pub fn created_lock(&self) -> bool {
        self.created.is_some()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A test directory removed on drop, so a direct `cargo test` leaves nothing in the temp dir (#820).
    pub struct TmpDir(PathBuf);
    impl std::ops::Deref for TmpDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl AsRef<Path> for TmpDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn tmpdir(tag: &str) -> TmpDir {
        let d = std::env::temp_dir().join(format!(
            "lichen-bench-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TmpDir(d)
    }

    #[test]
    fn a_run_creates_bench_lock_and_removes_it_afterwards() {
        let d = tmpdir("create");
        {
            let g = acquire(&d, false).unwrap();
            assert!(g.created_lock());
            assert!(d.join(BENCH_LOCK).exists(), "v3-load-ram.sh must see the bench as held");
        }
        assert!(!d.join(BENCH_LOCK).exists());
    }

    #[test]
    fn an_existing_bench_lock_refuses_unless_main_holds_it_and_is_kept() {
        let d = tmpdir("existing");
        std::fs::write(d.join(BENCH_LOCK), b"").unwrap();
        assert!(matches!(acquire(&d, false), Err(BenchError::Refused(_))));
        {
            let g = acquire(&d, true).unwrap();
            assert!(!g.created_lock());
        }
        assert!(d.join(BENCH_LOCK).exists(), "main's own bench.lock is never removed");
    }

    /// The message must not lead main to run over an agent that has the badge (#728).
    #[test]
    fn an_agents_claim_is_named_and_no_way_over_it_is_suggested() {
        let d = tmpdir("claim");
        std::fs::write(d.join(BENCH_LOCK), format!("agent 861 {}\n", epoch_secs() + 600)).unwrap();
        let said = acquire(&d, false).map(|_| ()).unwrap_err().to_string();
        assert!(said.contains("agent #861 holds the badge for another 10 min"), "{said}");
        assert!(!said.contains("--i-hold-bench"), "{said}");
        // the agent's own wrapper runs lichen-bench under its claim
        assert!(!acquire(&d, true).unwrap().created_lock());

        let said = agents_claim("agent 861 1000\n", 1000).unwrap();
        assert!(said.contains("has run out"), "{said}");
        assert_eq!(agents_claim("held by main", 0), None);
        assert_eq!(agents_claim("agent 861 soon", 0), None);
    }

    #[test]
    fn a_stale_lock_of_a_killed_run_is_taken_over_and_removed() {
        let d = tmpdir("stale");
        std::fs::write(d.join(BENCH_LOCK), format!("{MARKER}4242\n")).unwrap();
        {
            let g = acquire(&d, false).unwrap();
            assert!(g.created_lock());
        }
        assert!(!d.join(BENCH_LOCK).exists());
    }

    #[test]
    fn with_the_flag_a_stale_marked_lock_stays_mains() {
        let d = tmpdir("stale-main");
        std::fs::write(d.join(BENCH_LOCK), format!("{MARKER}4242\n")).unwrap();
        drop(acquire(&d, true).unwrap());
        assert!(d.join(BENCH_LOCK).exists());
    }

    #[test]
    fn a_marked_lock_still_flocked_is_refused() {
        let d = tmpdir("live");
        let _g = acquire(&d, false).unwrap();
        assert!(std::fs::read_to_string(d.join(BENCH_LOCK)).unwrap().starts_with(MARKER));
        assert!(acquire(&d, false).is_err());
    }

    #[test]
    fn a_second_run_is_refused_while_the_first_holds_the_lock() {
        let d = tmpdir("second");
        let _g = acquire(&d, false).unwrap();
        assert!(acquire(&d, false).is_err());
        assert!(acquire(&d, true).is_err(), "flocked by the first run");
    }

    /// What the second run says (#971): which command has the bench, its process, and for how long.
    #[test]
    fn the_refusal_names_the_run_that_has_the_bench_and_since_when() {
        let d = tmpdir("holder");
        std::fs::write(d.join(BENCH_LOCK), b"agent 861 1766550000\n").unwrap();
        let why = |r: Result<BenchGuard>| r.map(|_| ()).unwrap_err().to_string();
        {
            let _g = acquire(&d, true).unwrap();
            let started = std::time::SystemTime::now() - std::time::Duration::from_secs(131);
            let record = OpenOptions::new().write(true).open(d.join(RUN_INFO)).unwrap();
            record.set_modified(started).unwrap();
            let said = why(acquire(&d, true));
            assert!(said.contains(&format!(", process {}, for 2 min 1", std::process::id())), "{said}");
            assert_eq!(std::fs::read(d.join(BENCH_LOCK)).unwrap(), b"agent 861 1766550000\n", "the claim is untouched");
        }
        assert!(!d.join(RUN_INFO).exists(), "gone with the run");

        // a killed run left its record, and something else has the lock now
        std::fs::write(d.join(RUN_INFO), format!("soak, process {}\n", u32::MAX)).unwrap();
        let other = File::open(d.join(BENCH_LOCK)).unwrap();
        other.lock().unwrap();
        assert!(why(acquire(&d, true)).contains("no record of it"));
    }

    #[test]
    fn a_held_load_ram_lock_refuses_and_leaves_no_bench_lock() {
        let d = tmpdir("loadram");
        let f = OpenOptions::new().write(true).create(true).truncate(false).open(d.join(LOAD_RAM_LOCK)).unwrap();
        f.lock().unwrap();
        assert!(acquire(&d, false).is_err());
        assert!(!d.join(BENCH_LOCK).exists());
    }

    #[test]
    fn a_bench_lock_replaced_during_the_run_is_not_removed() {
        let d = tmpdir("replaced");
        {
            let _g = acquire(&d, false).unwrap();
            std::fs::remove_file(d.join(BENCH_LOCK)).unwrap();
            std::fs::write(d.join(BENCH_LOCK), b"main").unwrap();
        }
        assert_eq!(std::fs::read(d.join(BENCH_LOCK)).unwrap(), b"main");
    }
}
