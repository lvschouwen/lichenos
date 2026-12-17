//! Admission: which queued jobs may start now. A pure function of the queue, the running jobs and the host, so every
//! rule is tested without a process.
//!
//! - Order: priority first, improved by one step for every `age_s` waited, then submission order.
//! - A job that fits starts even when an earlier one does not (backfill), except that a job which waited `starve_s` has
//!   its reservation held back: what starts behind it must fit next to it.
//! - Jobs that write the same output directory never overlap, and keep their order.
//! - The sum of reservations is only half of it: the host itself must have the memory, temp space and disk too, with
//!   what the running jobs were promised but do not use yet counted as gone.
use crate::model::Need;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u64,
    pub prio: u8,
    pub queued: u64,
    pub need: Need,
    pub writes: Vec<PathBuf>,
    /// a light job does not count against `max_jobs`
    pub light: bool,
    /// free on the filesystem its tree is on: trees need not share one, nor sit where the coordinator keeps its state
    pub disk_free_mb: u64,
}

#[derive(Clone, Debug)]
pub struct Running {
    pub id: u64,
    pub need: Need,
    pub used_mem_mb: u64,
    pub writes: Vec<PathBuf>,
    pub light: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Host {
    pub avail_mb: u64,
    pub tmp_free_mb: u64,
    /// `some avg10` of /proc/pressure/memory, percent
    pub mem_pressure: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_jobs: usize,
    pub cpus: u32,
    pub mem_mb: u64,
    /// left for everything else on the host
    pub min_avail_mb: u64,
    /// 0 switches the check off, for temp space as for disk (tests with trees that write nothing)
    pub min_tmp_mb: u64,
    pub min_disk_mb: u64,
    pub max_pressure: f64,
    pub age_s: u64,
    pub starve_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Start,
    Wait(String),
}

#[derive(Default, Clone, Copy)]
struct Sum {
    heavy: usize,
    cpus: u32,
    mem: u64,
    /// reserved and not used yet: the host still shows it as available
    promised: u64,
    tmp: u64,
    disk: u64,
}

impl Sum {
    fn add(&mut self, need: &Need, used_mem: u64, light: bool) {
        self.heavy += usize::from(!light);
        self.cpus += need.cpus;
        self.mem += need.mem_mb;
        self.promised += need.mem_mb.saturating_sub(used_mem);
        self.tmp += need.tmp_mb;
        self.disk += need.disk_mb;
    }
}

pub fn plan(now: u64, queue: &[Item], running: &[Running], host: &Host, lim: &Limits) -> Vec<(u64, Verdict)> {
    let mut sum = Sum::default();
    let mut busy: Vec<(u64, &PathBuf)> = vec![];
    for r in running {
        sum.add(&r.need, r.used_mem_mb, r.light);
        busy.extend(r.writes.iter().map(|w| (r.id, w)));
    }
    let mut order: Vec<&Item> = queue.iter().collect();
    order.sort_by_key(|i| (rank(now, i, lim), i.id));
    let mut out = Vec::with_capacity(order.len());
    for item in order {
        let clash = busy.iter().find(|(_, w)| item.writes.contains(w)).map(|(id, w)| (*id, *w));
        // from here on this job's outputs are taken, started or not: later jobs on them keep their place behind it
        busy.extend(item.writes.iter().map(|w| (item.id, w)));
        if let Some((id, dir)) = clash {
            out.push((item.id, Verdict::Wait(format!("job {id} uses {}", dir.display()))));
            continue;
        }
        match lacking(item, &sum, host, lim) {
            None => {
                sum.add(&item.need, 0, item.light);
                out.push((item.id, Verdict::Start));
            }
            Some(why) => {
                if now.saturating_sub(item.queued) >= lim.starve_s {
                    sum.add(&item.need, 0, item.light);
                }
                out.push((item.id, Verdict::Wait(why)));
            }
        }
    }
    out
}

fn rank(now: u64, i: &Item, lim: &Limits) -> i64 {
    i64::from(i.prio) - (now.saturating_sub(i.queued) / lim.age_s.max(1)) as i64
}

/// The first thing that keeps a job from starting, in words.
fn lacking(i: &Item, sum: &Sum, host: &Host, lim: &Limits) -> Option<String> {
    let n = &i.need;
    if !i.light && sum.heavy >= lim.max_jobs {
        return Some(format!("{} heavy jobs run (limit {})", sum.heavy, lim.max_jobs));
    }
    // a job bigger than the whole budget may still run alone
    let alone = sum.mem == 0;
    if !alone && sum.cpus + n.cpus > lim.cpus {
        return Some(format!("cpu: {} of {} taken, needs {}", sum.cpus, lim.cpus, n.cpus));
    }
    if !alone && sum.mem + n.mem_mb > lim.mem_mb {
        return Some(format!("memory budget: {} of {} MB reserved, needs {}", sum.mem, lim.mem_mb, n.mem_mb));
    }
    if host.avail_mb < sum.promised + n.mem_mb + lim.min_avail_mb {
        return Some(format!(
            "host memory: {} MB available, {} promised, needs {} and {} must stay free",
            host.avail_mb, sum.promised, n.mem_mb, lim.min_avail_mb
        ));
    }
    if host.mem_pressure > lim.max_pressure {
        return Some(format!("host memory pressure {:.0} %", host.mem_pressure));
    }
    if lim.min_tmp_mb > 0 && host.tmp_free_mb < sum.tmp + n.tmp_mb + lim.min_tmp_mb {
        return Some(format!(
            "temp space: {} MB free, {} promised, needs {} and {} must stay free",
            host.tmp_free_mb, sum.tmp, n.tmp_mb, lim.min_tmp_mb
        ));
    }
    if lim.min_disk_mb > 0 && i.disk_free_mb < sum.disk + n.disk_mb + lim.min_disk_mb {
        return Some(format!(
            "disk: {} MB free, {} promised, needs {} and {} must stay free",
            i.disk_free_mb, sum.disk, n.disk_mb, lim.min_disk_mb
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Host = Host { avail_mb: 40000, tmp_free_mb: 9000, mem_pressure: 0.0 };
    const LIM: Limits = Limits {
        max_jobs: 3,
        cpus: 12,
        mem_mb: 24000,
        min_avail_mb: 8000,
        min_tmp_mb: 1000,
        min_disk_mb: 20000,
        max_pressure: 10.0,
        age_s: 120,
        starve_s: 300,
    };

    fn item(id: u64, prio: u8, tree: &str, mem: u64, cpus: u32) -> Item {
        let writes = if tree.is_empty() { vec![] } else { vec![PathBuf::from(tree)] };
        let need = Need { mem_mb: mem, cpus, tmp_mb: 100, disk_mb: 1000 };
        Item { id, prio, queued: 0, need, writes, light: false, disk_free_mb: 100_000 }
    }
    fn run(i: &Item, used: u64) -> Running {
        Running { id: i.id, need: i.need, used_mem_mb: used, writes: i.writes.clone(), light: i.light }
    }
    fn started(p: &[(u64, Verdict)]) -> Vec<u64> {
        p.iter().filter(|(_, v)| *v == Verdict::Start).map(|(i, _)| *i).collect()
    }

    #[test]
    fn independent_trees_run_together_and_one_tree_does_not() {
        let q = [item(1, 1, "/a", 3000, 2), item(2, 1, "/b", 3000, 2), item(3, 1, "/a", 3000, 2)];
        let p = plan(0, &q, &[], &HOST, &LIM);
        assert_eq!(started(&p), [1, 2]);
        assert_eq!(p[2].1, Verdict::Wait("job 1 uses /a".into()));
    }

    #[test]
    fn a_later_job_never_overtakes_on_the_same_output() {
        // 1 cannot start (too big next to 9), so 2, which shares its tree, waits for it although it would fit
        let big = item(9, 1, "/z", 20000, 2);
        let q = [item(1, 1, "/a", 6000, 2), item(2, 1, "/a", 100, 1)];
        assert!(started(&plan(0, &q, &[run(&big, 20000)], &HOST, &LIM)).is_empty());
    }

    #[test]
    fn a_gate_does_not_stop_builds_or_light_jobs() {
        let gate = item(1, 3, "/g", 6000, 4);
        let mut light = item(3, 0, "", 2000, 2);
        light.light = true;
        let q = [item(2, 1, "/a", 3000, 2), light];
        assert_eq!(started(&plan(0, &q, &[run(&gate, 1000)], &HOST, &LIM)), [3, 2]);
    }

    #[test]
    fn budgets_hold_for_jobs_cpu_and_memory() {
        let q: Vec<Item> = (1..=5).map(|i| item(i, 1, &format!("/{i}"), 1000, 1)).collect();
        assert_eq!(started(&plan(0, &q, &[], &HOST, &LIM)).len(), 3, "max_jobs");
        let q = [item(1, 1, "/a", 1000, 8), item(2, 1, "/b", 1000, 8)];
        assert_eq!(started(&plan(0, &q, &[], &HOST, &LIM)), [1], "cpus");
        let q = [item(1, 1, "/a", 13000, 2), item(2, 1, "/b", 13000, 2)];
        assert_eq!(started(&plan(0, &q, &[], &HOST, &LIM)), [1], "memory budget");
    }

    #[test]
    fn memory_promised_to_a_job_that_just_started_is_not_given_away_twice() {
        let host = Host { avail_mb: 20000, ..HOST };
        let first = item(1, 1, "/a", 8000, 2);
        let q = [item(2, 1, "/b", 8000, 2)];
        // 1 uses nothing yet: 20000 available, 8000 of it promised
        assert!(started(&plan(0, &q, &[run(&first, 0)], &host, &LIM)).is_empty());
        // 1 uses all it was promised: the 20000 is really free
        assert_eq!(started(&plan(0, &q, &[run(&first, 8000)], &host, &LIM)), [2]);
    }

    #[test]
    fn a_short_host_admits_nothing_and_says_why() {
        let q = [item(1, 1, "/a", 3000, 2)];
        for (host, word) in [
            (Host { avail_mb: 10000, ..HOST }, "host memory"),
            (Host { mem_pressure: 30.0, ..HOST }, "pressure"),
            (Host { tmp_free_mb: 500, ..HOST }, "temp space"),
        ] {
            match &plan(0, &q, &[], &host, &LIM)[0].1 {
                Verdict::Wait(why) => assert!(why.contains(word), "{why}"),
                v => panic!("{v:?} with {word} short"),
            }
        }
    }

    #[test]
    fn disk_is_judged_where_the_tree_is() {
        let mut short = item(1, 1, "/small/a", 3000, 2);
        short.disk_free_mb = 20500;
        let p = plan(0, &[short, item(2, 1, "/big/b", 3000, 2)], &[], &HOST, &LIM);
        assert_eq!(started(&p), [2]);
        let why = "disk: 20500 MB free, 0 promised, needs 1000 and 20000 must stay free";
        assert_eq!(p[0].1, Verdict::Wait(why.into()), "the figures explain themselves");
    }

    #[test]
    fn a_job_over_the_whole_budget_runs_alone() {
        let q = [item(1, 1, "/a", 26000, 16)];
        assert_eq!(started(&plan(0, &q, &[], &HOST, &LIM)), [1]);
    }

    #[test]
    fn waiting_improves_the_rank_so_a_gate_is_not_postponed_for_ever() {
        let mut gate = item(1, 3, "/g", 6000, 4);
        let mut b = item(2, 1, "/a", 6000, 4);
        let lim = Limits { max_jobs: 1, ..LIM };
        b.queued = 300;
        assert_eq!(
            started(&plan(300, &[gate.clone(), b.clone()], &[], &HOST, &lim)),
            [1],
            "two steps aged: equal, older wins"
        );
        gate.queued = 290;
        assert_eq!(started(&plan(300, &[gate, b], &[], &HOST, &lim)), [2]);
    }

    #[test]
    fn a_starved_job_gets_the_room_that_small_jobs_would_take() {
        let busy = item(9, 1, "/z", 10000, 2);
        let mut big = item(1, 1, "/a", 20000, 4);
        let mut small = item(2, 1, "/b", 3000, 2);
        small.queued = 399;
        big.queued = 399;
        let r = [run(&busy, 10000)];
        assert_eq!(
            started(&plan(400, &[big.clone(), small.clone()], &r, &HOST, &LIM)),
            [2],
            "backfill while it is young"
        );
        big.queued = 0;
        assert!(started(&plan(400, &[big, small], &r, &HOST, &LIM)).is_empty(), "held back once it starves");
    }
}
