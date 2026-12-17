//! Readings of the host: memory, pressure, free space, cgroups.
use crate::sched::{Host, Limits};
use std::path::Path;

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// Seconds since the epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn boot_id() -> String {
    read("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim().to_string()
}

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse().ok())
}

fn free_mb(p: &Path) -> u64 {
    rustix::fs::statvfs(p).map_or(0, |s| s.f_bavail * s.f_frsize / (1 << 20))
}

fn pressure(text: &str) -> Option<f64> {
    text.lines().next()?.split_whitespace().find_map(|w| w.strip_prefix("avg10=")?.parse().ok())
}

/// A reading that cannot be taken counts as "nothing free", so the scheduler waits instead of guessing.
pub fn sample(build_dir: &Path) -> Host {
    Host {
        avail_mb: read("/proc/meminfo").and_then(|t| field(&t, "MemAvailable:")).unwrap_or(0) / 1024,
        tmp_free_mb: free_mb(&std::env::temp_dir()),
        disk_free_mb: free_mb(build_dir),
        mem_pressure: read("/proc/pressure/memory").as_deref().and_then(pressure).unwrap_or(0.0),
    }
}

/// Limits for this host, from its size. `LICHEN_ORCH_LIMITS` (say `jobs=4,disk=1000`) overrides single values.
pub fn limits() -> Result<Limits, String> {
    let total = read("/proc/meminfo").and_then(|t| field(&t, "MemTotal:")).unwrap_or(0) / 1024;
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get()) as u32;
    let mut l = Limits {
        max_jobs: (cpus as usize / 4).max(1),
        cpus,
        mem_mb: total * 2 / 5,
        min_avail_mb: (total / 8).min(8192),
        min_tmp_mb: 1024,
        min_disk_mb: 20480,
        max_pressure: 10.0,
        age_s: 120,
        starve_s: 300,
    };
    apply(&mut l, &std::env::var("LICHEN_ORCH_LIMITS").unwrap_or_default())?;
    Ok(l)
}

fn apply(l: &mut Limits, text: &str) -> Result<(), String> {
    for part in text.split(',').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').ok_or(format!("LICHEN_ORCH_LIMITS: {part:?} is not name=number"))?;
        let v: u64 = v.parse().map_err(|_| format!("LICHEN_ORCH_LIMITS: {part:?} is not name=number"))?;
        match k {
            "jobs" => l.max_jobs = v as usize,
            "cpus" => l.cpus = v as u32,
            "mem" => l.mem_mb = v,
            "avail" => l.min_avail_mb = v,
            "tmp" => l.min_tmp_mb = v,
            "disk" => l.min_disk_mb = v,
            "age" => l.age_s = v,
            "starve" => l.starve_s = v,
            _ => return Err(format!("LICHEN_ORCH_LIMITS: no limit {k:?}")),
        }
    }
    Ok(())
}

/// The cgroup of a process as a path below /sys/fs/cgroup.
pub fn cgroup_of(pid: &str) -> Option<String> {
    Some(read(format!("/proc/{pid}/cgroup"))?.lines().find_map(|l| l.strip_prefix("0::"))?.to_string())
}

/// Anonymous plus shared memory of a cgroup in MB: what a job really holds (page cache is reclaimable).
pub fn cgroup_mem_mb(cg: &str) -> u64 {
    let Some(t) = read(format!("/sys/fs/cgroup{cg}/memory.stat")) else { return 0 };
    (field(&t, "anon ").unwrap_or(0) + field(&t, "shmem ").unwrap_or(0)) >> 20
}

pub fn cgroup_cpu_s(cg: &str) -> u64 {
    read(format!("/sys/fs/cgroup{cg}/cpu.stat")).and_then(|t| field(&t, "usage_usec ")).unwrap_or(0) / 1_000_000
}

/// True while any process is left in the cgroup or below it. A cgroup that is gone has none; one that cannot be read for
/// another reason counts as busy.
pub fn cgroup_busy(cg: &str) -> bool {
    match std::fs::read_to_string(format!("/sys/fs/cgroup{cg}/cgroup.events")) {
        Ok(t) => field(&t, "populated ") != Some(0),
        Err(e) => !matches!(e.raw_os_error(), Some(2) | Some(19)), // ENOENT, ENODEV: removed
    }
}

/// True when this process already runs inside a job of the instance whose units start with `prefix`. The cgroup cannot
/// be inherited by accident, unlike a variable. The gate tests the coordinator with instances of its own, from inside a
/// job of the real one: that is no nesting.
pub fn inside_job(prefix: &str) -> bool {
    cgroup_of("self").is_some_and(|c| is_job_of(&c, prefix))
}

fn is_job_of(cgroup: &str, prefix: &str) -> bool {
    let id = |part: &str| part.strip_prefix(prefix).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    cgroup.split('/').any(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_formats_parse() {
        assert_eq!(field("MemTotal: 5 kB\nMemAvailable:   1234 kB\n", "MemAvailable:"), Some(1234));
        assert_eq!(field("usage_usec 77\nuser_usec 1\n", "usage_usec "), Some(77));
        assert_eq!(pressure("some avg10=12.50 avg60=0.00 avg300=0.00 total=1\nfull avg10=9.00"), Some(12.5));
    }

    #[test]
    fn nesting_is_judged_per_instance() {
        let (real, test) = ("lichen-job-", "lichen-job-tabc-");
        assert!(is_job_of("/user.slice/background.slice/lichen-job-12.service", real));
        assert!(is_job_of("/x/lichen-job-tabc-3.service/sub", test));
        assert!(!is_job_of("/x/lichen-job-tabc-3.service", real) && !is_job_of("/x/lichen-job-12.service", test));
        assert!(!is_job_of("/x/lichen-orchd.service", real));
    }

    #[test]
    fn a_limit_override_changes_only_what_it_names() {
        let mut l = limits().unwrap();
        let cpus = l.cpus;
        apply(&mut l, "jobs=7,disk=1").unwrap();
        assert_eq!((l.max_jobs, l.min_disk_mb, l.cpus), (7, 1, cpus));
        assert!(apply(&mut l, "jbos=7").is_err() && apply(&mut l, "jobs").is_err());
    }

    #[test]
    fn this_host_can_be_read() {
        let h = sample(Path::new("/"));
        assert!(h.avail_mb > 0 && h.disk_free_mb > 0);
        assert!(!cgroup_busy("/no/such/cgroup"));
        assert!(cgroup_busy(&cgroup_of("self").unwrap()));
    }
}
