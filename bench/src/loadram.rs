//! `load-ram` (port of `tools/v3-load-ram.sh` + `tools/load_ram_run.py`, #614/#608): run a RAM image through the ROM
//! download mode; nothing is written to flash, a hard reset back into the flashed slot ends it.
//!
//! The input is read once into memory, and that copy is what is checked, converted and uploaded, so the file cannot
//! change between check and use. An ELF is converted with the local IDF esptool (`elf2image`, a host-only command that
//! never opens a port) in a private temp dir, and the result is checked again. The flash host gets the bytes with a
//! sha256 check, then the fixed helper loads and runs them.
//!
//! `tools/v3-load-ram.sh` stays the agents' guarded entry point until a reviewed Rust equivalent replaces it.
//!
//! `--send <word>` (#674): diag console commands for the RAM-loaded kernel, written by the flash-host helper once the
//! kernel is up, one after the other's reply, each with its own reply timeout (`remote/capture.py`, `Sender`). The
//! words are checked here and again by the helper ([`crate::remote::send_words_ok`]); nothing else reaches the
//! UART, and nothing touches flash, so the #614 RAM-only carve-out holds. The replies are parsed with the diag
//! console's own parser ([`crate::diag::parse_reply`]): an `err`, a `no_reply` or a word never sent fails the run.
//!
//! The reply grammar is strict (review-674 L1, the rule of `tools/v3_bench_report.py` parse_console, #660): per
//! command a schema of record tags with their exact keys in order ([`reply_schema`]); the head record first and
//! once, then the command's other records, closed by `ok`; or `err reason=<x>` with no record before it. Any other
//! line (log output, an echo, another command's reply) is ignored. The console drops a request silently when its
//! ring is nearly full (review-660b L4): the helper writes a silent word once more; silent again, it is `no_reply`
//! and nothing after it is written (review-674 M1), so a late reply can never pair with a later word; those are
//! `not_sent`, and the run fails.
use crate::diag::{self, Reply};
use crate::error::{bench, io, refused, Result};
use crate::image;
use crate::json::Json;
use crate::ops::{self, Judge, RunResult, CAPTURE_PY};
use crate::remote::{Capture, CaptureMode, Remote, RemoteFile};
use crate::transport::Transport;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Refuse a RAM image that could touch flash or leave the window.
pub fn gate(data: &[u8]) -> Result<()> {
    let errs = image::load_ram_problems(data);
    if errs.is_empty() {
        Ok(())
    } else {
        refused(errs.join("; "))
    }
}

/// The checked esptool image to load: `data` itself, or its `elf2image` conversion (checked again).
pub fn prepare(data: &[u8], elf2image: impl Fn(&[u8]) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    gate(data)?;
    if !image::is_elf(data) {
        return Ok(data.to_vec());
    }
    let bin = elf2image(data)?;
    gate(&bin)?;
    Ok(bin)
}

/// IDF 6.1's esptool first (a pip --user esptool may be broken), then the one on PATH.
fn local_esptool() -> Result<PathBuf> {
    let envs = crate::port::home().join(".espressif/python_env");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&envs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("idf6.1_"))
        .map(|e| e.path().join("bin/esptool"))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    if let Some(p) = found.into_iter().next() {
        return Ok(p);
    }
    std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|d| d.join("esptool")).find(|p| p.is_file()))
        .ok_or_else(|| crate::error::BenchError::Refused("esptool not found for elf2image".into()))
}

/// A private (0700) temp dir, removed on drop.
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("lichen-bench-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&p).map_err(|e| io("temp dir", e))?;
        Ok(TempDir(p))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `esptool --chip esp32p4 elf2image` on this machine.
pub fn elf2image_local(elf: &[u8]) -> Result<Vec<u8>> {
    let tmp = TempDir::new()?;
    let (input, output) = (tmp.0.join("input.elf"), tmp.0.join("image.bin"));
    std::fs::write(&input, elf).map_err(|e| io("temp image", e))?;
    let st = Command::new(local_esptool()?)
        .args(["--chip", crate::esptool::CHIP, "elf2image", "--output"])
        .arg(&output)
        .arg(&input)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| io("elf2image", e))?;
    if !st.success() {
        return bench(format!("elf2image failed ({st})"));
    }
    std::fs::read(&output).map_err(|e| io("elf2image output", e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadRamOpts {
    pub secs: u32,
    pub follow: bool,
    pub judge: Judge,
    /// Diag console words to send once the kernel is up (#674), and each one's reply timeout in seconds.
    pub send: Vec<String>,
    pub reply_secs: u32,
}

/// One sent word and what came back: `ok`, `err` (the console refused it), `no_reply` (silent twice), or `not_sent`
/// (after a no_reply, before the kernel came up, or when the run ended first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReply {
    pub word: String,
    pub status: String,
    pub reply: Option<Reply>,
    /// The helper wrote the word twice (a `--- resend` marker).
    pub resent: bool,
}

/// Whether a silent word may be written once more (review-674 L4): never `run` or `kill`, which change state and
/// may have run although no reply came. The helper's `retry_ok` is the same rule; a resend of one fails the run.
pub fn retry_ok(word: &str) -> bool {
    !matches!(
        word.split(' ').next(),
        Some(
            "run"
                | "kill"
                | "c6"
                | "c6link"
                | "svckill"
                | "key"
                | "keys"
                | "power"
                | "setting"
                | "time"
                | "fs"
                | "wifi"
                | "bt"
        )
    )
}

/// The dev images' words (#794 `c6link`, #797 `svckill`, #809): answered by one line of their own, not the ok/err grammar.
/// The helper frames that line as the reply (`line_prefixes` in capture.py).
pub fn is_line_reply(word: &str) -> bool {
    matches!(
        word.split(' ').next(),
        Some(
            "c6link"
                | "svckill"
                | "key"
                | "keys"
                | "power"
                | "setting"
                | "time"
                | "fs"
                | "c6up"
                | "p4up"
                | "pkg"
                | "screen"
        )
    )
}

/// What a sys-dev word's reply line may start with (#844, #848), as capture.py frames it (`SYSDEV_PREFIX` and the
/// `c6up` branch), or the bare `err reason=<x>` of a word the console cannot parse. None for `c6link` and `svckill`.
fn sysdev_prefixes(word: &str) -> Option<&'static [&'static str]> {
    let mut parts = word.split(' ');
    Some(match parts.next()? {
        "key" | "keys" => &["key "],
        "power" => &["power "],
        "setting" => &["setting "],
        // #764: `time ok|lp ...`, `time err errno=..`
        "time" => &["time "],
        // #836: `fs <verb> ok|err ...`; an upload's reply is its commit's
        "fs" => &["fs "],
        // #640, #866: `p4up <what> ...`; an install is answered by its end, not by the line that says it began (#930)
        "p4up" => match parts.next() {
            Some("sd" | "upload") => &["p4up written ", "p4up err "],
            Some("c6") => &["p4up trial ", "p4up err "],
            _ => &["p4up "],
        },
        // `pkg ...`
        "pkg" => &["pkg "],
        // #916, #972: the capture's reply is its end line
        "screen" => &["screen end ", "screen err "],
        // #734: an install's reply is its result line; `status` answers at once
        "c6up" if parts.next() == Some("status") => &["c6up status ", "c6up err "],
        "c6up" => &["c6up ok", "c6up err "],
        _ => return None,
    })
}

/// An `err` token ends a line reply as err (capture.py's LINE_ERR: `(^| )err[ =]`).
fn line_err(l: &str) -> bool {
    l.starts_with("err ") || l.starts_with("err=") || [" err ", " err="].iter().any(|t| l.contains(t))
}

/// A #720 C6 dev command (#732: `c6 status`, `c6 info`, `c6 write c6img`, `c6 sdio`): written once, waited for by its
/// own deadline (`remote::c6_wait`), its reply the C6 records below.
pub fn is_c6(word: &str) -> bool {
    word.split(' ').next() == Some("c6")
}

/// The records that make up a c6 reply; `c6prog`, `c6retry` and `c6log` lines are progress, never part of it.
pub const C6_END: [&str; 8] = ["c6status", "c6info", "c6read", "c6write", "c6fail", "c6sdio", "c6rom", "c6reset"];

/// A c6 reply out of `lines` (#732, as capture.py's `feed_c6`): C6_END records (`tag key=value ...`) in any order,
/// then `ok` after at least one of them, or `err reason=<x>` (also after records: c6fail, c6sdio).
fn pick_c6_reply(lines: &[&str]) -> Option<Reply> {
    let mut mine: Vec<&str> = Vec::new();
    for &l in lines {
        let mut w = l.split(' ');
        let tag = w.next().unwrap_or("");
        let kv = |s: &str| {
            s.split_once('=')
                .is_some_and(|(k, _)| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        };
        let rest: Vec<&str> = w.collect();
        if C6_END.contains(&tag) && !rest.is_empty() && rest.iter().all(|s| kv(s)) {
            mine.push(l);
        } else if (l == "ok" && !mine.is_empty()) || err_line(l) {
            mine.push(l);
            return diag::parse_reply(&mine.join("\n")).ok();
        }
    }
    None
}

fn err_line(l: &str) -> bool {
    l.strip_prefix("err reason=")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

impl SendReply {
    pub fn ok(&self) -> bool {
        // `cut`: the badge was reset in the middle of it because the run asked for that (#734)
        self.status == "cut" || self.status == "ok" && self.reply.as_ref().is_some_and(|r| r.err.is_none())
    }
}

/// A command's reply schema (v3/kcore/src/console.rs, as parse_console's SCHEMA): its record tags with their exact
/// keys in order, the head record first.
pub fn reply_schema(word: &str) -> &'static [(&'static str, &'static [&'static str])] {
    match word.split(' ').next().unwrap_or("") {
        "ver" => &[("ver", &["kernel", "stage", "build"])],
        "boot" => &[("boot", &["slot", "reset", "count", "apps", "degraded"])],
        "up" => &[("up", &["ms"])],
        "clk" => &[("clk", &["cpu_hz", "psram_hz"]), ("heat", &["sensor", "mc", "peak_mc", "rise_mc"])],
        "ipc" => &[
            ("ipc", &["sent", "recv", "dropped", "syscalls"]),
            ("idle", &["core", "kcycles", "tick", "bell", "other", "held", "masked"]),
        ],
        "wdt" => &[("wdt", &["enabled", "timeout_ms", "feeds", "since_feed_ms"])],
        "help" => &[("help", &["cmds"])],
        "mem" => &[
            ("mem", &["pools", "procs"]),
            ("ecc", &["errors", "addr", "bit"]),
            ("pool", &["name", "total", "used", "peak"]),
            ("memproc", &["pid", "name", "used"]),
        ],
        "ps" => &[("ps", &["count"]), ("proc", &["pid", "name", "state", "cycles"])],
        "faults" => &[("faults", &["count"]), ("fault", &["idx", "pid", "cause", "pc", "tval", "cycle"])],
        "run" => &[("run", &["app", "state"])],
        "kill" => &[("kill", &["pid", "state"])],
        _ => &[],
    }
}

/// The tag of `line` when it is a record of `schema` (a known tag, then exactly its keys in order, `key=value` with
/// a `\w+` key and no space in the value).
fn record_of(line: &str, schema: &'static [(&'static str, &'static [&'static str])]) -> Option<&'static str> {
    let mut words = line.split(' ');
    let tag = words.next()?;
    let (name, keys) = schema.iter().find(|(t, _)| *t == tag)?;
    let vals: Vec<&str> = words.collect();
    let ok = vals.len() == keys.len()
        && vals.iter().zip(keys.iter()).all(|(w, k)| {
            w.split_once('=')
                .is_some_and(|(key, _)| key == *k && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        });
    ok.then_some(*name)
}

/// The reply to `word` out of `lines` by the strict grammar: the head record first and once, the command's other
/// records, then `ok`; or `err reason=<x>` (a `\w+` reason) with no record before it. Other lines are ignored.
pub fn pick_reply(word: &str, lines: &[&str]) -> Option<Reply> {
    if is_c6(word) {
        return pick_c6_reply(lines);
    }
    if let Some(own) = ["wifi ", "bt "].iter().find(|p| word.starts_with(**p)) {
        return pick_own_reply(own, lines);
    }
    if is_line_reply(word) {
        // the helper framed exactly the reply line; an `err` token in it ends it as an err
        let l = lines.first()?;
        // a sys-dev word's reply must carry its prefix (or be the bare `err reason=`): anything else does not parse
        if let Some(prefixes) = sysdev_prefixes(word)
            && !prefixes.iter().any(|p| l.starts_with(p))
            && !l.starts_with("err reason=")
        {
            return None;
        }
        let err = line_err(l).then(|| (*l).to_string());
        return Some(Reply { records: Vec::new(), err });
    }
    let schema = reply_schema(word);
    let head = schema.first().map(|(t, _)| *t)?;
    let mut mine: Vec<&str> = Vec::new();
    for &l in lines {
        if let Some(tag) = record_of(l, schema) {
            if (tag == head) == mine.is_empty() {
                mine.push(l);
            }
        } else if l == "ok" && !mine.is_empty() {
            mine.push(l);
            return diag::parse_reply(&mine.join("\n")).ok();
        } else if mine.is_empty()
            && l.strip_prefix("err reason=")
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        {
            return diag::parse_reply(l).ok();
        }
    }
    None
}

/// A wifi or bt word's reply (#871, #873): `wifi ...` lines (a scan list has several), each free text, then `ok`; or `err reason=<x>` before
/// any. They are not `tag key=value` records, so the reply carries none; only its terminator counts. Other lines are ignored.
fn pick_own_reply(own: &str, lines: &[&str]) -> Option<Reply> {
    let mut seen = false;
    for &l in lines {
        if l.starts_with(own) {
            seen = true;
        } else if l == "ok" && seen {
            return Some(Reply { records: Vec::new(), err: None });
        } else if !seen {
            let r = l.strip_prefix("err reason=")?;
            if !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Some(Reply { records: Vec::new(), err: Some(r.to_string()) });
            }
        }
    }
    None
}

/// The exchanges in a capture log. Between the helper's `--- send <word>` and `--- reply <word> <status>` markers,
/// only its `--- got <line>` lines (the reply as it accepted it) are read, and they are checked again by
/// [`pick_reply`]; the UART text around them is log output. A word without its markers is `not sent`.
pub fn send_replies(log: &str, words: &[String]) -> Vec<SendReply> {
    // pacing words (#816) are never written, so they have no exchange: the console words alone are matched
    let words: Vec<&String> = words.iter().filter(|w| !crate::remote::is_pace_word(w)).collect();
    let mut found: Vec<SendReply> = Vec::new();
    let mut open: Option<(String, Vec<&str>, bool)> = None;
    for line in log.lines().map(|l| l.trim_end_matches('\r')) {
        if let Some(w) = line.strip_prefix("--- send ") {
            open = Some((w.to_string(), Vec::new(), false));
        } else if let (Some(w), Some((word, _, resent))) = (line.strip_prefix("--- resend "), open.as_mut()) {
            *resent |= w == word;
        } else if let Some(rest) = line.strip_prefix("--- reply ") {
            let Some((word, got, resent)) = open.take() else { continue };
            let status = rest.strip_prefix(word.as_str()).map_or("garbled", |s| s.trim()).to_string();
            let reply = (status == "ok" || status == "err").then(|| pick_reply(&word, &got)).flatten();
            found.push(SendReply { word, status, reply, resent });
        } else if let (Some(g), Some((_, got, _))) = (line.strip_prefix("--- got "), open.as_mut()) {
            got.push(g);
        }
    }
    words
        .iter()
        .enumerate()
        .map(|(i, w)| match found.get(i).filter(|f| &f.word == *w) {
            Some(f) => f.clone(),
            None => SendReply { word: (*w).clone(), status: "not_sent".into(), reply: None, resent: false },
        })
        .collect()
}

/// The pacing gates that never opened (#816) and the cuts whose text never came (#734): the helper's
/// `--- pace until <text> timeout` and `--- pace cut <ms> <text> never` lines, one problem each.
pub fn pace_problems(log: &str) -> Vec<String> {
    log.lines()
        .filter_map(|l| l.trim_end_matches('\r').strip_prefix("--- pace "))
        .filter_map(|l| {
            if let Some(text) = l.strip_prefix("until ").and_then(|l| l.strip_suffix(" timeout")) {
                return Some(format!(
                    "send until {text}: the text was not printed, so the words after it were not sent"
                ));
            }
            let cut = l.strip_prefix("cut ")?.strip_suffix(" never")?;
            Some(format!("send cut {cut}: the text was not printed before the word ended, so nothing was cut"))
        })
        .collect()
}

/// The problems the sends add to the run's verdict.
pub fn send_problems(replies: &[SendReply]) -> Vec<String> {
    let mut p: Vec<String> = replies
        .iter()
        .filter(|r| !r.ok())
        .map(|r| match (&r.status[..], &r.reply) {
            ("ok", None) | ("err", None) => format!("send {}: the reply does not parse", r.word),
            (_, Some(Reply { err: Some(e), .. })) => format!("send {}: err {e}", r.word),
            ("no_reply", _) if is_c6(&r.word) => format!("send {}: c6 reply missing", r.word),
            (s, _) => format!("send {}: {s}", r.word),
        })
        .collect();
    p.extend(
        replies
            .iter()
            .filter(|r| r.resent && !retry_ok(&r.word))
            .map(|r| format!("send {}: written twice, but it changes state", r.word)),
    );
    p
}

/// `{"sends": [{"command", "status", "reply": <diag reply JSON> | null}]}`.
pub fn sends_json(replies: &[SendReply]) -> Json {
    let items = replies
        .iter()
        .map(|r| {
            Json::obj(vec![
                ("command", Json::str(&r.word)),
                ("status", Json::str(&r.status)),
                ("reply", r.reply.as_ref().map_or(Json::Null, |rep| diag::reply_json(&r.word, rep))),
            ])
        })
        .collect();
    Json::obj(vec![("sends", Json::Arr(items))])
}

/// Upload the checked image and run it, with its sends. `bin` must come from [`prepare`].
pub fn load_ram(t: &mut dyn Transport, port: &str, bin: &[u8], o: &LoadRamOpts) -> Result<(RunResult, Vec<SendReply>)> {
    gate(bin)?; // again: the caller may not have used prepare()
    crate::remote::send_words_ok(&o.send, o.reply_secs).map_err(crate::error::BenchError::Usage)?;
    ops::upload_checked(t, bin, RemoteFile::Image)?;
    t.put_helper(CAPTURE_PY.as_bytes())?;
    let cap = Capture {
        port: port.to_string(),
        mode: CaptureMode::LoadRam,
        secs: o.secs,
        boot_secs: o.secs, // a probe may print no v3 banner: no separate boot timeout
        baud: crate::esptool::BAUD,
        console_baud: 115200,
        follow: o.follow,
        ready_secs: 0,
        send: o.send.clone(),
        reply_secs: o.reply_secs,
    };
    // the helper ends the run after the last reply: no END is expected then
    let follow = o.follow || !o.send.is_empty();
    let mut r = ops::judge(t.run(&Remote::Capture(cap))?, &Judge { follow, ..o.judge.clone() }, None)?;
    let replies = send_replies(&r.log, &o.send);
    r.problems.extend(send_problems(&replies));
    r.problems.extend(pace_problems(&r.log));
    Ok((r, replies))
}

pub fn read_input(p: &Path) -> Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| crate::error::BenchError::Usage(format!("no such image {}: {e}", p.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::tests::{binimg, elf};
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    fn opts() -> LoadRamOpts {
        LoadRamOpts { secs: 20, follow: false, judge: Judge::default(), send: Vec::new(), reply_secs: 3 }
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    /// What the helper prints for a console session (#660's reply grammar, the helper's markers).
    const SESSION: &str = "lichen-v3 abc platform esp32p4\nkernel ready\n\n--- send ver\nver\nI (9) app: tick n=1\n\
ver kernel=v3 stage=9be7 build=abc\nok\n\n--- got ver kernel=v3 stage=9be7 build=abc\n\n--- got ok\n\n--- reply ver ok\n\
\n--- send boot\nboot slot=1 reset=poweron count=3 apps=all degraded=-\nok\n\n--- got boot slot=1 reset=poweron count=3 apps=all degraded=-\n\n--- got ok\n\
\n--- reply boot ok\n";

    /// #930, #931: replies as the kernel prints them today (`p4up err reason=busy` is from a bench log, the others from
    /// the kernel's format strings and kcore's console test).
    #[test]
    fn todays_boot_install_and_wifi_replies_are_judged() {
        let ok: [(&str, &[&str]); 13] = [
            ("boot", &["boot slot=1 reset=poweron count=3 apps=all degraded=-", "ok"]),
            ("boot", &["boot slot=1 reset=poweron count=3 apps=none degraded=safe", "ok"]),
            ("c6up sd /c6/fw.c6img", &["c6up ok fw=0000abcd slot=b"]),
            ("c6up status", &["c6up status step=idle state=running"]),
            ("p4up put ab", &["p4up put have=40/168"]),
            ("p4up verify", &["p4up verified key=0000000000000000 version=3 link=1 len=2048 sha8=00000000"]),
            ("p4up sd /up/kernel.slot.bin", &["p4up written slot=b sha8=00000000 c6fw=0000abcd: next p4up c6 sd|usb"]),
            ("p4up c6 upload 2048", &["p4up trial slot=b sha8=00000000 c6fw=0000abcd seq=2: reboot to try it"]),
            ("p4up status", &["p4up status phase=idle slot=a taken=0/0"]),
            ("pkg list", &["pkg publishers=0"]),
            ("wifi status", &["wifi status state=2 rssi=-60 kind=none halted=false", "ok"]),
            ("wifi list", &["wifi list n=0", "ok"]),
            ("wifi join", &["wifi join sent=true", "ok"]),
        ];
        for (word, lines) in ok {
            let r = pick_reply(word, lines).unwrap_or_else(|| panic!("{word}: {lines:?}"));
            assert_eq!(r.err, None, "{word}");
        }
        let err = [
            ("p4up sd /sys/c6/0000abcd.c6img", "p4up err reason=busy"),
            ("c6up sd /c6/fw.c6img", "c6up err reason=busy"),
            ("c6up status", "c6up err reason=no_manager"),
            ("pkg add 00", "pkg add err reason=full"),
            ("wifi scan", "err reason=busy"),
        ];
        for (word, line) in err {
            assert!(pick_reply(word, &[line]).is_some_and(|r| r.err.is_some()), "{word}: {line}");
        }
        // an unknown reply never passes: another word's line, a half one, or the old `boot` without its new keys
        let unknown: [(&str, &[&str]); 11] = [
            ("boot", &["boot slot=1 reset=poweron count=3", "ok"]),
            ("c6up sd /c6/fw.c6img", &["c6up begin slot=b"]),
            ("c6up sd /c6/fw.c6img", &["p4up ok"]),
            ("c6up status", &["c6up ok fw=0000abcd slot=b"]),
            ("p4up verify", &["c6up ok fw=0000abcd slot=b"]),
            ("p4up sd /up/kernel.slot.bin", &["p4up begin slot=b len=2048"]),
            ("p4up c6 sd /up/fw.c6img", &["c6up begin slot=b"]),
            ("p4up status", &["unknown command"]),
            ("pkg list", &["pkgs=0"]),
            ("wifi status", &["wifi status state=2 rssi=-60 kind=none halted=false"]),
            ("wifi status", &["ok"]),
        ];
        for (word, lines) in unknown {
            assert_eq!(pick_reply(word, lines), None, "{word}: {lines:?}");
        }
    }

    #[test]
    fn sysdev_line_replies_per_word_848() {
        let cases = [
            ("key home", "key ok n=2", "key err reason=unknown_key"),
            ("keys a b", "key ok n=4", "key err reason=too_long"),
            ("power off", "power ok", "power err errno=-16"),
            ("setting get k", "setting get key=k caps=0 value=1", "setting get key=k caps=0 err=-2"),
        ];
        for (word, ok, err) in cases {
            let r = pick_reply(word, &[ok]).unwrap_or_else(|| panic!("{word} ok"));
            assert!(r.err.is_none(), "{word}: {r:?}");
            let r = pick_reply(word, &[err]).unwrap_or_else(|| panic!("{word} err"));
            assert!(r.err.is_some(), "{word}: {r:?}");
            // the console's own refusal of a line it cannot parse ends it as err
            let r = pick_reply(word, &["err reason=bad_line"]).unwrap();
            assert!(r.err.is_some(), "{word}");
            // a reply that is not this word's line does not parse
            assert!(pick_reply(word, &["kernel ready"]).is_none(), "{word}");
        }
    }

    #[test]
    fn the_wifi_words_reply_with_their_own_lines_then_ok_or_err_871() {
        let cases: [(&str, &[&str]); 8] = [
            ("bt start", &["bt start asked"]),
            ("bt info", &["bt info phase=on tx=3 rx=3 bad=0", "bt info hci=12 rev=0x1"]),
            ("bt stop", &["bt stop asked"]),
            ("wifi scan", &["wifi scan asked"]),
            (
                "wifi list",
                &[
                    "wifi list n=2",
                    "wifi ap i=0 ssid=\"a\" bssid=00:00:00:00:00:00 ch=1 rssi=-40 auth=Wpa2",
                    "wifi ap i=1 ssid=\"b\" bssid=00:00:00:00:00:01 ch=6 rssi=-60 auth=Open",
                ],
            ),
            ("wifi status", &["wifi status state=2 rssi=-50 kind=none halted=false"]),
            ("wifi join", &["wifi join sent=true"]),
            ("wifi leave", &["wifi leave sent"]),
        ];
        for (word, recs) in cases {
            let mut got = recs.to_vec();
            got.push("ok");
            let r = pick_reply(word, &got).unwrap_or_else(|| panic!("{word}"));
            assert!(r.err.is_none(), "{word}");
            // without the terminator, or with a bare ok, it does not parse
            assert!(pick_reply(word, recs).is_none(), "{word}");
            assert!(pick_reply(word, &["ok"]).is_none(), "{word}");
            assert!(!retry_ok(word), "{word}");
        }
        let r = pick_reply("wifi scan", &["err reason=busy"]).unwrap();
        assert_eq!(r.err.as_deref(), Some("busy"));
        assert!(pick_reply("wifi scan", &["kernel ready"]).is_none());
        assert!(pick_reply("bt info", &["wifi list n=0", "ok"]).is_none(), "another word's line");
    }

    #[test]
    fn dev_words_take_their_one_line_as_the_reply_and_are_never_resent() {
        let r = pick_reply("c6link burst 10", &["c6link burst n=10 ok"]).unwrap();
        assert_eq!((r.err, r.records.len()), (None, 0));
        let r = pick_reply("svckill 3", &["svckill service=3 err=busy"]).unwrap();
        assert_eq!(r.err.as_deref(), Some("svckill service=3 err=busy"));
        assert!(pick_reply("c6link status", &[]).is_none());
        assert!(!retry_ok("c6link start") && !retry_ok("svckill 3"));
        for w in ["key home", "keys a b", "power off", "setting get x"] {
            assert!(!retry_ok(w), "{w}");
        }
    }

    #[test]
    fn sends_are_passed_on_and_their_replies_judged() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = SESSION.as_bytes().to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        let o = LoadRamOpts { follow: true, send: words(&["ver", "boot"]), ..opts() };
        let (r, replies) = load_ram(&mut b, P, &img, &o).unwrap();
        assert!(r.pass(), "{:?}", r.problems);
        assert!(b.log.last().unwrap().ends_with(" send 3 ver boot"), "{}", b.log.last().unwrap());
        assert!(replies.iter().all(SendReply::ok), "{replies:?}");
        let ver = replies[0].reply.as_ref().unwrap();
        assert_eq!(ver.find("ver").find(|r| r.get("kernel").is_some()).unwrap().get("stage"), Some("9be7"));
        let j = sends_json(&replies).render();
        assert!(j.contains("\"command\": \"boot\"") && j.contains("\"count\": \"3\""), "{j}");
        assert!(!b.wrote(), "RAM only");
    }

    #[test]
    fn an_err_a_timeout_or_a_word_never_sent_fails_the_run() {
        let log = "lichen-v3 a platform p\nkernel ready\n--- send wdt\nerr reason=unknown_command\n\
--- got err reason=unknown_command\n--- reply wdt err\n--- send up\n--- resend up\n--- reply up no_reply\n";
        let replies = send_replies(log, &words(&["wdt", "up", "help"]));
        let st: Vec<&str> = replies.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(st, ["err", "no_reply", "not_sent"]);
        assert_eq!(
            send_problems(&replies),
            ["send wdt: err unknown_command", "send up: no_reply", "send help: not_sent"]
        );
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = log.as_bytes().to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        let o = LoadRamOpts { follow: true, send: words(&["wdt", "up", "help"]), ..opts() };
        assert!(!load_ram(&mut b, P, &img, &o).unwrap().0.pass());
    }

    /// review-660b L2: the strict grammar, with log noise (and another command's late reply) between the lines.
    #[test]
    fn a_reply_is_only_its_own_tagged_lines_and_terminator() {
        let lines = [
            "I (12) app: tick n=3",
            "ver kernel=late stage=x build=y", // another command's late reply
            "heartbeat beat=7",
            "mem pools=1 procs=1",
            "sched: idle 98%",
            "ecc errors=3 addr=0x00a80b4c bit=9", // #917: the PSRAM ECC record
            "pool name=dma_a total=61440 used=4096 peak=8192",
            "proc pid=3 name=noise state=run cycles=1", // a ps record: not mem's
            "memproc pid=1 name=init used=512",
            "ok",
        ];
        let r = pick_reply("mem", &lines).unwrap();
        let tags: Vec<&str> = r.records.iter().map(|x| x.tag.as_str()).collect();
        assert_eq!(tags, ["mem", "ecc", "pool", "memproc"]);
        assert_eq!(pick_reply("ver", &["noise x=1", "ok"]), None, "an ok without its head record is not ver's");
        assert_eq!(pick_reply("ver", &["ok", "ver kernel=a stage=b build=c", "ok"]).unwrap().records.len(), 1);
        // #659 phase 2e: ipc's idle line per core
        let ipc = [
            "ipc sent=1 recv=1 dropped=0 syscalls=1",
            "idle core=0 kcycles=0 tick=0 bell=70 other=0 held=0 masked=0",
            "idle core=1 kcycles=2050 tick=6 bell=64 other=0 held=0 masked=0",
            "ok",
        ];
        let tags: Vec<String> = pick_reply("ipc", &ipc).unwrap().records.into_iter().map(|x| x.tag).collect();
        assert_eq!(tags, ["ipc", "idle", "idle"]);
        let e = pick_reply("wdt", &["log a=b", "err reason=unknown_command"]).unwrap();
        assert_eq!(e.err.as_deref(), Some("unknown_command"));
        // review-674 L1: exact keys in order, the head first and once, err only before any record
        let strict = pick_reply(
            "mem",
            &[
                "pool name=x total=1 used=1 peak=1", // before the head
                "mem pools=1 procs=1",
                "mem pools=9 procs=9",                          // a second head
                "pool name=dma total=10 used=4 peak=5 extra=1", // a key too many
                "pool total=10 name=dma used=4 peak=5",         // keys out of order
                "pool name=dma total=10 used=4 peak=5",
                "err reason=busy", // after a record: not this reply's end
                "ok",
            ],
        )
        .unwrap();
        let got: Vec<String> =
            strict.records.iter().map(|r| format!("{} {:?}", r.tag, r.get("pools").or(r.get("name")))).collect();
        assert_eq!(got, ["mem Some(\"1\")", "pool Some(\"dma\")"]);
        assert_eq!(pick_reply("ver", &["ver kernel=a stage=b", "ok"]), None, "a key short");
        assert_eq!(pick_reply("frob", &["frob a=1", "ok"]), None, "no schema, no reply");
        // the log's own UART text is never read: only the helper's accepted lines
        let log = "--- send up\nup ms=999\nok\n--- got up ms=1234\n--- got ok\n--- reply up ok\n";
        let got = send_replies(log, &words(&["up"]));
        assert_eq!(got[0].reply.as_ref().unwrap().records[0].get("ms"), Some("1234"));
    }

    #[test]
    fn run_and_kill_are_never_retried() {
        assert!(retry_ok("ver") && retry_ok("mem") && !retry_ok("run heartbeat") && !retry_ok("kill 3"));
        let log = "--- send ver\n--- resend ver\n--- got ver kernel=a stage=b build=c\n--- got ok\n--- reply ver ok\n\
--- send run heartbeat\n--- resend run heartbeat\n--- got run app=heartbeat state=requested\n--- got ok\n\
--- reply run heartbeat ok\n";
        let r = send_replies(log, &words(&["ver", "run heartbeat"]));
        assert_eq!(send_problems(&r), ["send run heartbeat: written twice, but it changes state"]);
    }

    #[test]
    fn bad_send_words_never_reach_the_flash_host() {
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        for bad in [
            words(&["ver;reboot"]),
            words(&["VER"]),
            vec!["a".repeat(33)],
            vec!["ver".to_string(); crate::remote::SEND_MAX + 1],
        ] {
            let mut b = FakeBadge::new(&badge_table());
            let o = LoadRamOpts { follow: true, send: bad.clone(), ..opts() };
            assert!(matches!(load_ram(&mut b, P, &img, &o), Err(crate::error::BenchError::Usage(_))), "{bad:?}");
            assert!(b.ops.is_empty(), "{bad:?}: nothing reached the flash host");
        }
    }

    #[test]
    fn a_flash_mapped_image_is_refused_before_upload() {
        assert!(prepare(&binimg(0x4FF10000, &[(0x42000000, 16)]), |_| unreachable!()).is_err());
        let mut b = FakeBadge::new(&badge_table());
        assert!(load_ram(&mut b, P, &binimg(0x4FF10000, &[(0x42000000, 16)]), &opts()).is_err());
        assert!(b.ops.is_empty(), "nothing reached the flash host");
    }

    #[test]
    fn an_elf_is_converted_and_the_conversion_is_checked_too() {
        let e = elf(&[(0x4FF10000, 0x100, 0x100)]);
        let good = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        assert_eq!(prepare(&e, |_| Ok(good.clone())).unwrap(), good);
        let bad = binimg(0x4FF10000, &[(0x40000000, 0x100)]);
        assert!(prepare(&e, |_| Ok(bad.clone())).is_err());
    }

    #[test]
    fn a_clean_run_passes_and_writes_no_flash() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = include_bytes!("../../tools/fixtures/perflab-smoke.log").to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        let (r, _) = load_ram(&mut b, P, &img, &opts()).unwrap();
        assert!(!b.wrote());
        assert_eq!(b.files[&RemoteFile::Image], img);
        assert!(b.log.last().unwrap().contains("capture.py load-ram"));
        assert_eq!(r.capture_code, 0);
    }

    #[test]
    fn a_probe_without_banner_passes_unless_asked_and_follow_needs_no_end() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = b"CHECK x PASS\nEND ok\n".to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x10)]);
        assert!(load_ram(&mut b, P, &img, &opts()).unwrap().0.pass());
        let need = LoadRamOpts { judge: Judge { need_banner: true, ..Judge::default() }, ..opts() };
        assert!(!load_ram(&mut b, P, &img, &need).unwrap().0.pass());
        b.capture_output = b"CHECK x PASS\n".to_vec();
        assert!(!load_ram(&mut b, P, &img, &opts()).unwrap().0.pass());
        assert!(load_ram(&mut b, P, &img, &LoadRamOpts { follow: true, ..opts() }).unwrap().0.pass());
    }

    // ---- #732: the #720 C6 dev commands ----

    /// What the helper prints for a c6 session: the kernel's progress and log lines, then the accepted reply.
    const C6_SESSION: &str = "kernel ready\n--- send c6 info\nc6prog op=info phase=enter\nc6log ESP-ROM:esp32c6\n\
c6info chip=13 flags=0x0 crypt=0 secure_boot=0 flash_crypt=0 secure_download=0 api=0 magic=0x2ce0806f dark_ms=4123\n\
c6read head=e9030220 rom_md5_4k=aa p4_md5_4k=aa match=1\nok\n\
--- got c6info chip=13 flags=0x0 crypt=0 secure_boot=0 flash_crypt=0 secure_download=0 api=0 magic=0x2ce0806f dark_ms=4123\n\
--- got c6read head=e9030220 rom_md5_4k=aa p4_md5_4k=aa match=1\n--- got ok\n--- reply c6 info ok\n\
--- send c6 write c6img\nc6prog op=write phase=check\nc6fail op=write phase=write dark_ms=90000 held=rom\nerr reason=md5\n\
--- got c6fail op=write phase=write dark_ms=90000 held=rom\n--- got err reason=md5\n--- reply c6 write c6img err\n";

    #[test]
    fn c6_replies_parse_and_a_c6_err_fails_the_run() {
        let words = words(&["c6 info", "c6 write c6img"]);
        let r = send_replies(C6_SESSION, &words);
        assert!(r[0].ok(), "{:?}", r[0]);
        let info = r[0].reply.as_ref().unwrap();
        assert_eq!(info.records.iter().map(|x| x.tag.as_str()).collect::<Vec<_>>(), ["c6info", "c6read"]);
        assert_eq!(info.records[0].get("secure_boot"), Some("0"));
        let write = r[1].reply.as_ref().unwrap();
        assert_eq!((write.records[0].tag.as_str(), write.err.as_deref()), ("c6fail", Some("md5")));
        assert_eq!(send_problems(&r), ["send c6 write c6img: err md5"]);
    }

    #[test]
    fn c6_progress_and_log_lines_are_never_part_of_a_reply() {
        let lines = [
            "c6prog op=write phase=write done=1 total=4",
            "c6retry op=write try=2 reason=md5 phase=write",
            "c6log I (31) boot: ESP-IDF",
            "ok",
        ];
        assert_eq!(pick_reply("c6 write c6img", &lines), None, "an ok with no C6 record before it ends nothing");
        let lines = ["c6log c6write parts=4", "c6write parts=4 baud=921600 label=abc dark_ms=50000", "ok"];
        let r = pick_reply("c6 write c6img", &lines).unwrap();
        assert_eq!((r.records.len(), r.err.is_none()), (1, true));
        assert!(pick_reply("c6 status", &["err reason=busy"]).is_some_and(|r| r.err.as_deref() == Some("busy")));
    }

    #[test]
    fn c6_words_are_never_resent_and_a_missing_reply_is_named() {
        for w in ["c6 status", "c6 info", "c6 write c6img", "c6 sdio", "c6 rom", "c6 reset"] {
            assert!(!retry_ok(w), "{w}");
        }
        assert!(retry_ok("ver") && retry_ok("mem"), "#660 words keep their one retry");
        let log = "--- send c6 write c6img\n--- c6 reply missing c6 write c6img\n--- reply c6 write c6img no_reply\n";
        let r = send_replies(log, &words(&["c6 write c6img", "c6 status"]));
        assert_eq!(send_problems(&r), ["send c6 write c6img: c6 reply missing", "send c6 status: not_sent"]);
    }

    #[test]
    fn a_verified_write_with_an_empty_label_passes() {
        // rev-732 L2: a bundle may have an empty label; capture.py frames `label=` as a record, so must this side
        let log = "--- send c6 write c6img\n--- got c6write parts=2 baud=921600 label= dark_ms=5000\n--- got ok\n\
--- reply c6 write c6img ok\n";
        let r = send_replies(log, &words(&["c6 write c6img"]));
        assert!(r[0].ok(), "{:?}", r[0]);
        let rec = &r[0].reply.as_ref().unwrap().records;
        assert_eq!((rec.len(), rec[0].get("label"), rec[0].get("parts")), (1, Some(""), Some("2")));
        assert!(send_problems(&r).is_empty());
    }

    #[test]
    fn the_660_replies_are_judged_as_before() {
        // a c6-shaped record is not a reply to a #660 word, and a #660 record is not a reply to a c6 word
        assert_eq!(pick_reply("ver", &["c6status busy=0", "ok"]), None);
        assert_eq!(pick_reply("c6 status", &["ver kernel=a stage=b build=c", "ok"]), None);
        assert!(pick_reply("ver", &["ver kernel=a stage=b build=c", "ok"]).is_some());
    }
}
