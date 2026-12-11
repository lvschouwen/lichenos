//! `analyze <log>` and `diff <before> <after>` (#857, slice 1): the offline reading of a saved badge log (a capture, the
//! serial logger's file) as one compact summary, as text or JSON. Host only; it opens no serial port and sends nothing.
//!
//! What it does not do is call anything healthy: a log with no error lines says "no findings", and what the log cannot
//! show (no banner, no C6 record, no `kernel ready`, a cut last line, lines it does not recognise) is named under
//! `evidence`. The raw lines stay the evidence: every count here has its lines in the file. The source-derived catalog
//! of the log formats (the rest of #857) will replace the small recogniser below; until then a line it does not know is
//! an `unknown` line, counted and sampled, never skipped silently.
use crate::json::Json;
use crate::logparse;
use std::collections::BTreeMap;

/// The longest line kept in a sample or an error entry.
const SAMPLE_LEN: usize = 120;
const SAMPLES: usize = 8;
/// Most distinct error patterns listed; the count of the rest is kept.
const ERRORS_MAX: usize = 40;

/// A stamped record's processor and uptime (#779: `[ s.us] p4.0 ` before the text).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stamp {
    pub cpu: &'static str,
    pub secs: f64,
}

/// `[   1.248709] p4.0 text` -> the stamp and the text; None for any other line.
pub fn stamp(line: &str) -> Option<(Stamp, &str)> {
    let rest = line.strip_prefix('[')?;
    let (time, rest) = rest.split_once(']')?;
    let (s, us) = time.trim().split_once('.')?;
    if us.len() != 6 || !s.bytes().all(|b| b.is_ascii_digit()) || !us.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let rest = rest.strip_prefix(' ')?;
    let (cpu, text) = rest.split_once(' ').unwrap_or((rest, ""));
    let cpu = match cpu {
        "p4.0" => "p4.0",
        "p4.1" => "p4.1",
        "c6" => "c6",
        _ => return None,
    };
    let secs = s.parse::<f64>().ok()? + us.parse::<f64>().ok()? / 1e6;
    Some((Stamp { cpu, secs }, text.trim_start()))
}

/// The serial logger's own `HH:MM:SS ` prefix, when a line has one.
fn strip_clock(line: &str) -> &str {
    let b = line.as_bytes();
    if b.len() > 9
        && b[2] == b':'
        && b[5] == b':'
        && b[8] == b' '
        && [0, 1, 3, 4, 6, 7].iter().all(|&i| b[i].is_ascii_digit())
    {
        &line[9..]
    } else {
        line
    }
}

fn is_rom_noise(l: &str) -> bool {
    [
        "ESP-ROM:",
        "rst:0x",
        "Connecting",
        "Detecting chip",
        "load:0x",
        "entry 0x",
        "SPI mode:",
        "Build:",
        "Chip is",
        "Features:",
        "Crystal is",
        "MAC:",
        "Hard resetting",
        "Uploading",
        "Changing baud",
        "Running stub",
    ]
    .iter()
    .any(|p| l.starts_with(p))
}

/// A line that reports something wrong, by the words the firmware uses (`err reason=`, `failed`, `fault`, `timeout`...).
/// A reply's `err reason=` counts: it is the console's refusal.
pub fn is_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.starts_with("err ")
        || t.contains(" err reason=")
        || t.contains("fail")
        || t.contains("fault")
        || t.contains("panic")
        || t.contains("timed out")
        || t.contains("timeout")
        || t.contains("refused")
        || t.contains("error")
        || t.contains("warn")
        || t.contains("watchdog")
        || t.contains("corrupt")
        || t.contains("dropped")
        || t.contains("truncated")
}

/// Digit runs and hex words as `#`, so the same message with other numbers collapses into one entry.
pub fn normalize(text: &str) -> String {
    let mut out = String::new();
    let mut prev_hash = false;
    for c in text.chars() {
        if c.is_ascii_digit() {
            if !prev_hash {
                out.push('#');
            }
            prev_hash = true;
        } else {
            out.push(c);
            prev_hash = false;
        }
    }
    out
}

fn clip(s: &str) -> String {
    s.chars().take(SAMPLE_LEN).collect()
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct CpuStat {
    pub records: u32,
    pub first_s: f64,
    pub last_s: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ErrorEntry {
    pub count: u32,
    pub pattern: String,
    pub first_line: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub name: String,
    pub total: u64,
    pub used: u64,
    pub peak: u64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub lines: u32,
    pub host_notes: u32,
    pub banners: u32,
    pub build_id: String,
    pub platform: String,
    pub rom_resets: u32,
    pub cpus: BTreeMap<&'static str, CpuStat>,
    pub ready_s: Option<f64>,
    pub boot_slot: Option<String>,
    pub crashes: Vec<String>,
    pub errors: Vec<ErrorEntry>,
    pub errors_beyond: u32,
    pub pools: Vec<Pool>,
    pub perf_lines: u32,
    pub checks_failed: Vec<String>,
    pub console_replies: u32,
    pub unknown: u32,
    pub unknown_samples: Vec<String>,
    pub unstamped_records: u32,
    pub time_backwards: u32,
    pub truncated_last_line: bool,
}

fn kv(text: &str, key: &str) -> Option<u64> {
    let at = text.find(&format!("{key}="))?;
    text[at + key.len() + 1..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Whether a stamped record's text opens with a subsystem prefix (`kernel: `, `psram: `, `[c1 rogue] `): the shape every
/// firmware record has (#779 and the Linux-style log). A record without one is an unknown line.
fn has_subsystem(text: &str) -> bool {
    match text.split_once(": ") {
        Some((p, _)) => {
            !p.is_empty()
                && p.len() <= 24
                && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b" _-.".contains(&b))
        }
        None => text.starts_with("[c") || text.starts_with("kernel ready"),
    }
}

fn console_reply(text: &str) -> bool {
    [
        "fw: ",
        "boot slot=",
        "up ",
        "mem ",
        "pool name=",
        "ok",
        "err reason=",
        "ps ",
        "ver ",
        "p4up ",
        "c6up ",
        "fs ",
        "c6link ",
        "svckill ",
        "setting ",
        "time ",
        "key ",
        "power ",
    ]
    .iter()
    .any(|p| text.starts_with(p))
}

/// The summary of a log's text.
pub fn analyze(text: &str) -> Summary {
    let mut s = Summary::default();
    let mut errors: BTreeMap<String, ErrorEntry> = BTreeMap::new();
    let mut last_cpu_time: BTreeMap<&'static str, f64> = BTreeMap::new();
    let all = logparse::strip_ansi(&text.replace('\r', "\n"));
    s.truncated_last_line = !all.is_empty() && !all.ends_with('\n');
    for raw in all.split('\n') {
        let raw = strip_clock(raw.trim());
        if raw.is_empty() {
            continue;
        }
        s.lines += 1;
        if raw.starts_with("--- ") {
            s.host_notes += 1;
            continue;
        }
        let (st, body) = match stamp(raw) {
            Some((st, b)) => (Some(st), b),
            None => (None, raw),
        };
        if let Some(st) = st {
            let e = s.cpus.entry(st.cpu).or_insert(CpuStat { records: 0, first_s: st.secs, last_s: st.secs });
            e.records += 1;
            e.last_s = st.secs;
            if let Some(prev) = last_cpu_time.insert(st.cpu, st.secs) {
                // a reset starts the clock again: the banner after it is the explanation, anything else is odd
                if st.secs + 0.5 < prev && !body.contains("lichen-v3 ") {
                    s.time_backwards += 1;
                }
            }
        }
        if let Some(at) = body.find("lichen-v3 ") {
            let mut w = body[at + 10..].split_whitespace();
            if let (Some(b), Some("platform"), Some(p)) = (w.next(), w.next(), w.next()) {
                (s.banners, s.build_id, s.platform) = (s.banners + 1, b.into(), p.into());
                continue;
            }
        }
        if is_rom_noise(body) {
            if body.starts_with("rst:0x") {
                s.rom_resets += 1;
            }
            continue;
        }
        if logparse::is_crash(body) {
            s.crashes.push(clip(body));
            continue;
        }
        if body.starts_with("kernel ready") {
            s.ready_s = s.ready_s.or(st.map(|x| x.secs));
        }
        if let Some(rest) = body.strip_prefix("boot slot=") {
            s.boot_slot = Some(rest.split_whitespace().next().unwrap_or("").to_string());
        }
        if body.starts_with("PERF ") {
            s.perf_lines += 1;
            continue;
        }
        if let Some(c) = body.strip_prefix("CHECK ") {
            if c.split(' ').nth(1) == Some("FAIL") {
                s.checks_failed.push(clip(c));
            }
            continue;
        }
        if body.starts_with("pool name=") {
            let name = body.split_whitespace().nth(1).and_then(|w| w.strip_prefix("name=")).unwrap_or("?").to_string();
            let p = Pool {
                name,
                total: kv(body, "total").unwrap_or(0),
                used: kv(body, "used").unwrap_or(0),
                peak: kv(body, "peak").unwrap_or(0),
            };
            match s.pools.iter_mut().find(|q| q.name == p.name) {
                Some(q) => *q = p,
                None => s.pools.push(p),
            }
            s.console_replies += 1;
            continue;
        }
        if is_error(body) {
            let e = errors.entry(normalize(body)).or_insert_with(|| ErrorEntry {
                count: 0,
                pattern: clip(&normalize(body)),
                first_line: clip(raw),
            });
            e.count += 1;
            continue;
        }
        if console_reply(body) {
            s.console_replies += 1;
            continue;
        }
        if st.is_some() && has_subsystem(body) {
            continue; // a recognised kernel or service record
        }
        if st.is_none() {
            s.unstamped_records += 1;
        }
        s.unknown += 1;
        if s.unknown_samples.len() < SAMPLES {
            s.unknown_samples.push(clip(raw));
        }
    }
    let mut list: Vec<ErrorEntry> = errors.into_values().collect();
    list.sort_by(|a, b| b.count.cmp(&a.count).then(a.pattern.cmp(&b.pattern)));
    if list.len() > ERRORS_MAX {
        s.errors_beyond = list.drain(ERRORS_MAX..).map(|e| e.count).sum();
    }
    s.errors = list;
    s
}

impl Summary {
    /// What the log cannot show; each is a gap in the evidence, not a finding about the badge.
    pub fn missing(&self) -> Vec<String> {
        let mut m = Vec::new();
        if self.banners == 0 {
            m.push("no boot banner (the log starts after the boot, or is not a badge log)".to_string());
        }
        if self.ready_s.is_none() {
            m.push("no `kernel ready` line (a boot that did not finish, or a log that was cut)".to_string());
        }
        if !self.cpus.contains_key("p4.0") {
            m.push("no stamped P4 record (core 0)".to_string());
        }
        if !self.cpus.contains_key("c6") {
            m.push("no C6 record: the radio coprocessor is not covered by this log".to_string());
        }
        if self.truncated_last_line {
            m.push("the last line has no line end (cut)".to_string());
        }
        if self.unknown > 0 {
            m.push(format!("{} line(s) this tool does not recognise", self.unknown));
        }
        if self.time_backwards > 0 {
            m.push(format!(
                "{} stamp(s) went backwards without a banner (lost records or a reset)",
                self.time_backwards
            ));
        }
        m
    }

    /// `crash` > `errors` > `incomplete` > `no_findings`. Never "healthy": a log without findings is only that.
    pub fn verdict(&self) -> &'static str {
        if !self.crashes.is_empty() {
            "crash"
        } else if !self.errors.is_empty() || !self.checks_failed.is_empty() {
            "errors"
        } else if !self.missing().is_empty() {
            "incomplete"
        } else {
            "no_findings"
        }
    }

    pub fn to_json(&self, source: &str) -> Json {
        let n = |v: u32| Json::Num(f64::from(v));
        let strs = |v: &[String]| Json::Arr(v.iter().map(Json::str).collect());
        Json::obj(vec![
            ("source", Json::str(source)),
            ("verdict", Json::str(self.verdict())),
            ("note", Json::str("a verdict of no_findings means the log holds no error line this tool knows; it is not a health statement")),
            ("lines", n(self.lines)),
            ("host_notes", n(self.host_notes)),
            (
                "boot",
                Json::obj(vec![
                    ("banners", n(self.banners)),
                    ("build_id", Json::str(&self.build_id)),
                    ("platform", Json::str(&self.platform)),
                    ("rom_resets", n(self.rom_resets)),
                    ("kernel_ready_s", self.ready_s.map_or(Json::Null, Json::Num)),
                    ("boot_slot", self.boot_slot.as_ref().map_or(Json::Null, Json::str)),
                ]),
            ),
            (
                "cpus",
                Json::Obj(
                    self.cpus
                        .iter()
                        .map(|(k, c)| {
                            (k.to_string(), Json::obj(vec![("records", n(c.records)), ("first_s", Json::Num(c.first_s)), ("last_s", Json::Num(c.last_s))]))
                        })
                        .collect(),
                ),
            ),
            ("crashes", strs(&self.crashes)),
            ("checks_failed", strs(&self.checks_failed)),
            (
                "errors",
                Json::Arr(
                    self.errors
                        .iter()
                        .map(|e| Json::obj(vec![("count", n(e.count)), ("pattern", Json::str(&e.pattern)), ("first_line", Json::str(&e.first_line))]))
                        .collect(),
                ),
            ),
            ("errors_beyond_list", n(self.errors_beyond)),
            (
                "memory",
                Json::Arr(
                    self.pools
                        .iter()
                        .map(|p| {
                            Json::obj(vec![
                                ("pool", Json::str(&p.name)),
                                ("total", Json::Num(p.total as f64)),
                                ("used", Json::Num(p.used as f64)),
                                ("peak", Json::Num(p.peak as f64)),
                                ("headroom", Json::Num(p.total.saturating_sub(p.peak) as f64)),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("perf_lines", n(self.perf_lines)),
            ("console_replies", n(self.console_replies)),
            (
                "evidence",
                Json::obj(vec![
                    ("missing", strs(&self.missing())),
                    ("unknown_lines", n(self.unknown)),
                    ("unknown_samples", strs(&self.unknown_samples)),
                    ("unstamped_records", n(self.unstamped_records)),
                    ("stamps_backwards", n(self.time_backwards)),
                    ("truncated_last_line", Json::Bool(self.truncated_last_line)),
                ]),
            ),
        ])
    }

    /// A few lines for a person or an agent reading the terminal.
    pub fn to_text(&self, source: &str) -> String {
        let mut o = format!("analyze {source}: {} lines, verdict {}\n", self.lines, self.verdict());
        o += &format!(
            "  boot: build {} platform {} banners {} rom resets {} ready {} slot {}\n",
            if self.build_id.is_empty() { "?" } else { &self.build_id },
            if self.platform.is_empty() { "?" } else { &self.platform },
            self.banners,
            self.rom_resets,
            self.ready_s.map_or("?".to_string(), |s| format!("{s:.3} s")),
            self.boot_slot.as_deref().unwrap_or("?"),
        );
        for (k, c) in &self.cpus {
            o += &format!("  {k}: {} records, {:.3} .. {:.3} s\n", c.records, c.first_s, c.last_s);
        }
        for c in &self.crashes {
            o += &format!("  CRASH {c}\n");
        }
        for c in &self.checks_failed {
            o += &format!("  CHECK FAIL {c}\n");
        }
        for e in &self.errors {
            o += &format!("  {}x {}\n", e.count, e.first_line);
        }
        if self.errors_beyond > 0 {
            o += &format!("  ... {} more error lines in patterns beyond the list\n", self.errors_beyond);
        }
        for p in &self.pools {
            o += &format!(
                "  memory {}: used {} peak {} of {} (headroom {})\n",
                p.name,
                p.used,
                p.peak,
                p.total,
                p.total.saturating_sub(p.peak)
            );
        }
        for m in self.missing() {
            o += &format!("  MISSING {m}\n");
        }
        for u in &self.unknown_samples {
            o += &format!("  unknown: {u}\n");
        }
        o
    }
}

/// What changed from `a` to `b`, as lines; empty when nothing the summary holds differs.
pub fn diff(a: &Summary, b: &Summary) -> Vec<String> {
    let mut d = Vec::new();
    let mut note = |what: &str, x: String, y: String| {
        if x != y {
            d.push(format!("{what}: {x} -> {y}"));
        }
    };
    note("build", a.build_id.clone(), b.build_id.clone());
    note("verdict", a.verdict().into(), b.verdict().into());
    note("crashes", a.crashes.len().to_string(), b.crashes.len().to_string());
    note("boot slot", format!("{:?}", a.boot_slot), format!("{:?}", b.boot_slot));
    note("rom resets", a.rom_resets.to_string(), b.rom_resets.to_string());
    note("kernel ready", format!("{:?}", a.ready_s), format!("{:?}", b.ready_s));
    note("unknown lines", a.unknown.to_string(), b.unknown.to_string());
    let ec = |s: &Summary| -> BTreeMap<String, u32> { s.errors.iter().map(|e| (e.pattern.clone(), e.count)).collect() };
    let (ea, eb) = (ec(a), ec(b));
    for (p, n) in &eb {
        match ea.get(p) {
            None => d.push(format!("new error x{n}: {p}")),
            Some(m) if m != n => d.push(format!("error count {m} -> {n}: {p}")),
            _ => {}
        }
    }
    for (p, n) in &ea {
        if !eb.contains_key(p) {
            d.push(format!("error gone (was x{n}): {p}"));
        }
    }
    for pb in &b.pools {
        match a.pools.iter().find(|p| p.name == pb.name) {
            Some(pa) if pa.used != pb.used || pa.peak != pb.peak => {
                d.push(format!("memory {}: used {} -> {}, peak {} -> {}", pb.name, pa.used, pb.used, pa.peak, pb.peak))
            }
            None => d.push(format!("memory {}: appears (used {})", pb.name, pb.used)),
            _ => {}
        }
    }
    let (ma, mb) = (a.missing(), b.missing());
    for m in &mb {
        if !ma.contains(m) {
            d.push(format!("new gap: {m}"));
        }
    }
    for m in &ma {
        if !mb.contains(m) {
            d.push(format!("gap closed: {m}"));
        }
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "\
ESP-ROM:esp32p4-eco2-20240710\n\
[     0.004512] p4.0 lichen-v3 db36835f platform esp32p4 abi 2 prod\n\
[     0.007722] p4.0 kernel: boot info a1=0x14\n\
[     0.008000] c6 link: up, link major 1\n\
[     3.765993] p4.0 kernel ready: 9 apps on core 1, core 0 serves\n\
[     3.800000] p4.0 boot slot=0 attempts 1\n\
[     4.000000] p4.0 pool name=psram total=33554432 used=1048576 peak=2097152\n";

    #[test]
    fn a_clean_log_has_no_findings_but_names_what_it_cannot_show() {
        let s = analyze(GOOD);
        assert_eq!((s.banners, s.build_id.as_str(), s.ready_s), (1, "db36835f", Some(3.765993)));
        assert_eq!(s.boot_slot.as_deref(), Some("0"));
        assert_eq!(s.cpus["p4.0"].records, 5);
        assert_eq!(s.cpus["c6"].records, 1);
        assert_eq!(s.pools, [Pool { name: "psram".into(), total: 33554432, used: 1048576, peak: 2097152 }]);
        assert!(s.errors.is_empty() && s.crashes.is_empty() && s.unknown == 0);
        assert_eq!(s.verdict(), "no_findings");
        let j = s.to_json("x.log").render_line();
        assert!(j.contains("\"verdict\": \"no_findings\"") && !j.contains("healthy\""), "{j}");
    }

    #[test]
    fn a_log_without_a_c6_record_or_a_ready_line_is_incomplete_not_fine() {
        let s = analyze("[     0.004512] p4.0 lichen-v3 abc platform esp32p4 abi 2 prod\n[     0.5] p4.0 kernel: x\n");
        assert_eq!(s.verdict(), "incomplete");
        let m = s.missing().join("\n");
        assert!(m.contains("no `kernel ready`") && m.contains("no C6 record"), "{m}");
        assert_eq!(analyze("").verdict(), "incomplete");
        assert!(analyze("[     1.000000] p4.0 kernel: cut").truncated_last_line);
    }

    #[test]
    fn errors_collapse_by_number_and_keep_their_count_and_first_line() {
        let log = format!(
            "{GOOD}[ 5.000001] p4.0 c6: link retry 1 failed\n[ 6.000001] p4.0 c6: link retry 2 failed\n[ 7.000001] p4.0 c6: link retry 13 failed\nerr reason=bad_byte\n"
        );
        let s = analyze(&log);
        assert_eq!(s.verdict(), "errors");
        let link = s.errors.iter().find(|e| e.pattern.contains("link retry")).unwrap();
        assert_eq!(link.count, 3);
        assert!(link.first_line.contains("retry 1 failed"));
        assert!(s.errors.iter().any(|e| e.first_line.contains("bad_byte")));
    }

    #[test]
    fn crashes_and_unknown_lines_are_named() {
        let log = format!("{GOOD}KERNEL PANIC: oops\nsome new line nobody taught this tool\n[     9.000000] p4.0 no-subsystem text here\n");
        let s = analyze(&log);
        assert_eq!(s.verdict(), "crash");
        assert_eq!(s.crashes, ["KERNEL PANIC: oops"]);
        assert_eq!(s.unknown, 2);
        assert!(s.unknown_samples[0].contains("nobody taught"));
        assert!(s.missing().iter().any(|m| m.contains("2 line(s)")));
    }

    #[test]
    fn serial_log_prefixes_notes_and_rom_resets_are_understood() {
        let log = "12:00:01 --- port open x\n12:00:02 [     0.1] p4.0 lichen-v3 a platform p abi 2 prod\n12:00:03 rst:0x3 (SW_SYS)\n12:00:04 [     0.1] p4.0 lichen-v3 b platform p abi 2 prod\n";
        let s = analyze(log);
        // "[     0.1]" has no six digit fraction: not a stamped record, so the banner is found in the raw line
        assert_eq!((s.host_notes, s.banners, s.rom_resets, s.build_id.as_str()), (1, 2, 1, "b"));
        assert_eq!(stamp("[     0.004512] p4.1 [c1 w] x").map(|(s, t)| (s.cpu, t)), Some(("p4.1", "[c1 w] x")));
        assert!(stamp("[ 1.2] p4.0 x").is_none() && stamp("[ 1.234567] cpu9 x").is_none());
    }

    #[test]
    fn a_stamp_going_backwards_without_a_banner_is_reported() {
        let log = "[     9.000000] p4.0 kernel: a\n[     2.000000] p4.0 kernel: b\n[     0.001000] p4.0 lichen-v3 x platform p abi 2 prod\n";
        assert_eq!(analyze(log).time_backwards, 1);
    }

    #[test]
    fn diff_names_new_gone_and_changed() {
        let a = analyze(GOOD);
        let b = analyze(
            &GOOD
                .replace("used=1048576", "used=3000000")
                .replace("db36835f", "feedbeef")
                .to_string()
                .replace("kernel ready", "kernel starting"),
        );
        let b = analyze(&format!("{}[ 8.0] p4.0 c6: link retry 3 failed\n", b_text(&b)));
        let d = diff(&a, &b);
        assert!(d.iter().any(|l| l.starts_with("build: db36835f -> feedbeef")), "{d:?}");
        assert!(d.iter().any(|l| l.contains("memory psram: used 1048576 -> 3000000")), "{d:?}");
        assert!(d.iter().any(|l| l.starts_with("new gap:") && l.contains("kernel ready")), "{d:?}");
        assert!(diff(&a, &a).is_empty());
    }

    fn b_text(_s: &Summary) -> String {
        GOOD.replace("used=1048576", "used=3000000")
            .replace("db36835f", "feedbeef")
            .replace("kernel ready", "kernel starting")
    }
}
