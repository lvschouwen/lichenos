//! What a `soak` run's records say (#663), pure: the limits of `perf/soak.toml`, the scan of the serial log's lines,
//! the verdict and the report. The verdict is worked out from the records alone, so a run that was stopped and gone on
//! with is judged as one.
use crate::json::Json;
use crate::minitoml::{self, Value};
use crate::{logparse, report};

/// The missed samples in a row that stop a run.
pub const MISSED_IN_A_ROW: usize = 3;

#[derive(Debug, Clone)]
pub struct Limit {
    pub max: f64,
    pub expected: f64,
    /// The measured value of an earlier run, or `todo`.
    pub measured: String,
}

const KEYS: [&str; 10] = [
    "crash_lines",
    "watchdog_lines",
    "new_faults",
    "process_changes",
    "used_growth_bytes",
    "since_feed_ms",
    "missed_percent",
    "smoke_failures",
    "baseline_after_s",
    "smoke_every_s",
];

#[derive(Debug, Clone)]
pub struct Limits(std::collections::BTreeMap<String, Limit>);

impl Limits {
    pub fn parse(text: &str) -> Result<Limits, String> {
        let t = minitoml::parse(text)?;
        let mut m = std::collections::BTreeMap::new();
        for key in KEYS {
            let table = t.get(key).and_then(Value::as_table).ok_or_else(|| format!("no [{key}]"))?;
            let num = |k: &str| table.get(k).and_then(Value::as_num).ok_or_else(|| format!("[{key}] needs {k} = <n>"));
            let measured = match table.get("measured") {
                Some(Value::Num(n)) => n.to_string(),
                Some(Value::Str(s)) => s.clone(),
                _ => return Err(format!("[{key}] needs measured (a number or \"todo\")")),
            };
            m.insert(key.to_string(), Limit { max: num("max")?, expected: num("expected")?, measured });
        }
        Ok(Limits(m))
    }

    pub fn max(&self, key: &str) -> f64 {
        self.0.get(key).map_or(0.0, |l| l.max)
    }
}

/// What the serial log's new lines showed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub crash: Vec<String>,
    pub watchdog: Vec<String>,
    /// ROM banners and kernel banners: the badge booted.
    pub boot: Vec<String>,
}

/// Lines kept of each kind: the count matters less than what the first ones say.
const KEPT: usize = 5;

/// `HH:MM:SS <line>`, the logger's stamp, taken off.
fn unstamped(line: &str) -> &str {
    let b = line.as_bytes();
    let stamped = b.len() > 9 && b[2] == b':' && b[5] == b':' && b[8] == b' ';
    if stamped {
        line.get(9..).unwrap_or(line)
    } else {
        line
    }
}

pub fn scan(text: &str) -> Seen {
    let mut s = Seen::default();
    for line in text.lines().map(|l| unstamped(l.trim_end_matches('\r')).trim()) {
        // the logger's and lichen-bench's own notes, and what a console client sent
        if line.starts_with("--- ") || line.starts_with(">> ") {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let keep = |v: &mut Vec<String>| {
            if v.len() < KEPT {
                v.push(line.to_string());
            }
        };
        if logparse::is_crash(line) {
            keep(&mut s.crash);
        }
        if ["watchdog", "heartbeat silent", "rwdt reset"].iter().any(|w| lower.contains(w)) {
            keep(&mut s.watchdog);
        }
        if line.contains("ESP-ROM:") || line.contains("rst:0x") || !logparse::parse(line).build_id.is_empty() {
            keep(&mut s.boot);
        }
    }
    s
}

fn num(r: &Json, k: &str) -> f64 {
    r.get(k).and_then(Json::as_f64).unwrap_or(0.0)
}

fn text<'a>(r: &'a Json, k: &str) -> &'a str {
    r.get(k).and_then(Json::as_str).unwrap_or("")
}

fn kind(r: &Json) -> &str {
    text(r, "kind")
}

/// The first log line of `what` in any record's log read.
fn log_lines<'a>(records: &'a [Json], what: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    records.iter().filter_map(|r| r.get("log")?.get(what)).flat_map(|v| v.items()).filter_map(Json::as_str)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    /// Nothing wrong was seen, but not enough was seen to call the run good.
    Incomplete,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Incomplete => "INCOMPLETE",
        }
    }
    pub fn exit_code(self) -> i32 {
        match self {
            Outcome::Pass => 0,
            Outcome::Fail => 1,
            Outcome::Incomplete => 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub key: &'static str,
    /// This run's value.
    pub value: f64,
    /// What it was, when the value is over the limit.
    pub bad: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub rows: Vec<Row>,
    /// Why the run cannot pass although no limit was broken (or besides).
    pub unseen: Vec<String>,
    pub samples: usize,
    pub missed: usize,
    pub longest_gap_s: u64,
    pub seconds: u64,
    /// The badge booted again: the run is over.
    pub reset: Option<String>,
}

impl Verdict {
    pub fn outcome(&self) -> Outcome {
        if self.reset.is_some() || self.rows.iter().any(|r| r.bad.is_some()) {
            Outcome::Fail
        } else if self.unseen.is_empty() {
            Outcome::Pass
        } else {
            Outcome::Incomplete
        }
    }

    /// One line per thing wrong or not seen, the reset first.
    pub fn problems(&self) -> Vec<String> {
        let mut p: Vec<String> = self.reset.iter().map(|r| format!("reset: {r}")).collect();
        p.extend(self.rows.iter().filter_map(|r| Some(format!("{}: {}", r.key, r.bad.as_ref()?))));
        p.extend(self.unseen.iter().map(|u| format!("not seen: {u}")));
        p
    }
}

/// The run's settings, from its first record.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub start: u64,
    pub seconds: u64,
    pub every: u64,
    pub app: Option<String>,
}

pub fn plan(records: &[Json]) -> Option<Plan> {
    let r = records.first().filter(|r| kind(r) == "start")?;
    Some(Plan {
        start: num(r, "t") as u64,
        seconds: num(r, "seconds") as u64,
        every: (num(r, "every") as u64).max(1),
        app: r.get("app").and_then(Json::as_str).map(String::from),
    })
}

fn samples(records: &[Json]) -> Vec<&Json> {
    records.iter().filter(|r| kind(r) == "sample").collect()
}

/// Why the badge is not on the boot the run began on.
fn reset_seen(records: &[Json], samples: &[&Json]) -> Option<String> {
    for w in samples.windows(2) {
        let (a, b) = (w[0], w[1]);
        let dt = num(b, "t") - num(a, "t");
        // the two clocks drift and a reply takes a while: 30 s and 1 %
        if num(b, "up_ms") + (30.0 + dt / 100.0) * 1000.0 < num(a, "up_ms") + dt * 1000.0 {
            return Some(format!("uptime {} ms after {} ms, {dt} s later", num(b, "up_ms"), num(a, "up_ms")));
        }
        for k in ["build", "slot", "boot_reset", "boot_count", "degraded"] {
            if a.get(k) != b.get(k) {
                let show = |r: &Json| r.get(k).map_or_else(String::new, Json::render_line);
                return Some(format!("{k} changed from {} to {}", show(a), show(b)));
            }
        }
    }
    if let Some(l) = log_lines(records, "boot").next() {
        return Some(format!("a boot in the serial log: {l}"));
    }
    records.iter().any(|r| kind(r) == "recover").then(|| "the run wrote the recovery image".to_string())
}

/// The missed sample slots and the longest time without a sample, a break in the run and its end included.
fn gaps(plan: &Plan, samples: &[&Json], last_t: u64) -> (usize, u64) {
    let end = (plan.start + plan.seconds).min(last_t);
    let mut at = plan.start;
    let (mut missed, mut longest) = (0, 0);
    for (i, t) in samples.iter().map(|s| num(s, "t") as u64).chain([end]).enumerate() {
        let gap = t.saturating_sub(at);
        longest = longest.max(gap);
        let slots = ((gap + plan.every / 2) / plan.every) as usize;
        // the first slot is the start itself, and the end is no sample
        missed += if i == 0 { slots } else { slots.saturating_sub(1) };
        at = t;
    }
    (missed, longest)
}

/// The longest row of missed samples the badge itself is the cause of.
fn silent_streak(records: &[Json]) -> usize {
    let (mut run, mut most) = (0, 0);
    for r in records {
        match kind(r) {
            "missed" if text(r, "cause") != "host" => run += 1,
            "missed" | "sample" => run = 0,
            _ => {}
        }
        most = most.max(run);
    }
    most
}

/// PSRAM in use over the baseline: the worst that three samples in a row held, or the last one shows.
fn growth(plan: &Plan, samples: &[&Json], baseline_after: f64) -> Option<f64> {
    let after = baseline_after.min(plan.seconds as f64 / 4.0);
    let base = samples.iter().position(|s| num(s, "t") - plan.start as f64 >= after)?;
    let over: Vec<f64> = samples[base..].iter().map(|s| num(s, "used") - num(samples[base], "used")).collect();
    let held = over.windows(3).map(|w| w.iter().copied().fold(f64::INFINITY, f64::min));
    (over.len() > 1).then(|| held.chain(over.last().copied()).fold(0.0, f64::max))
}

fn row(limits: &Limits, key: &'static str, value: f64, what: impl FnOnce() -> String) -> Row {
    Row { key, value, bad: (value > limits.max(key)).then(what) }
}

fn rows(records: &[Json], plan: &Plan, samples: &[&Json], limits: &Limits) -> Vec<Row> {
    let lines = |what: &'static str, key| {
        let n = log_lines(records, what).count();
        let first = log_lines(records, what).next().unwrap_or("").to_string();
        row(limits, key, n as f64, move || format!("{n} in the serial log, the first: {first}"))
    };
    let new_faults: Vec<&str> = samples
        .iter()
        .filter(|s| {
            samples.first().is_some_and(|f| s.get("fault") != f.get("fault") || num(s, "faults") > num(f, "faults"))
        })
        .map(|s| text(s, "fault"))
        .collect();
    let changed: Vec<&&Json> =
        samples.iter().filter(|s| samples.first().is_some_and(|f| s.get("procs") != f.get("procs"))).collect();
    let grown = growth(plan, samples, limits.max("baseline_after_s")).unwrap_or(0.0);
    let feed = samples.iter().map(|s| num(s, "since_feed_ms")).fold(0.0, f64::max);
    let smoke: Vec<&str> = records
        .iter()
        .filter_map(|r| r.get("smoke"))
        .filter_map(|p| p.items().first().and_then(Json::as_str))
        .collect();
    vec![
        lines("crash", "crash_lines"),
        lines("watchdog", "watchdog_lines"),
        row(limits, "new_faults", new_faults.len() as f64, || {
            format!("{} samples with a fault the first had not, the first: {}", new_faults.len(), new_faults[0])
        }),
        row(limits, "process_changes", changed.len() as f64, || {
            let show = |s: &Json| s.get("procs").map_or_else(String::new, Json::render_line);
            format!("{} samples, the first: {} (was {})", changed.len(), show(changed[0]), show(samples[0]))
        }),
        row(limits, "used_growth_bytes", grown, || format!("PSRAM in use grew by {grown} bytes")),
        row(limits, "since_feed_ms", feed, || format!("the watchdog's last feed was {feed} ms old")),
        row(limits, "smoke_failures", smoke.len() as f64, || {
            format!("{} app cycles failed, the first: {}", smoke.len(), smoke[0])
        }),
    ]
}

/// What the run did not get to see.
fn unseen(records: &[Json], plan: &Plan, samples: &[&Json], limits: &Limits, last_t: u64) -> Vec<String> {
    let mut u = Vec::new();
    let ran = last_t.saturating_sub(plan.start);
    if ran < plan.seconds {
        u.push(format!("the run stopped after {ran} of {} s: the same command goes on with it", plan.seconds));
    }
    if growth(plan, samples, limits.max("baseline_after_s")).is_none() {
        u.push("memory: no sample after the baseline".into());
    }
    let ticks: Vec<&Json> = records.iter().filter(|r| matches!(kind(r), "sample" | "missed")).collect();
    let read = |r: Option<&&Json>| r.is_some_and(|r| r.get("log").is_some_and(|l| *l != Json::Null));
    if !read(ticks.first()) || !read(ticks.last()) {
        u.push("the serial log was not read from the run's start to its end".into());
    }
    let logs = || ticks.iter().filter_map(|r| r.get("log"));
    if logs().any(|l| num(l, "lost") > 0.0) {
        u.push("a part of the serial log was gone before it was read".into());
    }
    if logs().any(|l| l.get("logger") == Some(&Json::Num(0.0))) {
        u.push("the serial logger was not on the port at some read".into());
    }
    if plan.app.is_some() {
        let due = plan.seconds.div_ceil((limits.max("smoke_every_s") as u64).max(1));
        let done = records.iter().filter(|r| r.get("smoke").is_some()).count() as u64;
        if done < due {
            u.push(format!("{done} of {due} app start and stop cycles ran"));
        }
    }
    u
}

pub fn judge(records: &[Json], limits: &Limits) -> Verdict {
    let Some(plan) = plan(records) else {
        return Verdict {
            rows: Vec::new(),
            unseen: vec!["no run".into()],
            samples: 0,
            missed: 0,
            longest_gap_s: 0,
            seconds: 0,
            reset: None,
        };
    };
    let samples = samples(records);
    let last_t = records.last().map_or(plan.start, |r| num(r, "t") as u64);
    let (missed, longest_gap_s) = gaps(&plan, &samples, last_t);
    let mut rows = rows(records, &plan, &samples, limits);
    let streak = silent_streak(records);
    rows.push(Row {
        key: "missed_in_a_row",
        value: streak as f64,
        bad: (streak >= MISSED_IN_A_ROW).then(|| format!("the badge did not answer {streak} samples in a row")),
    });
    let mut unseen = unseen(records, &plan, &samples, limits, last_t);
    let percent = 100.0 * missed as f64 / (missed + samples.len()).max(1) as f64;
    if percent > limits.max("missed_percent") {
        unseen.push(format!("{missed} samples missed ({percent:.1} %)"));
    }
    rows.push(Row { key: "missed_percent", value: (percent * 10.0).round() / 10.0, bad: None });
    Verdict {
        rows,
        unseen,
        samples: samples.len(),
        missed,
        longest_gap_s,
        seconds: last_t.saturating_sub(plan.start).min(plan.seconds),
        reset: reset_seen(records, &samples),
    }
}

/// The temperatures of the run (#860), a line per sensor: from the samples, and what the badge kept since its start.
fn heat(records: &[Json]) -> String {
    let mut seen: Vec<(String, f64, f64, f64, f64)> = Vec::new();
    for s in samples(records) {
        let Some(Json::Arr(list)) = s.get("heat") else { continue };
        for h in list {
            let (name, mc) = (text(h, "sensor").to_string(), num(h, "mc"));
            let at = seen.iter().position(|x| x.0 == name).unwrap_or_else(|| {
                seen.push((name, mc, mc, 0.0, 0.0));
                seen.len() - 1
            });
            let x = &mut seen[at];
            // 0: the sensor did not answer at that moment
            if mc != 0.0 {
                (x.1, x.2) = if x.1 == 0.0 { (mc, mc) } else { (x.1.min(mc), x.2.max(mc)) };
            }
            (x.3, x.4) = (x.3.max(num(h, "peak_mc")), x.4.max(num(h, "rise_mc")));
        }
    }
    let c = |mc: f64| format!("{:.1}", mc / 1000.0);
    let line = |x: &(String, f64, f64, f64, f64)| {
        format!(
            "- {}: {} to {} °C in the samples, highest {} °C, steepest rise that the limit counts {} K in a minute\n",
            x.0,
            c(x.1),
            c(x.2),
            c(x.3),
            c(x.4)
        )
    };
    match seen.len() {
        0 => String::new(),
        _ => format!("\n## Temperature\n\n{}", seen.iter().map(line).collect::<String>()),
    }
}

/// The page for `perf/results/` (run 5).
pub fn page(records: &[Json], v: &Verdict, limits: &Limits, conditions: &[(String, String)]) -> String {
    let start = records.first().cloned().unwrap_or(Json::Null);
    let first = samples(records).first().copied().cloned().unwrap_or(Json::Null);
    let plan = plan(records);
    let mut s = format!("# Soak run (#663): {}\n\n", v.outcome().name());
    s += &format!("- bench commit: {}\n- badge build: {}\n", text(&start, "commit"), text(&first, "build"));
    if let Some(p) = &plan {
        let app = p.app.as_deref().unwrap_or("none: no app was started or stopped");
        s += &format!("- planned {} s, one sample every {} s, app: {app}\n", p.seconds, p.every);
    }
    s += &format!(
        "- ran {} s: {} samples, {} missed, longest time without one {} s\n",
        v.seconds, v.samples, v.missed, v.longest_gap_s
    );
    for (k, val) in report::with_reset(conditions.to_vec(), report::RESET_NONE) {
        s += &format!("- {k}: {val}\n");
    }
    s += "\n| check | expected | measured before | limit | this run | |\n|---|---|---|---|---|---|\n";
    for r in &v.rows {
        let l = limits.0.get(r.key);
        let cell = |f: fn(&Limit) -> String| l.map_or("-".to_string(), f);
        s += &format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            r.key,
            cell(|l| l.expected.to_string()),
            cell(|l| l.measured.clone()),
            l.map_or_else(|| (MISSED_IN_A_ROW - 1).to_string(), |l| l.max.to_string()),
            r.value,
            if r.bad.is_some() { "over" } else { "ok" }
        );
    }
    s += &heat(records);
    let problems = v.problems();
    if !problems.is_empty() {
        s += "\n## Problems\n\n";
        for p in problems {
            s += &format!("- {p}\n");
        }
    }
    s + "\n## Not covered\n\n- stack high-water: the console has no words for it\n\
- power cycles: a soak starts from whatever boot the badge is on\n\
- the loop time is seen as the watchdog's feed age at each sample only\n"
}
