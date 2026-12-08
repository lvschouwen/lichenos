//! The v3 perf report (port of `v3/tools/perf_report.py`, #643): PERF lines from a run log, compared with v2 and the
//! targets in `v3/perf/targets.toml`, ratcheted against `best.toml`.
//!
//! PERF grammar: `PERF <metric.dotted> key=value ...`, plain numbers, the unit in the key name. Exit 0 ok, 1 a
//! ratcheted metric is worse than its recorded best beyond its tolerance, 2 bad input.
use crate::json::Json;
use crate::minitoml::{self, Table, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_TOL: f64 = 5.0;
pub type Measured = BTreeMap<String, BTreeMap<String, f64>>;

pub fn perf_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../perf"))
}

fn is_num(v: &str) -> bool {
    let d = v.strip_prefix('-').unwrap_or(v);
    let (int, frac) = d.split_once('.').map_or((d, None), |(a, b)| (a, Some(b)));
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

fn word_ok(w: &str, extra: u8) -> bool {
    !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == extra)
}

/// One PERF line: (metric, [(key, value)]); None when the line is not well formed.
fn perf_line(line: &str) -> Option<(String, Vec<(String, String)>)> {
    let mut s = boot_core::logstamp::strip(line.trim());
    if let Some(r) = s.strip_prefix('[') {
        s = r.split_once(']')?.1.trim_start(); // a `[stamp]` prefix
    }
    let mut w = s.split_whitespace();
    (w.next()? == "PERF").then_some(())?;
    let metric = w.next().filter(|m| word_ok(m, b'.'))?;
    let pairs = w
        .map(|p| {
            p.split_once('=').filter(|(k, v)| word_ok(k, b'_') && !v.is_empty()).map(|(k, v)| (k.into(), v.into()))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((metric.to_string(), pairs))
}

/// ({metric: {key: value}}, warnings). A later line for the same metric replaces an earlier one.
pub fn parse_log(text: &str) -> (Measured, Vec<String>) {
    let mut out = Measured::new();
    let mut warn = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        if !raw.contains("PERF ") {
            continue;
        }
        let Some((metric, pairs)) = perf_line(raw.trim_end_matches('\r')) else {
            warn.push(format!("line {}: not a PERF line: {}", n + 1, raw.trim().chars().take(60).collect::<String>()));
            continue;
        };
        let mut vals = BTreeMap::new();
        for (k, v) in pairs {
            match v.parse::<f64>() {
                Ok(x) if is_num(&v) => {
                    vals.insert(k, x);
                }
                _ => warn.push(format!("line {}: {metric} {k}={v} is not a number", n + 1)),
            }
        }
        if !vals.is_empty() {
            out.insert(metric, vals);
        }
    }
    (out, warn)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub key: String,
    pub lower_better: bool,
    pub v2: Option<f64>,
    pub target: Option<f64>,
    pub stretch: Option<f64>,
    /// An interim goal short of the target (#689: gfx.fps 30 before 60).
    pub milestone: Option<f64>,
    pub ratchet: bool,
    pub tol: f64,
    /// Not measured on a real boot yet (`pending = true`, no target): reported as "no target yet", never pass or fail.
    pub pending: bool,
}

pub fn targets(t: &Table) -> Result<BTreeMap<String, Target>, String> {
    let mut out = BTreeMap::new();
    for (name, v) in t {
        let m = v.as_table().ok_or_else(|| format!("{name} is not a table"))?;
        let key = m.get("key").and_then(Value::as_str).ok_or_else(|| format!("{name}: no key"))?;
        let lower_better = match m.get("direction").and_then(Value::as_str) {
            Some("lower") => true,
            Some("higher") => false,
            _ => return Err(format!("{name}: direction is not lower or higher")),
        };
        let num = |k: &str| m.get(k).and_then(Value::as_num);
        let v2 = num("v2");
        let target = num("target").or_else(|| Some(v2? * (1.0 + num("target_pct")? / 100.0)));
        let ratchet = matches!(m.get("ratchet"), Some(Value::Bool(true)));
        let pending = matches!(m.get("pending"), Some(Value::Bool(true)));
        if pending && (m.contains_key("target") || m.contains_key("target_pct")) {
            return Err(format!(
                "{name}: pending = true with a target (a pending metric has none until it is measured)"
            ));
        }
        out.insert(
            name.clone(),
            Target {
                key: key.into(),
                lower_better,
                v2,
                target,
                stretch: num("stretch"),
                milestone: num("milestone"),
                ratchet,
                tol: num("tolerance_pct").unwrap_or(DEFAULT_TOL),
                pending,
            },
        );
    }
    Ok(out)
}

/// best.toml's `[best."name"] value, build`.
pub fn best(t: &Table) -> BTreeMap<String, (f64, String)> {
    let Some(b) = t.get("best").and_then(Value::as_table) else { return BTreeMap::new() };
    b.iter()
        .filter_map(|(k, v)| {
            let m = v.as_table()?;
            Some((
                k.clone(),
                (m.get("value")?.as_num()?, m.get("build").and_then(Value::as_str).unwrap_or("").to_string()),
            ))
        })
        .collect()
}

fn worse(lower_better: bool, a: f64, b: f64) -> bool {
    if lower_better {
        a > b
    } else {
        a < b
    }
}

fn beyond_tolerance(lower_better: bool, now: f64, best: f64, tol_pct: f64) -> bool {
    worse(lower_better, now, best) && (now - best).abs() > best.abs() * tol_pct / 100.0 + 1e-12
}

fn status_of(t: &Target, value: Option<f64>) -> &'static str {
    let Some(v) = value else { return "-" };
    if t.pending {
        return "no target yet";
    }
    let Some(tgt) = t.target else { return "no-target" };
    if t.stretch.is_some_and(|s| !worse(t.lower_better, v, s)) {
        return "stretch";
    }
    if !worse(t.lower_better, v, tgt) {
        "ok"
    } else if t.milestone.is_some_and(|m| !worse(t.lower_better, v, m)) {
        "milestone"
    } else {
        "miss"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub metric: String,
    pub key: String,
    pub v2: Option<f64>,
    pub v3: Option<f64>,
    pub target: Option<f64>,
    pub delta_pct: Option<f64>,
    pub status: String,
    pub commit: String,
}

/// Rows and regressions. Unmeasured metrics are skipped, never failed.
pub fn evaluate(
    targets: &BTreeMap<String, Target>,
    best: &BTreeMap<String, (f64, String)>,
    measured: &Measured,
    build: &str,
) -> (Vec<Row>, Vec<String>) {
    let mut rows = Vec::new();
    let mut regress = Vec::new();
    for (name, t) in targets {
        let got = measured.get(name).and_then(|m| m.get(&t.key)).copied();
        let delta_pct = match (got, t.v2) {
            (Some(g), Some(v2)) if v2 != 0.0 => Some((g - v2) / v2.abs() * 100.0),
            _ => None,
        };
        let mut status = status_of(t, got).to_string();
        if let (Some(g), true, Some((b, _))) = (got, t.ratchet, best.get(name)) {
            if beyond_tolerance(t.lower_better, g, *b, t.tol) {
                status = "REGRESS".into();
                regress.push(format!("{name}: {} is worse than best {} (tolerance {}%)", g, b, t.tol));
            }
        }
        rows.push(Row {
            metric: name.clone(),
            key: t.key.clone(),
            v2: t.v2,
            v3: got,
            target: t.target,
            delta_pct,
            status,
            commit: if got.is_some() { build.into() } else { "-".into() },
        });
    }
    (rows, regress)
}

/// A ratcheted value replaces best only when strictly better.
pub fn improve_best(
    targets: &BTreeMap<String, Target>,
    best: &BTreeMap<String, (f64, String)>,
    measured: &Measured,
    build: &str,
) -> BTreeMap<String, (f64, String)> {
    let mut new = best.clone();
    for (name, t) in targets {
        let Some(got) = measured.get(name).and_then(|m| m.get(&t.key)).copied() else { continue };
        if !t.ratchet || !got.is_finite() {
            continue;
        }
        if new.get(name).is_none_or(|(cur, _)| worse(t.lower_better, *cur, got)) {
            new.insert(name.clone(), (got, build.into()));
        }
    }
    new
}

pub fn fmt(v: Option<f64>) -> String {
    match v {
        None => "-".into(),
        Some(x) if x.fract() == 0.0 => format!("{}", x as i64),
        Some(x) => {
            let s = format!("{x:.2}");
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        }
    }
}

pub fn table(rows: &[Row]) -> String {
    let head: Vec<String> = ["metric", "v2", "v3", "target", "d% vs v2", "status", "commit"].map(String::from).to_vec();
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let v2 = if r.v2.is_none() { "todo".to_string() } else { fmt(r.v2) };
            let d = r.delta_pct.map_or("-".into(), |d| format!("{d:+.1}"));
            vec![format!("{}.{}", r.metric, r.key), v2, fmt(r.v3), fmt(r.target), d, r.status.clone(), r.commit.clone()]
        })
        .collect();
    let all: Vec<&Vec<String>> = std::iter::once(&head).chain(body.iter()).collect();
    let w: Vec<usize> = (0..head.len()).map(|i| all.iter().map(|r| r[i].len()).max().unwrap_or(0)).collect();
    let line = |c: &[String]| {
        c.iter()
            .enumerate()
            .map(|(i, s)| format!("{s:<0$}", w[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let dashes: Vec<String> = w.iter().map(|n| "-".repeat(*n)).collect();
    let mut out = vec![line(&head), line(&dashes)];
    out.extend(body.iter().map(|b| line(b)));
    out.join("\n")
}

pub fn render_best(best: &BTreeMap<String, (f64, String)>) -> String {
    let mut s = String::from(
        "# Best measured value per ratcheted metric (#643). Only `lichen-bench perf --update-best` writes it, and only\n\
         # when a value improves. Entry shape: [best.\"name\"] value = <number>, build = \"<id>\".\n",
    );
    for (name, (v, b)) in best {
        let v = if v.fract() == 0.0 && v.abs() < 1e15 { format!("{v:.1}") } else { format!("{v}") };
        s.push_str(&format!("\n[best.{}]\nvalue = {v}\nbuild = {}\n", minitoml::quote(name), minitoml::quote(b)));
    }
    s
}

pub fn metrics_json(m: &Measured) -> Json {
    Json::Obj(
        m.iter()
            .map(|(k, vals)| (k.clone(), Json::Obj(vals.iter().map(|(k, v)| (k.clone(), Json::Num(*v))).collect())))
            .collect(),
    )
}

pub fn measured_json(build: &str, m: &Measured) -> Json {
    Json::obj(vec![("build", Json::str(build)), ("metrics", metrics_json(m))])
}

/// `[A-Za-z0-9._-]+` as in the Python tool, and not starting with a dot (no `.`, `..` or hidden result files).
pub fn valid_build(b: &str) -> bool {
    !b.is_empty() && !b.starts_with('.') && b.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

pub struct PerfOutcome {
    pub table: String,
    pub unknown: Vec<String>,
    pub warnings: Vec<String>,
    pub regressions: Vec<String>,
}

/// The whole `perf` subcommand against a perf directory (targets.toml, best.toml, results/).
pub fn run(dir: &Path, log: &str, build: &str, update_best: bool) -> Result<PerfOutcome, String> {
    if !valid_build(build) {
        return Err("bad --build id".into());
    }
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).map_err(|e| format!("{f}: {e}"));
    let tg_text = read("targets.toml")?;
    let tg = targets(&minitoml::parse(&tg_text).map_err(|e| format!("targets.toml: {e}"))?)?;
    let bs = best(&minitoml::parse(&read("best.toml")?).map_err(|e| format!("best.toml: {e}"))?);
    let (measured, warnings) = parse_log(log);
    let (mut rows, regressions) = evaluate(&tg, &bs, &measured, build);
    // the table follows targets.toml's order, as the Python tool's did
    rows.sort_by_key(|r| tg_text.find(&format!("[{}]", minitoml::quote(&r.metric))).unwrap_or(usize::MAX));
    let results = dir.join("results");
    std::fs::create_dir_all(&results).map_err(|e| format!("results/: {e}"))?;
    std::fs::write(results.join(format!("{build}.json")), measured_json(build, &measured).render())
        .map_err(|e| format!("results: {e}"))?;
    if update_best && regressions.is_empty() {
        std::fs::write(dir.join("best.toml"), render_best(&improve_best(&tg, &bs, &measured, build)))
            .map_err(|e| format!("best.toml: {e}"))?;
    }
    let unknown = measured.keys().filter(|k| !tg.contains_key(*k)).cloned().collect();
    Ok(PerfOutcome { table: table(&rows), unknown, warnings, regressions })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGETS: &str = "\n[\"syscall.local\"]\nkey = \"p95_us\"\ndirection = \"lower\"\nv2 = \"todo\"\ntarget = 10\nstretch = 2\n\
        ratchet = true\ntolerance_pct = 10\n\n[\"mem.dma_free\"]\nkey = \"bytes\"\ndirection = \"higher\"\nv2 = 100\ntarget = 125\n\
        ratchet = true\n\n[\"boot.first_frame\"]\nkey = \"ms\"\ndirection = \"lower\"\nv2 = 1000\ntarget_pct = -50\nratchet = false\n";

    fn t() -> BTreeMap<String, Target> {
        targets(&minitoml::parse(TARGETS).unwrap()).unwrap()
    }

    fn m(pairs: &[(&str, &str, f64)]) -> Measured {
        let mut out = Measured::new();
        for (metric, k, v) in pairs {
            out.entry(metric.to_string()).or_default().insert(k.to_string(), *v);
        }
        out
    }

    fn rows(measured: &Measured, best: &[(&str, f64)]) -> (BTreeMap<String, Row>, Vec<String>) {
        let b = best.iter().map(|(k, v)| (k.to_string(), (*v, "a".to_string()))).collect();
        let (rows, reg) = evaluate(&t(), &b, measured, "b1");
        (rows.into_iter().map(|r| (r.metric.clone(), r)).collect(), reg)
    }

    #[test]
    fn lines() {
        let log = "noise\n[12] PERF syscall.local median_us=3.1 p95_us=4.8\nPERF a.b x=1 y=-2\nPERF bad x=1ms\nPERF a.b x=7\n";
        let (got, warn) = parse_log(log);
        assert_eq!(got["syscall.local"], BTreeMap::from([("median_us".into(), 3.1), ("p95_us".into(), 4.8)]));
        assert_eq!(got["a.b"], BTreeMap::from([("x".into(), 7.0)]), "the later line wins");
        assert!(!got.contains_key("bad"));
        assert_eq!(warn.len(), 1);
    }

    #[test]
    fn gfx_bench_underrun_line() {
        // #689: the gfx-bench underrun line as the kernel prints it now parses; the free-text tail the badge printed
        // at baefc4ec did not (the count was never recorded)
        let (u, w) = parse_log("PERF disp.underruns count=0 bench=0 sample_ms=500\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(u["disp.underruns"]["count"], 0.0);
        assert_eq!(u["disp.underruns"]["sample_ms"], 500.0);
        let (u, w) = parse_log("PERF disp.underruns count=0 bench=0 sample_ms=500 (counts are periods)\n");
        assert!(u.is_empty() && w.len() == 1 && w[0].contains("not a PERF line"), "{w:?}");
    }

    #[test]
    fn not_perf() {
        let (got, warn) = parse_log("PERFORMANCE fine\nsomething PERF x a=1\n");
        assert!(got.is_empty());
        assert_eq!(warn.len(), 1);
    }

    #[test]
    fn the_prefixed_perflab_twin_parses_identically() {
        let plain = parse_log(include_str!("../../tools/fixtures/perflab-smoke.log"));
        let twin = parse_log(include_str!("../../tools/fixtures/perflab-smoke-stamped.log"));
        assert!(twin.1.is_empty(), "{:?}", twin.1);
        assert_eq!(twin, plain);
        let (got, _) = parse_log("[    12.345678] p4.1 PERF syscall.local median_us=3.1\n");
        assert_eq!(got["syscall.local"]["median_us"], 3.1);
    }

    #[test]
    fn the_perflab_fixture_parses_without_warnings() {
        let (got, warn) = parse_log(include_str!("../../tools/fixtures/perflab-smoke.log"));
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(got["lab.mem.sram.seq_read"]["mb_s"], 638.38);
    }

    #[test]
    fn unmeasured_skipped() {
        let (r, reg) = rows(&Measured::new(), &[("syscall.local", 1.0)]);
        assert!(reg.is_empty());
        assert_eq!(r["syscall.local"].status, "-");
    }

    #[test]
    fn status_and_delta() {
        let (r, _) = rows(&m(&[("boot.first_frame", "ms", 400.0), ("syscall.local", "p95_us", 1.5)]), &[]);
        assert_eq!(r["boot.first_frame"].status, "ok", "target 500 from v2 1000");
        assert!((r["boot.first_frame"].delta_pct.unwrap() + 60.0).abs() < 1e-9);
        assert_eq!(r["syscall.local"].status, "stretch");
        assert_eq!(r["syscall.local"].delta_pct, None, "v2 todo");
        let (r, _) = rows(&m(&[("mem.dma_free", "bytes", 110.0)]), &[]);
        assert_eq!(r["mem.dma_free"].status, "miss");
    }

    #[test]
    fn milestone() {
        // #689 review L5: a target miss that meets the milestone says so; past the milestone it is a miss
        let t = |dir: &str, extra: &str| {
            let src = format!("[\"g\"]\nkey = \"fps\"\ndirection = \"{dir}\"\nv2 = \"todo\"\n{extra}\n");
            targets(&minitoml::parse(&src).unwrap()).unwrap().remove("g").unwrap()
        };
        let hi = t("higher", "target = 60\nmilestone = 30");
        assert_eq!(hi.milestone, Some(30.0));
        assert_eq!(status_of(&hi, Some(41.2)), "milestone");
        assert_eq!(status_of(&hi, Some(30.0)), "milestone");
        assert_eq!(status_of(&hi, Some(29.9)), "miss");
        assert_eq!(status_of(&hi, Some(60.0)), "ok");
        let lo = t("lower", "target = 16.7\nmilestone = 33.3");
        assert_eq!(status_of(&lo, Some(20.0)), "milestone");
        assert_eq!(status_of(&lo, Some(40.0)), "miss");
        assert_eq!(status_of(&t("higher", "target = 60"), Some(41.2)), "miss");
    }

    #[test]
    fn ratchet_lower() {
        let (_, reg) = rows(&m(&[("syscall.local", "p95_us", 4.4)]), &[("syscall.local", 4.0)]);
        assert!(reg.is_empty(), "exactly +10 %: inside the tolerance");
        let (r, reg) = rows(&m(&[("syscall.local", "p95_us", 4.5)]), &[("syscall.local", 4.0)]);
        assert_eq!(reg.len(), 1);
        assert_eq!(r["syscall.local"].status, "REGRESS");
    }

    #[test]
    fn ratchet_higher_default_tolerance() {
        let (_, reg) = rows(&m(&[("mem.dma_free", "bytes", 190.0)]), &[("mem.dma_free", 200.0)]);
        assert!(reg.is_empty());
        let (_, reg) = rows(&m(&[("mem.dma_free", "bytes", 189.0)]), &[("mem.dma_free", 200.0)]);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn pending_metric_has_no_target_yet() {
        let src = "[\"b.k\"]\nkey = \"ms\"\ndirection = \"lower\"\nv2 = \"todo\"\npending = true\nratchet = false\n";
        let t = targets(&minitoml::parse(src).unwrap()).unwrap();
        assert_eq!(status_of(&t["b.k"], Some(1234.0)), "no target yet");
        assert_eq!(status_of(&t["b.k"], None), "-");
        let bad = format!("{src}target = 1000\n");
        assert!(targets(&minitoml::parse(&bad).unwrap()).unwrap_err().contains("pending"));
    }

    #[test]
    fn not_ratcheted_never_fails() {
        let (_, reg) = rows(&m(&[("boot.first_frame", "ms", 9999.0)]), &[("boot.first_frame", 1.0)]);
        assert!(reg.is_empty());
    }

    #[test]
    fn best_only_improves() {
        let best = BTreeMap::from([("syscall.local".to_string(), (4.0, "a".to_string()))]);
        let same = improve_best(&t(), &best, &m(&[("syscall.local", "p95_us", 5.0)]), "b");
        assert_eq!(same["syscall.local"].0, 4.0);
        let better =
            improve_best(&t(), &best, &m(&[("syscall.local", "p95_us", 3.0), ("boot.first_frame", "ms", 1.0)]), "b");
        assert_eq!(better["syscall.local"], (3.0, "b".to_string()));
        assert!(!better.contains_key("boot.first_frame"), "not ratcheted");
    }

    #[test]
    fn end_to_end() {
        let d = crate::lock::tests::tmpdir("perf");
        std::fs::write(d.join("targets.toml"), TARGETS).unwrap();
        std::fs::write(d.join("best.toml"), "").unwrap();
        let o = run(&d, "PERF syscall.local p95_us=4.0\n", "t1", true).unwrap();
        assert!(o.regressions.is_empty());
        let res = std::fs::read_to_string(d.join("results/t1.json")).unwrap();
        assert!(res.contains("\"p95_us\": 4"), "{res}");
        let b = best(&minitoml::parse(&std::fs::read_to_string(d.join("best.toml")).unwrap()).unwrap());
        assert_eq!(b["syscall.local"].0, 4.0);
        let o = run(&d, "PERF syscall.local p95_us=6.0\n", "t1", true).unwrap();
        assert_eq!(o.regressions.len(), 1);
        let b = best(&minitoml::parse(&std::fs::read_to_string(d.join("best.toml")).unwrap()).unwrap());
        assert_eq!(b["syscall.local"].0, 4.0, "a regression never moves best");
        assert!(run(&d, "nothing measured\n", "t1", false).unwrap().regressions.is_empty());
    }

    #[test]
    fn bad_build_id() {
        let d = crate::lock::tests::tmpdir("perfbad");
        for b in ["../x", "", "a/b", ".", "..", "a b"] {
            assert!(run(&d, "", b, false).is_err(), "{b}");
        }
    }

    #[test]
    fn real_targets_well_formed() {
        let text = std::fs::read_to_string(perf_dir().join("targets.toml")).unwrap();
        let raw = minitoml::parse(&text).unwrap();
        let tg = targets(&raw).unwrap();
        for (name, v) in &raw {
            let mt = v.as_table().unwrap();
            assert!(mt.contains_key("v2"), "{name}");
            let has_target = mt.contains_key("target") || mt.contains_key("target_pct");
            // a pending metric has no target yet, every other one has (targets() rejects pending with a target)
            assert_eq!(has_target, !tg[name].pending, "{name}");
            if let Some(s) = mt["v2"].as_str() {
                assert_eq!(s, "todo", "{name}");
            }
        }
        assert_eq!(tg["mem.dma_free"].target, Some(171474.0));
        assert_eq!(tg["mem.dma_min"].target, Some(160384.0));
    }
}
