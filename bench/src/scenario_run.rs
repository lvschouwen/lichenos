//! The scenario runner (#809): every step goes through the same primitives as the badge verbs (one job, one logger
//! pause, the port and image checks of `ops` and `loadram`), so a scenario is no way around the lock, the claim or the
//! guards. It judges each captured log with [`crate::logparse`], [`crate::loadram`] and [`crate::perf`], and stops at the
//! first step that fails: the later ones would run on a badge in an unknown state.
use crate::badgecmd::trial_step;
use crate::error::{BenchError, Result};
use crate::json::Json;
use crate::ops::{self, Judge};
use crate::remote::{Capture, CaptureMode, Remote, RemoteFile};
use crate::scenario::{Check, Kind, Op, Scenario, Step};
use crate::transport::Transport;
use crate::{benchlog, loadram, logparse, perf, screenshot};

/// What the command line gave: the slot image and its slot, and the prepared RAM image.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub image: Option<Vec<u8>>,
    pub slot: Option<String>,
    pub ram: Option<Vec<u8>>,
    /// The update's files (#861): the slot image followed by the C6 bundle (`--upload`) and the first one's length
    /// (`--p4-len`); the signed manifest bytes of `p4up manifest` (`--manifest`), whatever length (a truncated one is a row).
    pub upload: Option<Vec<u8>>,
    pub p4_len: Option<u32>,
    pub manifest: Option<Vec<u8>>,
}

/// The step's send words with `p4up manifest` (the `--manifest` bytes as `p4up put` chunks and `p4up verify`), the
/// two `p4up upload` words (with the slot image's length) and `key <k> x<n>` repeats (#942) written out; the other words
/// as they are. At most
/// `remote::SEND_MAX` words come out.
pub fn expand_send(send: &[String], inp: &Inputs) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::new();
    for w in send {
        match w.as_str() {
            "p4up manifest" => {
                let m = inp.manifest.as_deref().ok_or("the step sends `p4up manifest`: it needs --manifest <file>")?;
                if m.is_empty() {
                    return Err("--manifest is empty".into());
                }
                for c in m.chunks(40) {
                    out.push(format!("p4up put {}", c.iter().map(|b| format!("{b:02x}")).collect::<String>()));
                }
                out.push("p4up verify".into());
            }
            "p4up upload" | "p4up c6 upload" => {
                let n =
                    inp.p4_len.ok_or("the step sends a `p4up upload` word: it needs --p4-len <slot image bytes>")?;
                let up =
                    inp.upload.as_deref().ok_or("the step sends a `p4up upload` word: it needs --upload <file>")?;
                if n == 0 || n as usize >= up.len() && w == "p4up c6 upload" {
                    return Err("--p4-len must leave the C6 bundle bytes after the slot image in --upload".into());
                }
                out.push(format!("{w} {n}"));
            }
            _ => match crate::scenario::key_repeat(w) {
                Some(words) => out.extend(words),
                None => out.push(w.clone()),
            },
        }
    }
    if out.len() > crate::remote::SEND_MAX {
        return Err(format!("the step sends {} words once expanded, at most {}", out.len(), crate::remote::SEND_MAX));
    }
    Ok(out)
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// One line per failed assertion, each starting `step <id>:`.
    pub failures: Vec<String>,
    /// Every step's capture, under `=== step ===` headers, as the badge printed it.
    pub log: String,
    /// The build id of the first banner seen.
    pub build: String,
    /// An unexpected crash line was seen: the caller feeds the saved log to `decode-crash`.
    pub crash: bool,
    /// A bench error or refusal that ended the scenario early (the log up to there is still kept).
    pub error: Option<BenchError>,
    pub error_step: String,
    /// The `screen` words' pictures (#972), each with the name of its step and its number there.
    pub pictures: Vec<(String, screenshot::Picture)>,
    /// One line per picture that is not whole. They fail the run without ending it: the badge is as it should be.
    pub incomplete: Vec<String>,
}

impl Outcome {
    pub fn pass(&self) -> bool {
        self.failures.is_empty() && self.incomplete.is_empty() && self.error.is_none()
    }

    /// The one JSON line the issue asks for.
    pub fn json_line(&self, scenario: &str, secs: u64, log_path: &str) -> String {
        let mut failures: Vec<Json> = self.failures.iter().chain(&self.incomplete).map(Json::str).collect();
        if let Some(e) = &self.error {
            failures.push(Json::str(format!("step {}: bench stopped: {e}", self.error_step)));
        }
        let mut fields = vec![
            ("scenario", Json::str(scenario)),
            ("build", Json::str(&self.build)),
            ("pass", Json::Bool(self.pass())),
            ("failures", Json::Arr(failures)),
            ("secs", Json::Num(secs as f64)),
            ("log", Json::str(log_path)),
        ];
        if !self.pictures.is_empty() {
            let files = self.pictures.iter().filter(|(_, p)| p.shot.is_ok());
            let files = files.map(|(n, _)| Json::str(picture_file(log_path, n))).collect();
            fields.push(("pictures", Json::Arr(files)));
        }
        Json::obj(fields).render_line()
    }
}

/// Where the picture `name` of the run whose log is `log_path` goes: beside the log, under its name.
pub fn picture_file(log_path: &str, name: &str) -> String {
    format!("{}-{name}.png", log_path.strip_suffix(".log").unwrap_or(log_path))
}

/// Run the steps in order on a badge the caller already holds (inside `badgecmd::logged`).
pub fn run(t: &mut dyn Transport, port: &str, sc: &Scenario, inp: &Inputs) -> Outcome {
    let mut out = Outcome::default();
    for step in &sc.steps {
        benchlog::log(t, &format!("scenario {} step {} {:?}", sc.name, step.id, step.kind));
        out.log.push_str(&format!(
            "=== scenario {} step {} {:?} (profile {}) ===\n",
            sc.name, step.id, step.kind, sc.profile
        ));
        if let Err(e) = one_step(t, port, step, inp, &mut out) {
            out.error = Some(e);
            out.error_step = step.id.clone();
            break;
        }
        if !out.failures.is_empty() {
            break;
        }
    }
    out
}

/// The first 8 bytes of the image's appended SHA-256 (what the TRIAL record binds), after the stage's own image check.
pub fn trial_sha8(image: &[u8]) -> Result<[u8; 8]> {
    let full = crate::deploy::esp_image_sha256(image, boot_core::layout::KERNEL_A.size, "--image")?;
    let mut sha8 = [0u8; 8];
    sha8.copy_from_slice(&full[..8]);
    Ok(sha8)
}

fn need<'a, T>(v: &'a Option<T>, what: &str) -> Result<&'a T> {
    v.as_ref().ok_or_else(|| BenchError::Usage(format!("the scenario needs {what}")))
}

/// A RAM-only run (#816): `--ram-image` without `--image`. Its optional flash steps are skipped, and its reset steps
/// are RAM loads (the badge holds no image of this run's to reset into).
fn ram_only(inp: &Inputs) -> bool {
    inp.image.is_none() && inp.ram.is_some()
}

fn one_step(t: &mut dyn Transport, port: &str, step: &Step, inp: &Inputs, out: &mut Outcome) -> Result<()> {
    match step.kind {
        Kind::Flash if step.optional && inp.image.is_none() => {
            out.log.push_str(&format!("flash step {} skipped: no --image (a RAM-only run)\n", step.id));
            Ok(())
        }
        Kind::Flash => {
            let slot = need(&inp.slot, "--slot")?;
            let w = ops::write_slot(t, port, need(&inp.image, "--image")?, slot);
            let w = ops::released(t, port, w)?;
            out.log.push_str(&format!("wrote {} bytes to {slot}, sha256 {}\n", w.bytes, w.sha256));
            // #797: a flash step with sends or checks also captures the first boot of the new image (one reset)
            if !step.send.is_empty() || !step.checks.is_empty() {
                let log = capture(t, port, step, inp, false)?;
                judge_step(step, inp, &log, out)?;
                out.log.push_str(&benchlog::strip_host_paths(&log));
                out.log.push('\n');
            }
            Ok(())
        }
        Kind::SetTrial => {
            let slot = crate::trial::parse_slot(need(&inp.slot, "--slot")?)?;
            let sha8 = trial_sha8(need(&inp.image, "--image")?)?;
            let done = trial_step(t, port, slot, sha8, false)?;
            out.log.push_str(&format!(
                "{}\n",
                done.unwrap_or_else(|| "bootstate already says TRIAL; nothing written".into())
            ));
            Ok(())
        }
        Kind::Reset | Kind::LoadRam => {
            let ram = step.kind == Kind::LoadRam || ram_only(inp);
            let log = capture(t, port, step, inp, ram)?;
            judge_step(step, inp, &log, out)?;
            out.log.push_str(&benchlog::strip_host_paths(&log));
            out.log.push('\n');
            Ok(())
        }
    }
}

/// One capture: the helper's reset (or RAM load) with the step's send words; its log text.
fn capture(t: &mut dyn Transport, port: &str, step: &Step, inp: &Inputs, ram: bool) -> Result<String> {
    if ram {
        let bin = need(&inp.ram, "--ram-image")?;
        loadram::gate(bin)?;
        ops::upload_checked(t, bin, RemoteFile::Image)?;
    }
    t.put_helper(ops::CAPTURE_PY.as_bytes())?;
    let send = expand_send(&step.send, inp).map_err(BenchError::Usage)?;
    if step.upload {
        let data = need(&inp.upload, "--upload")?;
        ops::upload_checked(t, data, RemoteFile::Upload)?;
    }
    let cap = Capture {
        port: port.to_string(),
        mode: if ram { CaptureMode::LoadRam } else { CaptureMode::Reset },
        secs: step.secs,
        // a RAM probe may print no banner; a reset step is a boot that must announce itself
        boot_secs: if ram { step.secs } else { step.boot_secs },
        baud: crate::esptool::BAUD,
        console_baud: 115200,
        follow: true,
        // the helper ends a send run at the last reply unless a settle after `kernel ready` is asked for
        ready_secs: step.linger,
        send,
        reply_secs: step.reply_secs,
    };
    let r = t.run(&Remote::Capture(cap)).and_then(|o| {
        ops::judge(o, &Judge { required: Vec::new(), follow: true, need_banner: !ram, prod: false }, None)
    });
    let r = ops::released(t, port, r)?;
    // the banner problem is the only verdict of ops::judge a scenario keeps: CHECK ids and END are the check profile's
    if let Some(p) = r.problems.iter().find(|p| p.starts_with("no banner")) {
        return Ok(format!("{}\n--- scenario: {p}\n", r.log));
    }
    Ok(r.log)
}

fn judge_step(step: &Step, inp: &Inputs, log: &str, out: &mut Outcome) -> Result<()> {
    // the replies are matched against the words that were sent, not the ones the file wrote (#942)
    let sent = expand_send(&step.send, inp).map_err(BenchError::Usage)?;
    let fail = |out: &mut Outcome, m: String| out.failures.push(format!("step {}: {m}", step.id));
    let lines = logparse::lines(log);
    if out.build.is_empty() {
        out.build = logparse::parse(log).build_id;
    }
    if log.contains("--- scenario: no banner") {
        fail(out, format!("no banner within {} s", step.boot_secs));
    }
    for l in lines.iter().filter(|l| logparse::is_crash(l)) {
        if !step.allow_crash {
            out.crash = true;
            fail(out, format!("crash: {}", l.trim()));
        }
    }
    if !step.allow_crash && logparse::parse(log).resets > 0 {
        fail(out, "the badge reset under the capture (ROM banner after the kernel's)".into());
    }
    for p in loadram::send_problems(&loadram::send_replies(log, &sent)).into_iter().chain(loadram::pace_problems(log)) {
        fail(out, p);
    }
    for (i, p) in screenshot::pictures(log).into_iter().enumerate() {
        let name = format!("{}-{}", step.id, i + 1);
        if let Some(why) = p.problem() {
            out.incomplete.push(format!("step {}: picture {} of `{}` is incomplete: {why}", step.id, i + 1, p.word));
        }
        out.pictures.push((name, p));
    }
    let measured = perf::parse_log(log).0;
    let mut cursor = 0;
    for c in &step.checks {
        match c {
            Check::Gain { from, to, min } => {
                if let Err(e) = gain_ok(&lines, from, to, *min) {
                    fail(out, e);
                }
            }
            Check::Expect(re, src) => {
                let from = if step.ordered { cursor } else { 0 };
                match lines.iter().skip(from).position(|l| re.is_match(l)) {
                    Some(i) if step.ordered => cursor = from + i + 1,
                    Some(_) => {}
                    None => fail(out, format!("timeout: no line matching /{src}/ within {} s", step.secs)),
                }
            }
            Check::Absent(re, src) => {
                if let Some(l) = lines.iter().find(|l| re.is_match(l)) {
                    fail(out, format!("a line matches /{src}/: {}", l.trim()));
                }
            }
            Check::Perf { metric, key, op, value } => match measured.get(metric).and_then(|m| m.get(key)) {
                None => fail(out, format!("no PERF {metric} {key} in the log")),
                Some(v) if !op_holds(*op, *v, *value) => {
                    fail(out, format!("PERF {metric} {key}={v} is not {op:?} {value}"))
                }
                Some(_) => {}
            },
        }
    }
    Ok(())
}

/// The `gain` check (#950): a later counter reading must have advanced by at least `min`. A counter that restarted
/// reads close to, or under, the value taken at the same uptime of the boot before.
fn gain_ok(lines: &[String], from: &str, to: &str, min: u64) -> std::result::Result<(), String> {
    let value = |line: &str, key: &str| {
        line.split_whitespace().find_map(|w| w.strip_prefix(key)?.strip_prefix('=')?.parse::<u64>().ok())
    };
    let Some((a, b)) = lines.iter().rev().find_map(|l| Some((value(l, from)?, value(l, to)?))) else {
        return Err(format!("no line with {from}= and {to}="));
    };
    match b.checked_sub(a) {
        Some(d) if d >= min => Ok(()),
        _ => Err(format!("{to}={b} is not {min} past {from}={a}")),
    }
}

fn op_holds(op: Op, v: f64, bound: f64) -> bool {
    match op {
        Op::Ge => v >= bound,
        Op::Le => v <= bound,
        Op::Eq => (v - bound).abs() < f64::EPSILON,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::tests::badge_table;
    use crate::scenario;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
    const BOOT: &str = "lichen-v3 151b0540 platform esp32p4 abi 1\nkernel ready: 0 apps\n";

    fn sc(steps: &str) -> Scenario {
        scenario::parse(&format!("name = \"t\"\nprofile = \"p\"\n{steps}")).unwrap()
    }

    fn run_with(sc: &Scenario, logs: &[&str], inp: &Inputs) -> (Outcome, FakeBadge) {
        let mut fake = FakeBadge::new(&badge_table());
        fake.capture_queue = logs.iter().map(|l| l.as_bytes().to_vec()).collect();
        fake.begin_job(true).unwrap();
        let o = run(&mut fake, P, sc, inp);
        fake.end_job();
        (o, fake)
    }

    const HOME: &str = "[step.01]\nkind = \"reset\"\nsecs = 40\nordered = true\nexpect.01 = \"svc: Home up \\\\(core app, process 0\\\\)\"\nexpect.02 = \"svc: gfx-svc up\"\nabsent.01 = \"failed for good\"\nperf.01 = \"boot ready_ms <= 4000\"\n";

    #[test]
    fn a_passing_scenario_reports_the_build_and_one_json_line() {
        let log = format!("{BOOT}svc: Home up (core app, process 0)\nsvc: gfx-svc up (service 4, process 1)\nPERF boot ready_ms=3100\n");
        let (o, fake) = run_with(&sc(HOME), &[&log], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);
        assert_eq!(o.build, "151b0540");
        let line = o.json_line("t", 42, "scenario-t.log");
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(
            line,
            r#"{ "scenario": "t", "build": "151b0540", "pass": true, "failures": [], "secs": 42, "log": "scenario-t.log" }"#
        );
        assert_eq!((fake.jobs_begun, fake.captures()), (1, 1), "one job, one capture");
        assert!(o.log.contains("=== scenario t step 01 Reset"));
    }

    #[test]
    fn a_failed_assertion_and_a_timeout_are_failures_with_their_step() {
        let log =
            format!("{BOOT}svc: Home up (core app, process 0)\nsvc: x failed for good\nPERF boot ready_ms=9000\n");
        let (o, _) = run_with(&sc(HOME), &[&log], &Inputs::default());
        assert!(!o.pass());
        let all = o.failures.join("\n");
        assert!(all.contains("step 01: timeout: no line matching /svc: gfx-svc up/ within 40 s"), "{all}");
        assert!(all.contains("step 01: a line matches /failed for good/: svc: x failed for good"), "{all}");
        assert!(all.contains("PERF boot ready_ms=9000"), "{all}");
        assert!(o.json_line("t", 1, "l").contains(r#""pass": false"#));
    }

    /// #972: a scenario's `screen` word ends as a picture beside the log; an incomplete one fails the run, and the
    /// steps after it still run.
    #[test]
    fn a_screen_word_is_written_as_a_picture_and_an_incomplete_one_is_reported() {
        let s =
            sc("[step.01]\nkind = \"reset\"\nsecs = 40\nsend = \"screen\"\n[step.02]\nkind = \"reset\"\nsecs = 10\n");
        let mut rows = Vec::new();
        for y in 0..2 {
            screenshot::fbcap::emit_row(y, |_| 0x07E0, 4, |l| rows.push(l.to_string()));
        }
        let log = |rows: &[String]| {
            format!(
                "{BOOT}--- send screen\nscreen begin 4 2 0 0 1 0\n{}\nscreen end 2 1\n--- got screen end 2 1\n\
--- reply screen ok\n",
                rows.join("\n")
            )
        };
        for (rows, whole) in [(&rows[..], true), (&rows[1..], false)] {
            let (o, fake) = run_with(&s, &[&log(rows), BOOT], &Inputs::default());
            assert!(o.failures.is_empty(), "{:?}", o.failures);
            assert_eq!((o.pass(), fake.captures(), o.pictures.len()), (whole, 2, 1), "{:?}", o.incomplete);
            let dir = crate::lock::tests::tmpdir(&format!("scn-picture-{whole}"));
            let (line, code) =
                crate::badgecmd::finish_scenario(&o, "t", 1, &dir.join("scenario-t.log"), &mut |_| {}).unwrap();
            assert_eq!(code, i32::from(!whole));
            assert!(line.contains("scenario-t-01-1.png"), "{line}");
            assert_eq!(line.contains("picture 1 of `screen` is incomplete: 1 rows missing"), !whole, "{line}");
            assert!(std::fs::read(dir.join("scenario-t-01-1.png")).unwrap().starts_with(b"\x89PNG"));
        }
    }

    #[test]
    fn ordered_expects_must_match_in_order() {
        let log = format!(
            "{BOOT}svc: gfx-svc up (service 4, process 1)\nsvc: Home up (core app, process 0)\nPERF boot ready_ms=1\n"
        );
        let (o, _) = run_with(&sc(HOME), &[&log], &Inputs::default());
        assert!(o.failures.iter().any(|f| f.contains("/svc: gfx-svc up/")), "{:?}", o.failures);
    }

    #[test]
    fn a_crash_line_fails_the_step_and_feeds_decode_crash() {
        let log = format!("{BOOT}KERNEL PANIC: x at 0x4ff01234\n");
        let (o, _) = run_with(&sc("[step.01]\nkind = \"reset\"\nsecs = 10\n"), &[&log], &Inputs::default());
        assert!(o.crash && o.failures[0].contains("crash: KERNEL PANIC"), "{:?}", o.failures);
        let dir = crate::lock::tests::tmpdir("scn");
        let path = dir.join("scenario-t.log");
        let mut decoded = Vec::new();
        let (line, code) =
            crate::badgecmd::finish_scenario(&o, "t", 3, &path, &mut |p| decoded.push(p.to_path_buf())).unwrap();
        assert_eq!((code, decoded), (1, vec![path.clone()]));
        assert!(
            line.contains("crash: KERNEL PANIC") && std::fs::read_to_string(&path).unwrap().contains("KERNEL PANIC")
        );
        // an expected crash (a rollback row) neither fails nor decodes
        let (o, _) =
            run_with(&sc("[step.01]\nkind = \"reset\"\nsecs = 10\nallow-crash = true\n"), &[&log], &Inputs::default());
        assert!(o.pass() && !o.crash);
    }

    #[test]
    fn a_job_that_never_ran_prints_no_verdict_and_a_bench_error_still_does() {
        let s = sc(HOME);
        let tmp = crate::lock::tests::tmpdir("scn-busy");
        let path = tmp.join("scenario.log");
        let mut lines = Vec::new();
        let mut busy = FakeBadge::new(&badge_table());
        busy.host_busy = true;
        let r = crate::badgecmd::scenario_job(&mut busy, P, &s, &Inputs::default(), &path, &mut |_| {}, &mut |l| {
            lines.push(l.to_string())
        });
        assert!(matches!(r, Err(BenchError::Refused(_))) && lines.is_empty(), "{r:?} {lines:?}");
        assert!(!path.exists(), "no log for a job that never ran");
        // a capture the helper lost is a bench error: the line says so, and the exit is the error
        let mut lost = FakeBadge::new(&badge_table());
        lost.capture_code = 7;
        let r = crate::badgecmd::scenario_job(&mut lost, P, &s, &Inputs::default(), &path, &mut |_| {}, &mut |l| {
            lines.push(l.to_string())
        });
        assert!(matches!(r, Err(BenchError::Bench(_))), "{r:?}");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(r#""pass": false"#) && lines[0].contains("step 01: bench stopped"), "{}", lines[0]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_rom_reset_under_the_capture_fails_unless_expected() {
        let log = format!("{BOOT}svc: up\nESP-ROM:esp32p4-eco2-20240710\nrst:0x3 (SW_SYS_RESET),boot:0x4\n");
        let (o, _) = run_with(&sc("[step.01]\nkind = \"reset\"\nsecs = 10\n"), &[&log], &Inputs::default());
        assert!(o.failures.iter().any(|f| f.contains("reset under the capture")), "{:?}", o.failures);
        let (o, _) =
            run_with(&sc("[step.01]\nkind = \"reset\"\nsecs = 10\nallow-crash = true\n"), &[&log], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);
    }

    #[test]
    fn a_linger_asks_the_helper_for_a_settle_after_kernel_ready() {
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nlinger = 25\nsend = \"svckill 4\"\n";
        let (_, fake) = run_with(&sc(steps), &[BOOT], &Inputs::default());
        let cap =
            fake.ops.iter().find_map(|o| if let Remote::Capture(c) = o { Some(c.clone()) } else { None }).unwrap();
        assert_eq!((cap.ready_secs, cap.send), (25, vec!["svckill 4".to_string()]));
    }

    #[test]
    fn a_missing_banner_fails_a_reset_step() {
        let mut fake = FakeBadge::new(&badge_table());
        fake.capture_code = 5;
        fake.capture_output = b"rst:0x1 (POWERON)\n".to_vec();
        fake.begin_job(true).unwrap();
        let o = run(&mut fake, P, &sc("[step.01]\nkind = \"reset\"\nsecs = 30\nboot-secs = 10\n"), &Inputs::default());
        assert_eq!(o.failures, ["step 01: no banner within 10 s"]);
    }

    #[test]
    fn dev_word_replies_are_judged_and_a_failed_step_stops_the_rest() {
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nsend = \"c6link start;svckill 3\"\n[step.02]\nkind = \"reset\"\nsecs = 5\n";
        let ok = format!(
            "{BOOT}\n--- send c6link start\n--- got c6link start ok\n--- reply c6link start ok\n\n--- send svckill 3\n--- got svckill service=3 state=requested\n--- reply svckill 3 ok\n"
        );
        let (o, fake) = run_with(&sc(steps), &[&ok, &ok], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);
        assert_eq!(fake.captures(), 2);
        let bad =
            format!("{BOOT}\n--- send c6link start\n--- got c6link err reason=busy\n--- reply c6link start err\n");
        let (o, fake) = run_with(&sc(steps), &[&bad, &ok], &Inputs::default());
        assert!(o.failures.iter().any(|f| f.starts_with("step 01: send c6link start")), "{:?}", o.failures);
        assert!(o.failures.iter().any(|f| f.contains("not_sent") && f.contains("svckill 3")), "{:?}", o.failures);
        assert_eq!(fake.captures(), 1, "the second step never ran");
    }

    #[test]
    fn a_key_repeat_reaches_the_helper_written_out_and_every_tap_is_judged() {
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nsend = \"key down x7;key enter\"\n";
        let five = "keys down down down down down";
        let reply = |w: &str, got: &str| format!("\n--- send {w}\n--- got {got}\n--- reply {w} ok\n");
        let ok = format!(
            "{BOOT}{}{}{}",
            reply(five, "key ok n=10"),
            reply("keys down down", "key ok n=4"),
            reply("key enter", "key ok n=2")
        );
        let (o, fake) = run_with(&sc(steps), &[&ok], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);
        let cap =
            fake.ops.iter().find_map(|o| if let Remote::Capture(c) = o { Some(c.clone()) } else { None }).unwrap();
        assert_eq!(cap.send, [five, "wait 1", "keys down down", "wait 1", "key enter"]);
        // a repeat cut short is a failure, not a shorter walk
        let cut = format!("{BOOT}{}", reply(five, "key ok n=10"));
        let (o, _) = run_with(&sc(steps), &[&cut], &Inputs::default());
        assert!(o.failures.iter().any(|f| f.contains("keys down down: not_sent")), "{:?}", o.failures);
    }

    #[test]
    fn the_clock_watchdog_row_wants_the_words_kept_after_the_reset() {
        let mut s = scenario::builtin("clock-wdt").unwrap();
        s.steps.retain(|x| x.kind == Kind::Reset);
        let lp = |w: &str, kept: u8, now: u64| {
            let got = format!("time lp ok kept={kept} arms=1 armed_ticks=517434 now_ticks={now} mono_us=3");
            format!("\n--- send {w}\n{got}\n--- got {got}\n--- reply {w} ok\n")
        };
        let log = |kept: u8, now: u64| {
            format!(
                "{BOOT}{}kernel: health bench: 'wdt' now\nkernel: this boot follows an RWDT reset (reason 9): x\n{}",
                lp("time lp arm", 1, 518706),
                lp("time lp", kept, now)
            )
        };
        let (o, _) = run_with(&s, &[&log(1, 4_200_000)], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);
        assert!(!run_with(&s, &[&log(0, 4_200_000)], &Inputs::default()).0.pass());
        // #950: a restarted timer reads what a fresh boot reads, under or a little over the armed value (the EN reset
        // row of #764 read 516282 against an arm at 517434)
        for restarted in [516_282, 540_000] {
            let (o, _) = run_with(&s, &[&log(1, restarted)], &Inputs::default());
            assert!(o.failures.iter().any(|f| f.contains("is not 1360000 past")), "{restarted}: {:?}", o.failures);
        }
    }

    #[test]
    fn a_flash_step_with_sends_captures_the_first_boot_of_the_new_image() {
        let steps = "[step.01]\nkind = \"flash\"\nsecs = 20\nsend = \"svckill 4\"\nexpect.01 = \"kernel ready\"\n";
        let img = crate::deploy::tests_support::esp_image(0x4FF1_0000, 0x40);
        let inp = Inputs { image: Some(img), slot: Some("ota_0".into()), ..Default::default() };
        let ok =
            format!("{BOOT}\n--- send svckill 4\n--- got svckill service=4 state=requested\n--- reply svckill 4 ok\n");
        let (o, fake) = run_with(&sc(steps), &[&ok], &inp);
        assert!(o.pass(), "{:?} {:?}", o.failures, o.error);
        assert!(fake.wrote() && fake.captures() == 1);
        let bad = format!("{BOOT}\n--- send svckill 4\n--- got svckill err reason=busy\n--- reply svckill 4 err\n");
        let (o, _) = run_with(&sc(steps), &[&bad], &inp);
        assert!(o.failures.iter().any(|f| f.starts_with("step 01: send svckill 4")), "{:?}", o.failures);
    }

    #[test]
    fn flash_then_reset_runs_through_the_checked_write_path() {
        let steps =
            "[step.01]\nkind = \"flash\"\n[step.02]\nkind = \"reset\"\nsecs = 10\nexpect.01 = \"kernel ready\"\n";
        let img = crate::deploy::tests_support::esp_image(0x4FF1_0000, 0x40);
        let inp = Inputs { image: Some(img), slot: Some("ota_0".into()), ..Default::default() };
        let (o, fake) = run_with(&sc(steps), &[BOOT], &inp);
        assert!(o.pass(), "{:?} {:?}", o.failures, o.error);
        assert!(fake.wrote(), "the slot was written");
        assert!(o.log.contains("wrote ") && o.log.contains("to ota_0"));
        // a slot the badge does not have is refused before any write, and the error ends the scenario
        let inp = Inputs { slot: Some("nope".into()), ..inp };
        let (o, fake) = run_with(&sc(steps), &[BOOT], &inp);
        assert!(matches!(o.error, Some(BenchError::Refused(_))) && !o.pass() && !fake.wrote());
    }

    #[test]
    fn a_ram_only_run_skips_the_optional_flash_and_loads_its_resets() {
        let steps = "[step.01]\nkind = \"flash\"\noptional = true\n[step.02]\nkind = \"reset\"\nsecs = 10\n";
        let inp = Inputs { ram: Some(b"not an image".to_vec()), ..Default::default() };
        let (o, fake) = run_with(&sc(steps), &[BOOT], &inp);
        assert!(o.log.contains("flash step 01 skipped"), "{}", o.log);
        assert!(!fake.wrote(), "nothing is written in a RAM-only run");
        // the reset is a RAM load: its gate refuses the junk image before any capture
        assert!(matches!(o.error, Some(BenchError::Refused(_))), "{:?}", o.error);
        assert_eq!(fake.captures(), 0, "the refusal comes before the capture");
    }

    #[test]
    fn a_pacing_gate_that_never_opened_fails_the_step() {
        // #816: the helper's timeout line is the verdict; the words after the gate are not_sent
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nsend = \"until never printed;ver\"\n";
        let log = format!("{BOOT}\n--- pace until never printed timeout\n");
        let (o, _) = run_with(&sc(steps), &[&log], &Inputs::default());
        assert!(
            o.failures.iter().any(|f| f.contains("until never printed: the text was not printed")),
            "{:?}",
            o.failures
        );
    }

    #[test]
    fn a_step_that_was_cut_where_it_asked_for_it_passes() {
        // #734: the badge is reset in the middle of the word, so the word has no reply of its own
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nsend = \"cut 150 c6mgr: > stage;fs check\"\n";
        let cut = format!(
            "{BOOT}\n--- pace cut 150 c6mgr: > stage\n\n--- send fs check\nc6mgr: > stage\n\
             \n--- cut 150 ms after c6mgr: > stage\n\n--- reply fs check cut\n"
        );
        let (o, _) = run_with(&sc(steps), &[&cut], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);

        let missed = format!(
            "{BOOT}\n--- send fs check\n\n--- pace cut 150 c6mgr: > stage never\n\
             \n--- got fs check ok\n\n--- reply fs check ok\n"
        );
        let (o, _) = run_with(&sc(steps), &[&missed], &Inputs::default());
        assert_eq!(o.failures.len(), 1, "{:?}", o.failures);
        assert!(o.failures[0].contains("cut 150 c6mgr: > stage: the text was not printed"), "{:?}", o.failures);
    }

    #[test]
    fn a_step_reads_on_after_a_cut_and_only_that_reset_is_asked_for() {
        let steps = "[step.01]\nkind = \"reset\"\nsecs = 20\nsend = \"cut 150 c6mgr: > stage;until gate open\"\n\
                     expect.01 = \"3 used\"\n";
        let rom = "ESP-ROM:esp32p4\nrst:0x1 (POWERON),boot:0x30f\n";
        let two = format!(
            "{BOOT}\n--- pace cut 150 c6mgr: > stage\n\n--- pace until gate open\nc6mgr: > stage\n\
             \n--- cut 150 ms after c6mgr: > stage\n{rom}{BOOT}3 used\ngate open\n\n--- pace until gate open ok\n"
        );
        let (o, _) = run_with(&sc(steps), &[&two], &Inputs::default());
        assert!(o.pass(), "{:?}", o.failures);

        // a reset nobody asked for, before the cut or after it, and a next start that does not get there
        let early = two.replacen("c6mgr: > stage\n\n", &format!("{rom}{BOOT}c6mgr: > stage\n\n"), 1);
        let late = two.replace("3 used\n", &format!("3 used\n{rom}{BOOT}"));
        for log in [&early, &late] {
            assert_ne!(log, &two);
            let (o, _) = run_with(&sc(steps), &[log], &Inputs::default());
            assert_eq!(o.failures.len(), 1, "{:?}", o.failures);
            assert!(o.failures[0].contains("the badge reset under the capture"), "{:?}", o.failures);
        }
        let stuck = two.replace("gate open\n\n--- pace until gate open ok", "--- pace until gate open timeout");
        let (o, _) = run_with(&sc(steps), &[&stuck], &Inputs::default());
        assert!(o.failures.iter().any(|f| f.contains("until gate open")), "{:?}", o.failures);
    }

    #[test]
    fn every_builtin_scenario_checks_its_own_example_log() {
        // the first-interactive-boot row passes on the lines the issue names, and fails without gfx-svc
        let s = scenario::builtin("first-interactive-boot").unwrap();
        let inp = Inputs {
            image: Some(crate::deploy::tests_support::esp_image(0x4FF1_0000, 0x40)),
            slot: Some("ota_0".into()),
            ..Default::default()
        };
        let good = format!("{BOOT}svc: Home up (core app, process 0)\nsvc: gfx-svc up (service 4, process 1)\n");
        assert!(run_with(&s, &[&good], &inp).0.pass());
        let bad = format!("{BOOT}svc: Home up (core app, process 0)\n");
        assert!(!run_with(&s, &[&bad], &inp).0.pass());
        // compositor-recovery: the down line then a second up
        let mut s = scenario::builtin("compositor-recovery").unwrap();
        // #816: the flash, the set-trial that makes its slot the TRIAL one, then the reset that boots it
        assert_eq!(s.steps.iter().map(|x| x.kind).collect::<Vec<_>>(), [Kind::Flash, Kind::SetTrial, Kind::Reset]);
        // the bootstate write itself is trial_step's (its tests); the fake badge has no bootstate to write
        s.steps.retain(|x| x.kind != Kind::SetTrial);
        let log = format!(
            "{BOOT}svc: gfx-svc up (service 4, process 1)\n--- send svckill 4\n--- got svckill service=4 state=requested\n--- reply svckill 4 ok\nsvc: gfx-svc (service 4) is down, restart due in 100 ms\nsvc: gfx-svc up (service 4, process 2)\n"
        );
        let (o, _) = run_with(&s, &[&log], &inp);
        assert!(o.pass(), "{:?}", o.failures);
        // #816: the absent is gfx-specific; another service's failure line (sys-bench's rogue stand-in) is not a gfx failure
        let other = format!("{log}svc: rogue-stub failed for good\n");
        assert!(run_with(&s, &[&other], &inp).0.pass(), "a non-gfx failure is not the gfx row's");
    }

    /// #861: the manifest and the upload words are written out for the helper, and only from what the command line gave.
    #[test]
    fn the_update_words_are_expanded_from_the_command_line_files() {
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let inp = Inputs {
            manifest: Some((0..188u32).map(|i| i as u8).collect()),
            upload: Some(vec![1; 3000]),
            p4_len: Some(2000),
            ..Default::default()
        };
        let out = expand_send(&words(&["ver", "p4up manifest", "p4up upload", "p4up c6 upload"]), &inp).unwrap();
        assert_eq!(out.len(), 1 + 5 + 1 + 2);
        assert_eq!(out[1], format!("p4up put {}", (0..40u8).map(|b| format!("{b:02x}")).collect::<String>()));
        assert_eq!(
            out[5],
            format!("p4up put {}", (160..188u32).map(|b| format!("{:02x}", b as u8)).collect::<String>())
        );
        assert_eq!(
            (out[6].as_str(), out[7].as_str(), out[8].as_str()),
            ("p4up verify", "p4up upload 2000", "p4up c6 upload 2000")
        );
        for w in &out {
            assert!(crate::remote::send_word_ok(w), "{w}");
        }
        // a truncated manifest is the row, not an error
        let cut = Inputs { manifest: Some(vec![0xAB; 5]), ..inp.clone() };
        assert_eq!(
            expand_send(&words(&["p4up manifest"]), &cut).unwrap(),
            [format!("p4up put {}", "ab".repeat(5)), "p4up verify".to_string()]
        );
        // missing files and a length that leaves no bundle are usage errors
        assert!(expand_send(&words(&["p4up manifest"]), &Inputs::default()).is_err());
        assert!(expand_send(&words(&["p4up upload"]), &Inputs { upload: None, ..inp.clone() }).is_err());
        assert!(expand_send(&words(&["p4up c6 upload"]), &Inputs { p4_len: Some(3000), ..inp.clone() }).is_err());
        // the word limit counts the expanded words
        let many = words(&["ver"; crate::remote::SEND_MAX - 1]);
        let mut with = many.clone();
        with.push("p4up manifest".into());
        assert!(expand_send(&with, &inp).is_err());
    }

    #[test]
    fn the_update_scenarios_parse_and_refuse_what_they_must() {
        for n in ["update-usb", "update-sd", "update-refused", "update-second-install"] {
            let sc = scenario::builtin(n).unwrap();
            assert!(sc.steps.iter().all(|s| s.kind != scenario::Kind::Flash), "{n}: no flash of its own");
        }
        // #908: the first p4up waits for the boot's GOOD confirm, and a missed confirm is a failure, not a skipped send
        let usb = scenario::builtin("update-usb").unwrap();
        let first = &usb.steps[0].send;
        assert_eq!(first.first().map(String::as_str), Some("until healthy for 10 s: confirm"), "{first:?}");
        assert!(first.iter().position(|w| w.starts_with("p4up")) > Some(0), "{first:?}");
        assert!(scenario::send_allowed("until healthy for 10 s: confirm"));
        // a step that sends the upload words must say so
        let t = "name = \"x\"\nprofile = \"p\"\n[step.01]\nkind = \"reset\"\nsend = \"p4up upload\"\n";
        assert!(scenario::parse(t).unwrap_err().contains("upload = true"));
        assert!(scenario::parse(&t.replace("send =", "upload = true\nsend =")).is_ok());
        // the helper's own forms are never a scenario word
        for w in ["p4up usb", "p4up c6 usb 5", "p4up upload 5", "p4up expect 1 00", "p4up put zz"] {
            assert!(!scenario::send_allowed(w), "{w}");
        }
    }
}
