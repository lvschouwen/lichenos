//! The v3 bench log (port of `tools/v3_bench_report.py`, #611): a banner `lichen-v3 <build> platform <p> ...`, lines
//! `CHECK <id> <PASS|FAIL|INFO> <detail>`, `BEGIN <id>` before risky steps, a last line `END <reason>`
//! (v3/kcore/src/check.rs). ROM and esptool noise, CRLF and ANSI escapes are ignored.
//!
//! Added for `run` (#661): crash and panic detection before END (a `FATAL` line, `Guru Meditation`, a Rust
//! `panicked at`, an `abort()`), and a ROM reset banner (`rst:0x`) after the v3 banner and before END, which means
//! the badge reset under the run. Parsing stops at the first END: what follows is the host resetting the badge into
//! another image (the Python tool kept reading CHECK lines there).

pub const DEFAULT_REQUIRED: &[&str] = &["boot.hart", "image.layout", "c6.strap", "c6.en", "l2.cache", "l2.fit"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: String,
    pub verdict: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub build_id: String,
    pub platform: String,
    pub checks: Vec<Check>,
    pub last_begin: String,
    pub end: Option<String>,
    /// Crash or panic lines seen before END, as printed.
    pub crashes: Vec<String>,
    /// ROM reset banners seen after the v3 banner and before END, without the one a `cut` word asked for (#734).
    pub resets: u32,
    /// A `kernel ready` line was seen (the prod profile's end of boot, #659).
    pub ready: bool,
}

/// Remove `ESC [ ... letter` sequences.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' && it.peek() == Some(&'[') {
            it.next();
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The clean lines of a raw UART log, each without its `[<s>.<us>] <cpu> ` record prefix (#779: stripped here, once, at
/// the line start, so every matcher below sees the unprefixed text).
pub fn lines(text: &str) -> Vec<String> {
    text.replace('\r', "\n").split('\n').map(|l| boot_core::logstamp::strip(strip_ansi(l).trim()).to_string()).collect()
}

fn banner(line: &str) -> Option<(String, String)> {
    let at = line.find("lichen-v3 ")?;
    let mut w = line[at + "lichen-v3 ".len()..].split_whitespace();
    let build = w.next()?;
    (w.next()? == "platform").then_some(())?;
    Some((build.to_string(), w.next()?.to_string()))
}

fn check(line: &str) -> Option<Check> {
    let rest = line.strip_prefix("CHECK ")?;
    let mut parts = rest.splitn(3, ' ');
    let id = parts.next().filter(|s| !s.is_empty())?;
    let verdict = parts.next().filter(|v| matches!(*v, "PASS" | "FAIL" | "INFO"))?;
    Some(Check { id: id.into(), verdict: verdict.into(), detail: parts.next().unwrap_or("").into() })
}

/// A crash line: the v3 kernel's own fault and panic reports (kprintln in v3/kernel: `KERNEL FAULT`, `NESTED FAULT`,
/// `KERNEL PANIC: ...`), Rust panics, and the IDF ones.
pub fn is_crash(line: &str) -> bool {
    line.contains("KERNEL FAULT")
        || line.contains("NESTED FAULT")
        || line.contains("KERNEL PANIC")
        || line.starts_with("FATAL")
        || line.contains("Guru Meditation")
        || line.contains("panicked at")
        || line.contains("abort()")
}

pub fn parse(text: &str) -> Report {
    let mut r = Report::default();
    let mut cut = false;
    for line in lines(text) {
        if let Some((b, p)) = banner(&line) {
            r.build_id = b;
            r.platform = p;
        } else if let Some(c) = check(&line) {
            r.checks.push(c);
        } else if let Some(id) = line.strip_prefix("BEGIN ") {
            r.last_begin = id.split_whitespace().next().unwrap_or("").into();
        } else if line == "END" || line.starts_with("END ") {
            r.end = Some(line[3..].trim().to_string());
            break;
        } else if is_crash(&line) {
            r.crashes.push(line);
        } else if line.starts_with("--- cut ") {
            cut = true;
        } else if line.starts_with("rst:0x") && !r.build_id.is_empty() {
            r.resets += u32::from(!std::mem::take(&mut cut));
        } else if line.starts_with("kernel ready") {
            r.ready = true;
        }
    }
    r
}

/// Problems, empty when the run is clean.
pub fn verdict(r: &Report, required: &[String]) -> Vec<String> {
    let mut p = Vec::new();
    if r.build_id.is_empty() {
        p.push("no banner".to_string());
    }
    match &r.end {
        None if r.last_begin.is_empty() => p.push("no END: the run hung or crashed".into()),
        None => p.push(format!("no END: the run hung or crashed (last BEGIN: {})", r.last_begin)),
        Some(e) if e != "ok" => p.push(format!("END {e}")),
        Some(_) => {}
    }
    p.extend(r.crashes.iter().map(|c| format!("crash: {c}")));
    if r.resets > 0 {
        p.push(format!("the badge reset {} time(s) after the banner", r.resets));
    }
    p.extend(r.checks.iter().filter(|c| c.verdict == "FAIL").map(|c| format!("FAIL {}: {}", c.id, c.detail)));
    for id in required {
        if !r.checks.iter().any(|c| &c.id == id) {
            p.push(format!("missing {id}"));
        }
    }
    p
}

/// One word for the verdict, for logs and wrappers: pass, no_banner, no_end, no_ready, crash, reset, fail, missing.
pub fn verdict_code(problems: &[String]) -> &'static str {
    let Some(p) = problems.first() else { return "pass" };
    let has = |pre: &str| problems.iter().any(|p| p.starts_with(pre));
    if has("crash") {
        "crash"
    } else if has("the badge reset") {
        "reset"
    } else if p.starts_with("no banner") {
        "no_banner"
    } else if has("no END") {
        "no_end"
    } else if has("no kernel ready") {
        "no_ready"
    } else if has("FAIL ") || has("END ") {
        "fail"
    } else if has("missing ") {
        "missing"
    } else {
        "fail"
    }
}

pub fn render(r: &Report, problems: &[String]) -> String {
    let end = r.end.clone().unwrap_or_else(|| "(none)".into());
    let or_q = |s: &str| if s.is_empty() { "?".to_string() } else { s.to_string() };
    let mut out = vec![format!("build {}  platform {}  END {end}", or_q(&r.build_id), or_q(&r.platform))];
    let width = r.checks.iter().map(|c| c.id.len()).max().unwrap_or(0).max(2);
    for c in &r.checks {
        out.push(format!("  {:<width$}  {}  {}", c.id, c.verdict, c.detail).trim_end().to_string());
    }
    out.push(format!(
        "RESULT: {} verdict={}",
        if problems.is_empty() { "PASS" } else { "FAIL" },
        verdict_code(problems)
    ));
    out.extend(problems.iter().map(|p| format!("  - {p}")));
    out.join("\n")
}

pub fn default_required() -> Vec<String> {
    DEFAULT_REQUIRED.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tools/fixtures/run-ok.log");

    #[test]
    fn fixture_is_clean() {
        let r = parse(FIXTURE);
        assert_eq!((r.build_id.as_str(), r.platform.as_str(), r.end.as_deref()), ("151b0540", "esp32p4", Some("ok")));
        assert_eq!(r.checks.len(), 8);
        assert_eq!(verdict(&r, &default_required()), Vec::<String>::new());
    }

    /// #779: every device line of the twin carries `[<s>.<us>] <cpu> `; the verdict must not notice.
    #[test]
    fn the_prefixed_twin_parses_identically() {
        let twin = include_str!("../../tools/fixtures/run-ok-stamped.log");
        assert!(twin.contains("] p4.0 CHECK boot.hart PASS"), "the twin is prefixed");
        assert_eq!(parse(twin), parse(FIXTURE));
        assert_eq!(verdict(&parse(twin), &default_required()), Vec::<String>::new());
    }

    #[test]
    fn a_prefix_is_stripped_once_at_the_line_start_only() {
        let fake = "[     0.000001] p4.0 note: [     0.000002] p4.0 CHECK x PASS y\n[     0.000003] p4.0 END ok\n";
        let r = parse(fake);
        assert!(r.checks.is_empty(), "a CHECK in the middle of a line is text, not a record: {r:?}");
        assert_eq!(r.end.as_deref(), Some("ok"));
        assert!(lines("[ 1.5] p4.0 CHECK a PASS b")[0].starts_with("[ 1.5]"), "a malformed prefix stays");
    }

    #[test]
    fn first_end_wins_over_later_noise() {
        assert_eq!(parse(FIXTURE).end.as_deref(), Some("ok"));
    }

    #[test]
    fn crlf_and_ansi_are_tolerated() {
        let text = FIXTURE.replace('\n', "\r\n").replace("CHECK c6.en", "\x1b[0;32mCHECK c6.en");
        assert!(parse(&text).checks.iter().any(|c| c.id == "c6.en"));
    }

    #[test]
    fn missing_end_is_a_failure_naming_the_last_begin() {
        let text = FIXTURE.split("CHECK l2.cache").next().unwrap();
        let p = verdict(&parse(text), &default_required());
        assert!(p.iter().any(|p| p.contains("no END") && p.contains("l2")), "{p:?}");
    }

    #[test]
    fn a_fail_line_fails_the_run() {
        let text = FIXTURE.replace("CHECK c6.en PASS", "CHECK c6.en FAIL");
        assert!(verdict(&parse(&text), &default_required()).iter().any(|p| p.starts_with("FAIL c6.en")));
    }

    #[test]
    fn missing_required_id() {
        let text = FIXTURE.replace("CHECK l2.fit", "CHECK l2.other");
        assert!(verdict(&parse(&text), &default_required()).iter().any(|i| i == "missing l2.fit"));
    }

    #[test]
    fn end_fatal_and_no_banner() {
        let p = verdict(&parse("FATAL trap mcause=0x2\nEND fatal\n"), &[]);
        assert_eq!(p, ["no banner", "END fatal", "crash: FATAL trap mcause=0x2"]);
    }

    #[test]
    fn v3_kernel_faults_and_panics_are_crashes() {
        for l in [
            "KERNEL FAULT mcause=0x7 mepc=0x4ff10020 mtval=0x0",
            "KERNEL FAULT (U trap with no U run)",
            "NESTED FAULT",
            "KERNEL PANIC: index out of bounds",
        ] {
            assert!(is_crash(l), "{l}");
            let r = parse(&format!("lichen-v3 abc platform esp32p4\n{l}\n"));
            assert_eq!(verdict_code(&verdict(&r, &[])), "crash", "{l}");
        }
        assert!(!is_crash("CHECK faults PASS count=0"));
    }

    #[test]
    fn a_crash_before_end_fails_and_one_after_end_does_not() {
        let crashed = FIXTURE.replace("BEGIN l2", "panicked at kernel/src/main.rs:10:5");
        assert!(verdict(&parse(&crashed), &default_required()).iter().any(|p| p.starts_with("crash: panicked")));
        let after = format!("{FIXTURE}\nGuru Meditation Error: Core 0 panic'ed\n");
        assert_eq!(verdict(&parse(&after), &default_required()), Vec::<String>::new());
    }

    #[test]
    fn a_reset_after_the_banner_fails_the_run() {
        let text = FIXTURE.replace("BEGIN l2", "rst:0x7 (USB_RESET),boot:0x8\nBEGIN l2");
        let p = verdict(&parse(&text), &default_required());
        assert!(p.iter().any(|p| p.contains("reset 1 time")), "{p:?}");
        // the ROM banner before the v3 banner is the boot itself
        assert_eq!(parse(FIXTURE).resets, 0);
    }

    #[test]
    fn verdict_codes() {
        let v = |log: &str| verdict_code(&verdict(&parse(log), &[])).to_string();
        assert_eq!(v(FIXTURE), "pass");
        assert_eq!(v("ESP-ROM:esp32p4\nI (30) boot: v2 app\n"), "no_banner");
        assert_eq!(v(FIXTURE.split("BEGIN l2").next().unwrap()), "no_end");
        assert_eq!(v(&FIXTURE.replace("CHECK c6.en PASS", "CHECK c6.en FAIL")), "fail");
        assert_eq!(v(&FIXTURE.replace("BEGIN l2", "panicked at x")), "crash");
        assert_eq!(verdict_code(&["missing x".into()]), "missing");
    }

    #[test]
    fn render_names_the_result() {
        let r = parse(FIXTURE);
        let s = render(&r, &verdict(&r, &default_required()));
        assert!(s.starts_with("build 151b0540  platform esp32p4  END ok"));
        assert!(s.ends_with("RESULT: PASS verdict=pass"));
    }
}
