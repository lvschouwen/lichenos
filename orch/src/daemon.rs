//! The daemon: one lock around the state, one thread that starts and reaps jobs, one thread per client.
use crate::exec::{job_dir, tmp_dir, write_whole};
use crate::model::{Job, Need, Outcome, State, Work};
use crate::proto::{Reply, Request, VERSION};
use crate::sched::{self, Item, Limits, Running, Verdict};
use crate::store::Store;
use crate::{content, host, unit};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// A green verdict is reused for this long, as agent-check's stamps are.
const REUSE_S: u64 = 7 * 86400;
/// A queued job nobody waits for is dropped after this.
const ABANDON_S: u64 = 120;
/// Ended jobs (and their logs) kept.
const KEEP: usize = 300;

/// What was measured of one class of job, newest last.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Stat {
    pub class: String,
    pub peak_mb: Vec<u64>,
    pub wall_s: Vec<u64>,
    pub cpus: Vec<f64>,
}

impl Stat {
    fn learn(&mut self, wall: u64, o: &Outcome) {
        self.peak_mb.push(o.peak_mb);
        self.wall_s.push(wall);
        self.cpus.push(o.cpu_s as f64 / wall.max(1) as f64);
        let n = self.peak_mb.len().saturating_sub(8);
        self.peak_mb.drain(..n);
        self.wall_s.drain(..n);
        self.cpus.drain(..n);
    }
    /// The worst measured peak plus a third and 300 MB. Two runs at least: one may have been all cache hits.
    pub fn need(&self, def: Need) -> Need {
        if self.peak_mb.len() < 2 {
            return def;
        }
        let peak = self.peak_mb.iter().max().copied().unwrap_or(0);
        Need { mem_mb: peak + peak / 3 + 300, ..def }
    }
    pub fn typical_s(&self) -> Option<u64> {
        let mut v = self.wall_s.clone();
        v.sort_unstable();
        v.get(v.len() / 2).copied()
    }
}

pub struct Inner {
    pub dir: PathBuf,
    exe: PathBuf,
    pub store: Store,
    pub jobs: BTreeMap<u64, Job>,
    stats: BTreeMap<String, Stat>,
    limits: Limits,
    watchers: HashMap<u64, usize>,
    /// since when a queued job has had no watcher
    lonely: HashMap<u64, u64>,
    /// chosen to start, unit not up yet
    launching: BTreeSet<u64>,
    next: u64,
    quit: bool,
}

pub struct Daemon {
    inner: Mutex<Inner>,
    changed: Condvar,
}

#[derive(Serialize, Deserialize)]
pub struct Submit {
    pub work: Work,
    pub tree: PathBuf,
    pub owner: String,
    pub env: Vec<(String, String)>,
    pub key: Option<String>,
    /// do not answer from an earlier green run
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub detached: bool,
}

impl Inner {
    fn save(&mut self, id: u64) -> io::Result<()> {
        let job = self.jobs[&id].clone();
        self.store.put("job", &format!("{id:08}"), &job)
    }

    pub fn submit(&mut self, s: Submit) -> Result<(u64, &'static str), String> {
        s.work.validate()?;
        if !(s.tree.is_absolute() && s.tree.join("check.sh").is_file() && s.tree.join("Cargo.toml").is_file()) {
            return Err(format!("{} is not a Lichen tree", s.tree.display()));
        }
        let now = host::now();
        if let (false, true, Some(key)) = (s.fresh, s.work.verdict_only(), s.key.as_deref()) {
            let green = |j: &&Job| j.vouches_for() == Some(key) && j.ended.is_some_and(|e| now - e.min(now) < REUSE_S);
            if let Some(j) = self.jobs.values().rev().find(green) {
                return Ok((j.id, "reused"));
            }
        }
        let same = |j: &Job| {
            let here = j.tree == s.tree;
            let content = s.key.is_some() && j.key == s.key && (here || s.work.verdict_only());
            // a job that has not started builds whatever is there when it does: the caller's content included
            let pending = j.state == State::Queued && !self.launching.contains(&j.id) && here;
            j.work == s.work
                && j.env == s.env
                && matches!(j.state, State::Queued | State::Running)
                && (content || pending)
        };
        if let Some(id) = self.jobs.values().find(|j| same(j)).map(|j| j.id) {
            let j = self.jobs.get_mut(&id).expect("just found");
            if j.state == State::Queued && j.tree == s.tree {
                j.key = s.key;
            }
            j.detached |= s.detached;
            self.save(id).map_err(|e| e.to_string())?;
            return Ok((id, "joined"));
        }
        let id = self.next;
        let need = self.stats.get(&s.work.class()).map_or(s.work.default_need(), |t| t.need(s.work.default_need()));
        let job = Job {
            id,
            unit: format!("{}{id}", unit_prefix(&self.dir)),
            work: s.work,
            tree: s.tree,
            owner: s.owner,
            env: s.env,
            key: s.key,
            state: State::Queued,
            need,
            queued: now,
            started: None,
            ended: None,
            cgroup: String::new(),
            parallel: 0,
            boot: host::boot_id(),
            reason: String::new(),
            outcome: None,
            detached: s.detached,
        };
        std::fs::create_dir_all(job_dir(&self.dir, id)).map_err(|e| e.to_string())?;
        self.jobs.insert(id, job);
        if let Err(e) = self.save(id) {
            self.jobs.remove(&id);
            return Err(e.to_string());
        }
        self.next += 1;
        Ok((id, "new"))
    }

    pub fn cancel(&mut self, id: u64, who: &str) -> Result<State, String> {
        let launching = self.launching.contains(&id);
        let j = self.jobs.get_mut(&id).ok_or(format!("no job {id}"))?;
        match j.state {
            State::Queued if !launching => {
                j.state = State::Cancelled;
                j.ended = Some(host::now());
            }
            // a job on its way up is stopped as soon as its unit is known
            State::Queued | State::Running => {
                j.state = State::Stopping;
                if !launching {
                    unit::stop(&j.unit)?;
                }
            }
            s => return Ok(s),
        }
        j.reason = format!("cancelled by {who}");
        let s = j.state;
        self.save(id).map_err(|e| e.to_string())?;
        Ok(s)
    }

    /// End every live job whose processes are really gone.
    fn reap(&mut self) {
        let live: Vec<u64> =
            self.jobs.values().filter(|j| j.state.live() && !self.launching.contains(&j.id)).map(|j| j.id).collect();
        for id in live {
            let j = &self.jobs[&id];
            if (!j.cgroup.is_empty() && host::cgroup_busy(&j.cgroup)) || unit::sccache_writes(&j.work.writes(&j.tree)) {
                continue;
            }
            let outcome = std::fs::read_to_string(job_dir(&self.dir, id).join("result.json")).ok();
            let outcome: Option<Outcome> = outcome.and_then(|t| serde_json::from_str(&t).ok());
            let lost = outcome.is_none() && j.state == State::Running;
            let why = if lost { unit::query(&j.unit).map(|i| i.result).unwrap_or_default() } else { String::new() };
            unit::forget(&j.unit);
            remove_tree(&tmp_dir(&j.unit));
            let j = self.jobs.get_mut(&id).expect("live job");
            j.ended = Some(outcome.as_ref().map_or_else(host::now, |o| o.ended));
            j.state = match (&outcome, j.state) {
                (Some(o), _) if o.exit == 0 => State::Passed,
                (_, State::Stopping) => State::Cancelled,
                (Some(_), _) => State::Failed,
                (None, _) => State::Lost,
            };
            if lost {
                j.reason = format!("ended without a result ({})", if why.is_empty() { "unit gone" } else { &why });
            } else if j.state != State::Cancelled {
                j.reason.clear();
            }
            if let (Some(o), State::Passed) = (&outcome, j.state) {
                let wall = o.ended.saturating_sub(j.started.unwrap_or(o.ended));
                let class = j.work.class();
                let st =
                    self.stats.entry(class.clone()).or_insert_with(|| Stat { class: class.clone(), ..Stat::default() });
                st.learn(wall, o);
                let st = st.clone();
                log_err(self.store.put("stat", &class, &st));
            }
            self.jobs.get_mut(&id).expect("live job").outcome = outcome;
            log_err(self.save(id));
        }
    }

    fn drop_abandoned(&mut self, now: u64) {
        let queued: Vec<u64> = self.jobs.values().filter(|j| j.state == State::Queued).map(|j| j.id).collect();
        self.lonely.retain(|id, _| queued.contains(id));
        for id in queued {
            if self.jobs[&id].detached || self.watchers.contains_key(&id) || self.launching.contains(&id) {
                self.lonely.remove(&id);
            } else if now.saturating_sub(*self.lonely.entry(id).or_insert(now)) >= ABANDON_S {
                let j = self.jobs.get_mut(&id).expect("queued job");
                j.state = State::Cancelled;
                j.ended = Some(now);
                j.reason = "nobody waited for it any more".into();
                log_err(self.save(id));
            }
        }
    }

    /// Choose what starts now; the rest gets its reason to wait.
    fn admit(&mut self, now: u64) -> Vec<u64> {
        let queue: Vec<Item> = self
            .jobs
            .values()
            .filter(|j| j.state == State::Queued && !self.launching.contains(&j.id))
            .map(|j| Item {
                id: j.id,
                prio: j.work.priority(),
                queued: j.queued,
                need: j.need,
                writes: j.work.writes(&j.tree),
                light: j.work.light(),
                disk_free_mb: host::free_mb(&j.tree),
            })
            .collect();
        if queue.is_empty() {
            return vec![];
        }
        let running: Vec<Running> = self
            .jobs
            .values()
            .filter(|j| j.state.live() || self.launching.contains(&j.id))
            .map(|j| Running {
                id: j.id,
                need: j.need,
                used_mem_mb: if j.cgroup.is_empty() { 0 } else { host::cgroup_mem_mb(&j.cgroup) },
                writes: j.work.writes(&j.tree),
                light: j.work.light(),
            })
            .collect();
        let host = host::sample();
        let mut start = vec![];
        for (id, v) in sched::plan(now, &queue, &running, &host, &self.limits) {
            match v {
                Verdict::Start => start.push(id),
                // the reason is for people and changes often: shown, not journalled
                Verdict::Wait(why) => self.jobs.get_mut(&id).expect("queued job").reason = why,
            }
        }
        self.launching.extend(&start);
        // a job alone gets the whole host; weights sort out the overlap when more join later
        let heavy =
            running.iter().filter(|r| !r.light).count() + start.iter().filter(|id| !self.jobs[id].work.light()).count();
        for id in &start {
            let j = self.jobs.get_mut(id).expect("queued job");
            j.parallel = (self.limits.cpus / heavy.max(1) as u32).max(j.need.cpus);
        }
        start
    }

    fn prune(&mut self) {
        let ended: Vec<u64> = self.jobs.values().filter(|j| j.state.ended()).map(|j| j.id).collect();
        for id in ended.iter().take(ended.len().saturating_sub(KEEP)) {
            if self.watchers.contains_key(id) {
                continue;
            }
            self.jobs.remove(id);
            log_err(self.store.delete("job", &format!("{id:08}")));
            remove_tree(&job_dir(&self.dir, *id));
        }
    }

    fn job_json(&self, j: &Job) -> Value {
        let mut v = serde_json::to_value(j).unwrap_or_default();
        v["class"] = json!(j.work.class());
        v["typical_s"] = json!(self.stats.get(&j.work.class()).and_then(Stat::typical_s));
        v["log"] = json!(job_dir(&self.dir, j.id).join("log"));
        if j.state.live() {
            v["used_mb"] = json!(host::cgroup_mem_mb(&j.cgroup));
        }
        v
    }
}

/// How the job units of this instance start: a test instance's are told apart from the real one's.
pub fn unit_prefix(dir: &Path) -> String {
    format!("lichen-job-{}", instance(dir))
}

/// Whether this is the state of the one real instance.
pub fn is_default(dir: &Path) -> bool {
    std::env::var_os("HOME").is_some_and(|h| dir == PathBuf::from(h).join(".local/state/lichen-orch/orch"))
}

fn instance(dir: &Path) -> String {
    if is_default(dir) {
        return String::new();
    }
    format!("t{}-", content::short(&dir.to_string_lossy()))
}

fn log_err(r: io::Result<()>) {
    if let Err(e) = r {
        eprintln!("lichen-orch: {e}");
    }
}

/// Remove a job's own directory, read-only test leftovers included.
fn remove_tree(p: &Path) {
    if std::fs::remove_dir_all(p).is_ok() || !p.exists() {
        return;
    }
    fn open_up(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                open_up(&e.path());
            }
        }
    }
    open_up(p);
    let _ = std::fs::remove_dir_all(p);
}

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // a panic while holding the lock is a bug; going on with half-changed state would hide it
        self.inner.lock().unwrap_or_else(|_| std::process::abort())
    }

    fn open(dir: &Path) -> io::Result<Daemon> {
        let store = Store::open(dir)?;
        let jobs: Vec<Job> = store.all("job")?;
        let stats: Vec<Stat> = store.all("stat")?;
        let next = jobs.iter().map(|j| j.id + 1).max().unwrap_or(1);
        let mut inner = Inner {
            dir: dir.to_path_buf(),
            exe: std::env::current_exe()?,
            store,
            jobs: jobs.into_iter().map(|j| (j.id, j)).collect(),
            stats: stats.into_iter().map(|s| (s.class.clone(), s)).collect(),
            limits: host::limits().map_err(io::Error::other)?,
            watchers: HashMap::new(),
            lonely: HashMap::new(),
            launching: BTreeSet::new(),
            next,
            quit: false,
        };
        inner.recover();
        Ok(Daemon { inner: Mutex::new(inner), changed: Condvar::new() })
    }

    /// Start what may start, reap what ended, until told to quit. Running jobs do not notice the daemon leaving.
    fn work(self: &Arc<Self>) {
        loop {
            let mut g = self.lock();
            if g.quit || !g.dir.is_dir() {
                return; // told to, or its state was removed (a test that was killed): nothing left to serve
            }
            let now = host::now();
            g.reap();
            g.drop_abandoned(now);
            g.prune();
            for task in crate::ext::tick(&mut g) {
                let d = self.clone();
                std::thread::spawn(move || {
                    let apply = task();
                    apply(&mut d.lock());
                    d.changed.notify_all();
                });
            }
            let start = g.admit(now);
            let jobs: Vec<Job> = start.iter().map(|id| g.jobs[id].clone()).collect();
            let (dir, exe) = (g.dir.clone(), g.exe.clone());
            let busy = g.jobs.values().any(|j| !j.state.ended());
            self.changed.notify_all();
            if jobs.is_empty() {
                let nap = if busy { Duration::from_millis(250) } else { Duration::from_secs(60) };
                drop(self.changed.wait_timeout(g, nap));
                continue;
            }
            drop(g);
            unit::ensure_sccache();
            std::thread::scope(|s| {
                for j in jobs {
                    let (dir, exe) = (&dir, &exe);
                    s.spawn(move || self.launch(j, dir, exe));
                }
            });
        }
    }

    fn launch(&self, mut job: Job, dir: &Path, exe: &Path) {
        // what the tree holds now is what will be built, not what it held when the job was queued
        job.key = content::key(&job.tree, &job.work, &job.env);
        let started =
            write_whole(&job_dir(dir, job.id).join("spec.json"), &serde_json::to_string(&job).unwrap_or_default())
                .map_err(|e| e.to_string())
                .and_then(|()| unit::start(&job, dir, exe));
        let mut g = self.lock();
        g.launching.remove(&job.id);
        let j = g.jobs.get_mut(&job.id).expect("a launching job is never pruned");
        j.key = job.key;
        j.started = Some(host::now());
        match started {
            Ok(cgroup) => {
                j.cgroup = cgroup;
                if j.state == State::Stopping {
                    log_err(unit::stop(&j.unit).map_err(io::Error::other)); // cancelled on its way up
                } else {
                    j.state = State::Running;
                    j.reason.clear();
                }
            }
            Err(e) => {
                j.state = State::Lost;
                j.ended = Some(host::now());
                j.reason = e;
            }
        }
        log_err(g.save(job.id));
        self.changed.notify_all();
    }

    fn client(&self, s: UnixStream) -> io::Result<()> {
        let mut out = s.try_clone()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line)?;
        let mut send = |r: &Reply| -> io::Result<()> { writeln!(out, "{}", serde_json::to_string(r)?) };
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => return send(&Reply::err(format!("bad request: {e}"))),
        };
        if req.v != VERSION {
            return send(&Reply::err(format!("protocol {} asked, the daemon speaks {VERSION}", req.v)));
        }
        if req.op == "wait" {
            return self.wait(req.arg["id"].as_u64().unwrap_or(0), send);
        }
        let r = self.answer(&req);
        self.changed.notify_all();
        send(&r)
    }

    fn answer(&self, req: &Request) -> Reply {
        let mut g = self.lock();
        let id = req.arg["id"].as_u64().unwrap_or(0);
        match req.op.as_str() {
            "ping" => Reply::ok(json!({"pid": std::process::id(), "exe": g.exe})),
            "submit" => match serde_json::from_value::<Submit>(req.arg.clone()) {
                Err(e) => Reply::err(format!("bad submission: {e}")),
                Ok(s) => match g.submit(s) {
                    Ok((id, how)) => Reply::ok(json!({"id": id, "how": how, "job": g.job_json(&g.jobs[&id])})),
                    Err(e) => Reply::err(e),
                },
            },
            "cancel" => match g.cancel(id, req.arg["who"].as_str().unwrap_or("?")) {
                Ok(s) => Reply::ok(json!({"id": id, "state": s})),
                Err(e) => Reply::err(e),
            },
            "jobs" => Reply::ok(g.jobs.values().map(|j| g.job_json(j)).collect()),
            "job" => g.jobs.get(&id).map_or(Reply::err(format!("no job {id}")), |j| Reply::ok(g.job_json(j))),
            "host" => {
                let (h, l) = (host::sample(), g.limits);
                Reply::ok(
                    json!({"avail_mb": h.avail_mb, "tmp_free_mb": h.tmp_free_mb, "disk_free_mb": host::free_mb(&g.dir),
                    "mem_pressure": h.mem_pressure, "max_jobs": l.max_jobs, "cpus": l.cpus, "mem_budget_mb": l.mem_mb}),
                )
            }
            "stats" => Reply::ok(json!(g.stats)),
            "quit" => {
                g.quit = true;
                Reply::ok(json!({}))
            }
            op => crate::ext::answer(&mut g, op, &req.arg).unwrap_or_else(|| Reply::err(format!("unknown word {op}"))),
        }
    }

    /// Stream a job's state until it ends. The connection is the watch: when it breaks, the watcher is gone.
    fn wait(&self, id: u64, mut send: impl FnMut(&Reply) -> io::Result<()>) -> io::Result<()> {
        let mut g = self.lock();
        if !g.jobs.contains_key(&id) {
            return send(&Reply::err(format!("no job {id}")));
        }
        *g.watchers.entry(id).or_insert(0) += 1;
        let (mut last, mut quiet) = (None, 0);
        let r = loop {
            let Some(j) = g.jobs.get(&id) else { break Ok(()) };
            let (now, end) = ((j.state, j.reason.clone()), j.state.ended());
            let beat = quiet >= 5;
            if beat || last.as_ref() != Some(&now) {
                let v = g.job_json(&g.jobs[&id]);
                drop(g);
                let sent = send(&Reply::ok(v)); // also the heartbeat that notices a client that left
                g = self.lock();
                if sent.is_err() || end {
                    break sent;
                }
                (last, quiet) = (Some(now), 0);
                continue; // the state may have moved while the lock was free
            }
            let (guard, t) =
                self.changed.wait_timeout(g, Duration::from_secs(1)).unwrap_or_else(|_| std::process::abort());
            g = guard;
            quiet += u32::from(t.timed_out());
            if g.quit {
                break Ok(());
            }
        };
        if let Some(n) = g.watchers.get_mut(&id) {
            *n -= 1;
            if *n == 0 {
                g.watchers.remove(&id);
            }
        }
        r
    }
}

impl Inner {
    /// After a start: adopt what still runs; `reap` settles the rest, reboot included (its units are gone).
    fn recover(&mut self) {
        let boot = host::boot_id();
        let open: Vec<u64> = self.jobs.values().filter(|j| !j.state.ended()).map(|j| j.id).collect();
        for id in open {
            let j = self.jobs.get_mut(&id).expect("open job");
            if j.boot != boot {
                if j.state.live() {
                    j.cgroup.clear(); // nothing of it can be left
                }
                j.boot = boot.clone();
            } else if let Ok(i) = unit::query(&j.unit) {
                if i.active {
                    j.cgroup = i.cgroup;
                    if j.state == State::Queued {
                        j.state = State::Running; // its launcher died between the start and the record
                        j.started = Some(host::now());
                    }
                }
            }
            log_err(self.save(id));
        }
    }
}

pub fn serve(dir: &Path) -> io::Result<()> {
    let d = Arc::new(Daemon::open(dir)?);
    // who can reach the socket can run builds as this user: nobody else
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let sock = crate::client::socket(dir);
    let _ = std::fs::remove_file(&sock); // the journal's lock is ours, so no other daemon listens on it
    let listener = UnixListener::bind(&sock)?;
    // A server someone else started can idle out in the middle of a gate. The next compiler would start one inside its
    // job, where it dies with the job: keep one up for as long as anything runs.
    std::thread::spawn({
        let d = d.clone();
        move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let live = d.lock().jobs.values().any(|j| j.state.live());
            if live {
                unit::ensure_sccache();
            }
        }
    });
    std::thread::spawn({
        let d = d.clone();
        move || {
            for s in listener.incoming().flatten() {
                let d = d.clone();
                std::thread::spawn(move || {
                    let _ = d.client(s); // a client that left is no error
                });
            }
        }
    });
    d.work();
    // let the answer to `quit` and the last wait lines out
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_file(&sock);
    Ok(())
}
