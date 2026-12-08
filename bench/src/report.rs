//! The bench report (#661): commit id, config, conditions and results, as JSON and a short markdown block. One
//! entry per run, so a `loop` of N cycles and a single log share the format.
use crate::json::Json;
use crate::logparse::{self, Report};
use crate::perf;

/// The conditions of a run that reset the badge through EN (esptool's `hard-reset`, the CH340's RTS line): a system
/// reset with power kept (main's decision, review-661 L2: `reset=hard-reset method=en`). Never a power cycle or a
/// cold boot: the flash host cannot cut the badge's power.
pub const RESET_EN: &[(&str, &str)] = &[("reset", "hard-reset"), ("method", "en")];
/// The condition of a run that resets nothing (diag commands, app lifecycle loops).
pub const RESET_NONE: &[(&str, &str)] = &[("reset", "none")];
/// Saved logs: this tool did not see their resets.
pub const RESET_UNKNOWN: &[(&str, &str)] = &[];

/// A `--condition reset=...` or `method=...` the owner gave must say what the run really does.
pub fn check_reset_condition(conditions: &[(String, String)], reset: &[(&str, &str)]) -> Result<(), String> {
    for (key, want) in reset {
        if let Some((_, v)) = conditions.iter().find(|(k, _)| k == key).filter(|(_, v)| v != want) {
            return Err(format!("--condition {key}={v} does not match this run: it is {key}={want}"));
        }
    }
    Ok(())
}

/// `conditions` with the run's reset conditions first, each unless it is already there.
pub fn with_reset(conditions: Vec<(String, String)>, reset: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut c: Vec<(String, String)> = reset
        .iter()
        .filter(|(k, _)| !conditions.iter().any(|(ck, _)| ck == k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    c.extend(conditions);
    c
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunEntry {
    pub label: String,
    pub report: Report,
    pub problems: Vec<String>,
    pub perf: perf::Measured,
}

impl RunEntry {
    pub fn from_log(label: &str, log: &str, required: &[String]) -> RunEntry {
        Self::from_log_profile(label, log, required, false)
    }

    /// `prod`: a saved prod-profile log (#659): no END expected, `kernel ready` required.
    pub fn from_log_profile(label: &str, log: &str, required: &[String], prod: bool) -> RunEntry {
        let report = logparse::parse(log);
        let mut problems = logparse::verdict(&report, required);
        if prod {
            problems.retain(|p| !p.starts_with("no END"));
            if !report.ready {
                problems.push("no kernel ready".into());
            }
        }
        RunEntry { label: label.into(), report, problems, perf: perf::parse_log(log).0 }
    }
    /// One judged run (`run`, a reboot cycle).
    pub fn from_run(label: &str, r: &crate::ops::RunResult) -> RunEntry {
        let mut perf = perf::parse_log(&r.log).0;
        let ms: Vec<(&str, Option<u32>)> = vec![("banner_ms", r.banner_ms), ("ready_ms", r.ready_ms)];
        let boot: std::collections::BTreeMap<String, f64> =
            ms.into_iter().filter_map(|(k, v)| Some((k.to_string(), f64::from(v?)))).collect();
        if !boot.is_empty() {
            perf.insert("bench.boot".into(), boot);
        }
        RunEntry { label: label.into(), report: r.report.clone(), problems: r.problems.clone(), perf }
    }
    pub fn pass(&self) -> bool {
        self.problems.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BenchReport {
    pub commit: String,
    /// What was run: image, slot, clocks, kind of run.
    pub config: Vec<(String, String)>,
    /// Under what: power, reset kind, cable, host, temperature notes.
    pub conditions: Vec<(String, String)>,
    pub runs: Vec<RunEntry>,
}

/// `key=value` from the command line; the key is a plain word so the JSON and markdown stay readable.
pub fn parse_kv(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or_else(|| format!("'{s}' is not key=value"))?;
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(format!("'{k}' is not a plain key"));
    }
    Ok((k.into(), v.into()))
}

fn kv_json(kv: &[(String, String)]) -> Json {
    Json::Obj(kv.iter().map(|(k, v)| (k.clone(), Json::str(v))).collect())
}

impl BenchReport {
    pub fn pass(&self) -> bool {
        !self.runs.is_empty() && self.runs.iter().all(RunEntry::pass)
    }

    pub fn to_json(&self) -> Json {
        let runs = self
            .runs
            .iter()
            .map(|r| {
                let checks = r
                    .report
                    .checks
                    .iter()
                    .map(|c| {
                        Json::obj(vec![
                            ("id", Json::str(&c.id)),
                            ("verdict", Json::str(&c.verdict)),
                            ("detail", Json::str(&c.detail)),
                        ])
                    })
                    .collect();
                Json::obj(vec![
                    ("label", Json::str(&r.label)),
                    ("verdict", Json::str(if r.pass() { "PASS" } else { "FAIL" })),
                    ("code", Json::str(logparse::verdict_code(&r.problems))),
                    ("build_id", Json::str(&r.report.build_id)),
                    ("platform", Json::str(&r.report.platform)),
                    ("end", r.report.end.as_ref().map_or(Json::Null, Json::str)),
                    ("problems", Json::Arr(r.problems.iter().map(Json::str).collect())),
                    ("checks", Json::Arr(checks)),
                    ("perf", perf::metrics_json(&r.perf)),
                ])
            })
            .collect();
        let passed = self.runs.iter().filter(|r| r.pass()).count();
        Json::obj(vec![
            ("commit", Json::str(&self.commit)),
            ("verdict", Json::str(if self.pass() { "PASS" } else { "FAIL" })),
            ("passed", Json::Num(passed as f64)),
            ("total", Json::Num(self.runs.len() as f64)),
            ("config", kv_json(&self.config)),
            ("conditions", kv_json(&self.conditions)),
            ("runs", Json::Arr(runs)),
        ])
    }

    pub fn to_markdown(&self) -> String {
        let passed = self.runs.iter().filter(|r| r.pass()).count();
        let kv = |v: &[(String, String)]| {
            if v.is_empty() {
                "-".to_string()
            } else {
                v.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
            }
        };
        let mut s = format!(
            "### v3 bench: {} ({passed}/{} runs)\n\ncommit `{}`; config: {}; conditions: {}\n\n| run | build | END | verdict | problems |\n|---|---|---|---|---|\n",
            if self.pass() { "PASS" } else { "FAIL" },
            self.runs.len(),
            self.commit,
            kv(&self.config),
            kv(&self.conditions)
        );
        for r in &self.runs {
            let probs = if r.problems.is_empty() { "-".into() } else { r.problems.join("; ").replace('|', "/") };
            s.push_str(&format!(
                "| {} | {} | {} | {} | {probs} |\n",
                r.label,
                if r.report.build_id.is_empty() { "?" } else { &r.report.build_id },
                r.report.end.as_deref().unwrap_or("(none)"),
                if r.pass() { "PASS" } else { "FAIL" }
            ));
        }
        s
    }
}

/// The commit of the checkout this runs in (`git rev-parse --short=8 HEAD`), or "unknown".
pub fn current_commit() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_OK: &str = include_str!("../../tools/fixtures/run-ok.log");

    fn report(logs: &[&str]) -> BenchReport {
        BenchReport {
            commit: "684cf5f3".into(),
            config: vec![("slot".into(), "ota_0".into())],
            conditions: with_reset(vec![("cable".into(), "usb-c".into())], RESET_EN),
            runs: logs
                .iter()
                .enumerate()
                .map(|(i, l)| RunEntry::from_log(&format!("cycle {}", i + 1), l, &logparse::default_required()))
                .collect(),
        }
    }

    #[test]
    fn json_carries_commit_config_conditions_and_per_run_results() {
        let j = report(&[RUN_OK, "END fatal\n"]).to_json().render();
        for want in [
            "\"commit\": \"684cf5f3\"",
            "\"verdict\": \"FAIL\"",
            "\"passed\": 1",
            "\"total\": 2",
            "\"slot\": \"ota_0\"",
            "\"reset\": \"hard-reset\"",
            "\"method\": \"en\"",
            "\"code\": \"pass\"",
            "\"code\": \"no_banner\"",
            "\"label\": \"cycle 2\"",
            "\"END fatal\"",
            "\"id\": \"c6.en\"",
        ] {
            assert!(j.contains(want), "{want} not in {j}");
        }
    }

    #[test]
    fn perf_lines_are_in_the_report() {
        let log = RUN_OK.replace("END ok", "PERF kernel.ctx_switch cycles=120\nEND ok");
        let j = report(&[&log]).to_json().render();
        assert!(j.contains("\"kernel.ctx_switch\""), "{j}");
        assert!(j.contains("\"cycles\": 120"), "{j}");
    }

    #[test]
    fn markdown_is_short_and_names_the_verdict() {
        let md = report(&[RUN_OK]).to_markdown();
        assert!(md.starts_with("### v3 bench: PASS (1/1 runs)"));
        assert!(md.contains("| cycle 1 | 151b0540 | ok | PASS | - |"), "{md}");
        assert!(!report(&[]).pass(), "no run is no pass");
    }

    #[test]
    fn a_prod_log_is_judged_without_end() {
        let log = "lichen-v3 abc platform esp32p4\nkernel ready\n";
        assert_eq!(logparse::verdict_code(&RunEntry::from_log("x", log, &[]).problems), "no_end");
        assert!(RunEntry::from_log_profile("x", log, &[], true).pass());
        assert!(!RunEntry::from_log_profile("x", "lichen-v3 abc platform p\n", &[], true).pass());
    }

    #[test]
    fn an_en_reset_is_never_called_a_power_cycle() {
        let c = with_reset(Vec::new(), RESET_EN);
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(c, [pair("reset", "hard-reset"), pair("method", "en")]);
        let j = report(&[RUN_OK]).to_json().render() + &report(&[RUN_OK]).to_markdown();
        for bad in ["power", "cold"] {
            assert!(!j.contains(bad), "{bad} in {j}");
        }
        assert!(check_reset_condition(&[pair("method", "rts")], RESET_EN).is_err());
        let given = vec![("reset".to_string(), "power-cycle".to_string())];
        assert!(check_reset_condition(&given, RESET_EN).is_err());
        assert!(check_reset_condition(&with_reset(Vec::new(), RESET_EN), RESET_EN).is_ok());
        assert_eq!(with_reset(Vec::new(), RESET_UNKNOWN), Vec::<(String, String)>::new());
    }

    #[test]
    fn kv_needs_a_plain_key() {
        assert_eq!(parse_kv("cpu=360"), Ok(("cpu".into(), "360".into())));
        assert!(parse_kv("novalue").is_err());
        assert!(parse_kv("a b=1").is_err());
    }
}
