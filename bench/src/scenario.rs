//! `scenario <name>` (#809): a hardware test procedure as a small TOML file under `bench/scenarios/`, so a new row
//! needs no Rust. This module is the pure part: the file's model, its parser and the send-word allowlist; the runner
//! that drives the badge is [`crate::scenario_run`].
//!
//! ```toml
//! name = "first-interactive-boot"
//! about = "what the row proves"
//! profile = "esp32p4 sys-bench"        # the image profile the --image comes from (documentation, shown in the log)
//!
//! [step.01]                            # steps run in key order
//! kind = "reset"                       # flash | reset | load-ram | set-trial
//! secs = 40                            # capture length; an expect that has not matched by then is a timeout
//! send = "c6link start;c6link status"  # console words, `;` separated, each on the allowlist below; they are written
//!                                      # once `kernel ready` is seen (or after a grace), one after the other reply
//!                                      # `cut 150 c6mgr: > stage-write` right before the last word (#734) resets the
//!                                      # badge 150 ms after that line, in the middle of what the word does (or, before
//!                                      # an `until`, of what the badge does by itself); the step ends there, and the
//!                                      # next one, a reset, shows how the badge gets over it. Before an `until` it
//!                                      # reads on: the gate then waits for its text in the badge's next start
//! linger = 20                          # keep capturing until `kernel ready` + this many s (0: a send step ends at its
//!                                      # last reply), so the events the words cause are in the log
//! ordered = true                       # the expects must match in this order
//! allow-crash = true                   # a crash line is expected here (a rollback row), not a failure
//! expect.01 = "svc: Home up"           # regex (crate::minire) that must match a line
//! absent.01 = "failed for good"        # regex that must match no line
//! perf.01 = "boot ready_ms <= 4000"    # PERF <metric> <key> <op> <number>
//! ```
use crate::minire::Regex;
use crate::minitoml::{self, Table, Value};

/// What a step does to the badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Write `--image` into `--slot` (no reset); at most once per scenario ("flash once per session").
    Flash,
    /// Hard-reset (EN) into what the badge holds and capture.
    Reset,
    /// Load `--ram-image` into RAM and capture.
    LoadRam,
    /// Make `--slot` TRIAL for `--image`'s sha (the set-trial verb) and reset.
    SetTrial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Ge,
    Le,
    Eq,
}

#[derive(Debug, Clone)]
pub enum Check {
    Expect(Regex, String),
    Absent(Regex, String),
    Perf {
        metric: String,
        key: String,
        op: Op,
        value: f64,
    },
    /// `gain.NN = "<from> <to> <min>"` (#950): on the last line that has both `from=` and `to=`, `to - from >= min`.
    Gain {
        from: String,
        to: String,
        min: u64,
    },
}

#[derive(Debug, Clone)]
pub struct Step {
    pub id: String,
    pub kind: Kind,
    pub secs: u32,
    pub boot_secs: u32,
    pub send: Vec<String>,
    pub reply_secs: u32,
    pub linger: u32,
    pub ordered: bool,
    pub allow_crash: bool,
    /// A flash step that a run without `--image` skips (a RAM-only run, #816); other flash steps need `--image`.
    pub optional: bool,
    /// The step's capture gets the `--upload` file on the flash host (#861): the words `p4up upload` and `p4up c6 upload`.
    pub upload: bool,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone)]
pub struct Scenario {
    pub name: String,
    pub about: String,
    pub profile: String,
    pub steps: Vec<Step>,
}

/// The scenarios built into the binary (so an agent's installed bench carries only what main reviewed and installed).
pub const BUILTIN: &[(&str, &str)] = &[
    ("c6-link", include_str!("../scenarios/c6-link.toml")),
    ("clock-wdt", include_str!("../scenarios/clock-wdt.toml")),
    ("first-interactive-boot", include_str!("../scenarios/first-interactive-boot.toml")),
    ("boot-rollback", include_str!("../scenarios/boot-rollback.toml")),
    ("compositor-recovery", include_str!("../scenarios/compositor-recovery.toml")),
    ("update-usb", include_str!("../scenarios/update-usb.toml")),
    ("update-sd", include_str!("../scenarios/update-sd.toml")),
    ("update-refused", include_str!("../scenarios/update-refused.toml")),
    ("update-second-install", include_str!("../scenarios/update-second-install.toml")),
];

pub fn builtin(name: &str) -> Result<Scenario, String> {
    match BUILTIN.iter().find(|(n, _)| *n == name) {
        Some((_, text)) => parse(text),
        None => {
            let known: Vec<&str> = BUILTIN.iter().map(|(n, _)| *n).collect();
            Err(format!("no built-in scenario '{name}' (known: {}; or --file <scenario.toml>)", known.join(", ")))
        }
    }
}

/// Digits only, 1..=`max_len` of them (the guard's `[0-9]{1,n}`).
fn num(t: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit())
}

fn nums(t: &[&str], min: usize, max: usize, max_len: usize) -> bool {
    (min..=max).contains(&t.len()) && t.iter().all(|x| num(x, max_len))
}

/// 1..=8 lowercase hex digits (the guard's `[0-9a-f]{1,8}`).
fn hex_word(x: &str) -> bool {
    (1..=8).contains(&x.len()) && x.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The words a scenario may send: the same exact allowlist the agents' guard applies to quoted `--send` values
/// (`c6link <verb> <numbers>`, `svckill <n>`, `c6 status|info|rom|reset`, `c6 log <1..120>`), plus the read-only console words.
/// A scenario file is therefore never a way past the guard: `c6 write c6img`, `c6 sdio`, `run` and `kill` stay out.
/// The storage words (`fs ...`) are here and need the guard's matching row before a `--send` may carry them.
pub fn send_allowed(w: &str) -> bool {
    // a pacing word (#816) is host-side: capture.py holds the next word on it and never writes it
    if crate::remote::is_pace_word(w) {
        return crate::remote::pace_word_ok(w);
    }
    let t: Vec<&str> = w.split(' ').collect();
    match t.as_slice() {
        ["ver" | "boot" | "up" | "clk" | "mem" | "ps" | "ipc" | "faults" | "wdt"] => true,
        ["c6", "status" | "info" | "rom" | "reset"] => true,
        ["c6", "log", n] => num(n, 3) && n.parse::<u32>().is_ok_and(|v| (1..=120).contains(&v)) && !n.starts_with('0'),
        ["svckill", n] => num(n, 5),
        ["c6link", "start" | "reset" | "status"] | ["c6link", "bl", "get"] => true,
        ["c6link", "burst", n] => num(n, 5),
        ["c6link", "echo", rest @ ..] => nums(rest, 1, 4, 5),
        ["c6link", "diag", rest @ ..] => rest.first().is_some_and(|k| num(k, 3)) && nums(&rest[1..], 0, 4, 5),
        ["c6link", "bl", "set", a, b] => num(a, 3) && num(b, 3),
        // #631: the reboot of the sys-dev image (power off would end the run, so it stays out)
        ["power", "reboot"] => true,
        // #844: key injection of the sys-dev image (same grammar as kcore::keycmd, mirrored here)
        ["key", k] => key_ok(k),
        ["key", k, "down" | "up" | "tap"] => key_ok(k),
        ["keys", rest @ ..] => (1..=8).contains(&rest.len()) && rest.iter().all(|k| key_ok(k)),
        // #942: a paced repeat, expanded on the host into `keys` and `wait` words (`key_repeat`)
        ["key", _, r] if r.starts_with('x') => key_repeat(w).is_some(),
        // #850: the settings words of the sys-dev image, the guard's row
        ["setting", ..] => crate::remote::setting_word_ok(w),
        // #871: the sys-dev-net Wi-Fi words, argument-free (`join` uses the image's own network; the guard's list, `net` stays out)
        ["wifi", "scan" | "list" | "status" | "join" | "leave"] => true,
        // #917: the PSRAM flip scan of the sys-dev diagnostic image, `psram flips <kib> <fill> <wait ms>` in lowercase hex
        ["psram", "flips", k, f, w] => [k, f, w].iter().all(|x| hex_word(x)),
        // #764: the clock words of the sys-dev image
        // #916: the frame capture of sys-dev-prod and sys-dev-net, read-only; the grammar is the codec's (`screenshot::fbcap::parse`)
        ["screen", ..] => crate::screenshot::fbcap::parse(w, 720, 720).is_ok(),
        ["time", "get"] => true,
        // #764 spike: the LP SRAM / LP timer evidence words
        ["time", "lp"] | ["time", "lp", "arm"] => true,
        ["time", "get", c] => caps_ok(c),
        ["time", "set", s, "manual" | "net" | "netauth"] => num(s, 10),
        ["time", "set", s, "manual" | "net" | "netauth", c] => num(s, 10) && caps_ok(c),
        // #836: the storage words of the sys-dev image, `fs format` included (owner 2026-12-11: the bench owner may
        // format the development badge's card). `fs upload` needs `run --upload`, which a scenario has not.
        ["fs", verb, ..] => *verb != "upload" && crate::remote::fs_word_ok(w),
        // #734: the C6 install words of the sys-dev-net image (#909); `c6up upload` needs `run --upload` too
        ["c6up", verb, ..] => *verb != "upload" && crate::remote::c6up_word_ok(w),
        // #861: the signed manifest (`--manifest`, expanded into `p4up put` chunks and `p4up verify`), the slot image and
        // the C6 bundle of the `--upload` file (expanded with `--p4-len`; a step that has `upload = true`), and the
        // other update words as the allowlist has them
        ["p4up", "manifest" | "upload"] | ["p4up", "c6", "upload"] => true,
        ["pkg", ..] => crate::remote::pkg_word_ok(w),
        ["p4up", ..] => {
            !matches!(t.as_slice(), ["p4up", "upload", _] | ["p4up", "c6", "upload", _])
                && crate::remote::p4up_word_ok(w)
        }
        _ => false,
    }
}

/// The longest repeat of one key (#942): a core app's longest list is about 20 rows.
pub const REPEAT_MAX: usize = 64;
/// Taps in one expanded `keys` word: the app's input queue holds 16 events (8 taps, `inputsvc::QUEUE`), so two taps of
/// margin are left for a single key sent just before. A long key name fits fewer in a word's bytes.
const REPEAT_CHUNK: usize = 6;
/// The longest send word (`remote::send_word_ok`, capture.py WORD).
const WORD_MAX: usize = 32;
/// The pause after each `keys` word of a repeat: its `key ok` only says the edges were queued, not that the app took
/// them.
const REPEAT_WAIT: &str = "wait 1";

/// `key <k> x<1..=REPEAT_MAX>` written out as the words it sends (#942): `keys` words of at most [`REPEAT_CHUNK`] taps
/// and [`WORD_MAX`] bytes, each followed by [`REPEAT_WAIT`], the last too, so a word after it finds the queue drained. None for any other word.
pub fn key_repeat(w: &str) -> Option<Vec<String>> {
    let t: Vec<&str> = w.split(' ').collect();
    let ["key", k, count] = t.as_slice() else { return None };
    let n = count.strip_prefix('x').filter(|n| num(n, 2) && !n.starts_with('0'))?;
    let n: usize = n.parse().ok().filter(|n| *n <= REPEAT_MAX)?;
    if !key_ok(k) {
        return None;
    }
    let per = REPEAT_CHUNK.min((WORD_MAX - "keys".len()) / (k.len() + 1));
    let chunk = |at: usize| format!("keys{}", format!(" {k}").repeat(per.min(n - at)));
    Some((0..n).step_by(per).flat_map(|at| [chunk(at), REPEAT_WAIT.to_string()]).collect())
}

/// The optional `caps=<hex>` of a dev word.
fn caps_ok(c: &str) -> bool {
    c.strip_prefix("caps=")
        .map(|v| v.strip_prefix("0x").unwrap_or(v))
        .is_some_and(|v| (1..=8).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A key token of the dev words (`kcore::keycmd`): a name, one `[a-z0-9]` character, or `k<1..=80>` (the chip's number).
fn key_ok(k: &str) -> bool {
    const NAMES: [&str; 17] = [
        "esc",
        "square",
        "triangle",
        "cross",
        "circle",
        "cloud",
        "diamond",
        "backspace",
        "tab",
        "fn",
        "shift",
        "left",
        "down",
        "right",
        "up",
        "enter",
        "space",
    ];
    if NAMES.contains(&k) {
        return true;
    }
    let b = k.as_bytes();
    if b.len() == 1 {
        return b[0].is_ascii_lowercase() || b[0].is_ascii_digit();
    }
    k.strip_prefix('k')
        .is_some_and(|n| !n.starts_with('0') && n.len() <= 2 && n.parse::<u8>().is_ok_and(|v| (1..=80).contains(&v)))
}

fn str_of<'a>(t: &'a Table, k: &str) -> Result<Option<&'a str>, String> {
    match t.get(k) {
        None => Ok(None),
        Some(Value::Str(s)) => Ok(Some(s)),
        Some(_) => Err(format!("{k} must be a string")),
    }
}

fn int_of(t: &Table, k: &str, default: u32, lo: u32, hi: u32) -> Result<u32, String> {
    match t.get(k) {
        None => Ok(default),
        Some(Value::Num(n)) if n.fract() == 0.0 && (f64::from(lo)..=f64::from(hi)).contains(n) => Ok(*n as u32),
        Some(_) => Err(format!("{k} must be a whole number {lo}..{hi}")),
    }
}

fn flag_of(t: &Table, k: &str) -> Result<bool, String> {
    match t.get(k) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{k} must be true or false")),
    }
}

fn perf_check(s: &str) -> Result<Check, String> {
    let w: Vec<&str> = s.split_whitespace().collect();
    let [metric, key, op, v] = w.as_slice() else {
        return Err(format!("perf '{s}': want '<metric> <key> <op> <number>'"));
    };
    let op = match *op {
        ">=" => Op::Ge,
        "<=" => Op::Le,
        "==" => Op::Eq,
        o => return Err(format!("perf '{s}': operator {o} is not >=, <= or ==")),
    };
    let value = v.parse::<f64>().map_err(|_| format!("perf '{s}': {v} is not a number"))?;
    Ok(Check::Perf { metric: (*metric).into(), key: (*key).into(), op, value })
}

fn gain_check(s: &str) -> Result<Check, String> {
    let w: Vec<&str> = s.split_whitespace().collect();
    let [from, to, min] = w.as_slice() else { return Err(format!("gain '{s}': want '<from key> <to key> <min>'")) };
    let min = min.parse::<u64>().map_err(|_| format!("gain '{s}': {min} is not a whole number"))?;
    Ok(Check::Gain { from: (*from).into(), to: (*to).into(), min })
}

fn checks_of(t: &Table) -> Result<Vec<Check>, String> {
    let mut out = Vec::new();
    for (group, mk) in [("expect", 0), ("absent", 1), ("perf", 2), ("gain", 3)] {
        let Some(v) = t.get(group) else { continue };
        let Value::Table(items) = v else { return Err(format!("{group} needs numbered keys ({group}.01 = ...)")) };
        for (n, v) in items {
            let src = v.as_str().ok_or_else(|| format!("{group}.{n} must be a string"))?;
            out.push(match mk {
                2 => perf_check(src)?,
                3 => gain_check(src)?,
                _ => {
                    let re = Regex::new(src).map_err(|e| format!("{group}.{n}: {e}"))?;
                    if mk == 0 {
                        Check::Expect(re, src.into())
                    } else {
                        Check::Absent(re, src.into())
                    }
                }
            });
        }
    }
    Ok(out)
}

const STEP_KEYS: &[&str] = &[
    "kind",
    "secs",
    "boot-secs",
    "send",
    "reply-secs",
    "linger",
    "ordered",
    "allow-crash",
    "optional",
    "upload",
    "expect",
    "absent",
    "perf",
    "gain",
];

fn step_of(id: &str, t: &Table) -> Result<Step, String> {
    if let Some(k) = t.keys().find(|k| !STEP_KEYS.contains(&k.as_str())) {
        return Err(format!("unknown key '{k}' (known: {})", STEP_KEYS.join(", ")));
    }
    let kind = match str_of(t, "kind")? {
        Some("flash") => Kind::Flash,
        Some("reset") => Kind::Reset,
        Some("load-ram") => Kind::LoadRam,
        Some("set-trial") => Kind::SetTrial,
        other => return Err(format!("kind {other:?}: flash, reset, load-ram or set-trial")),
    };
    let send: Vec<String> =
        str_of(t, "send")?.map(|s| s.split(';').map(|w| w.trim().to_string()).collect()).unwrap_or_default();
    // a repeat counts as the words it expands to, so a too long step fails here and not after the flash
    let written: Vec<String> = send.iter().flat_map(|w| key_repeat(w).unwrap_or_else(|| vec![w.clone()])).collect();
    if written.len() > crate::remote::SEND_MAX {
        return Err(format!("at most {} send words, repeats written out", crate::remote::SEND_MAX));
    }
    if let Some(w) = send.iter().find(|w| !send_allowed(w)) {
        return Err(format!("send word '{w}' is not on the scenario allowlist (see scenario.rs send_allowed)"));
    }
    let secs = int_of(t, "secs", 30, 1, 3600)?;
    let reply_secs = int_of(t, "reply-secs", 5, 1, 60)?;
    crate::remote::send_time_ok(&written, reply_secs)?;
    if !crate::remote::cut_place_ok(&written) {
        return Err("a cut stands right before the step's last word, which is no c6 word".into());
    }
    let step = Step {
        id: id.into(),
        kind,
        secs,
        boot_secs: int_of(t, "boot-secs", secs.min(15), 1, 3600)?.min(secs),
        send,
        reply_secs,
        linger: int_of(t, "linger", 0, 0, 600)?,
        ordered: flag_of(t, "ordered")?,
        allow_crash: flag_of(t, "allow-crash")?,
        optional: flag_of(t, "optional")?,
        upload: flag_of(t, "upload")?,
        checks: checks_of(t)?,
    };
    if step.optional && kind != Kind::Flash {
        return Err("optional is for a flash step: a run without --image skips it".into());
    }
    let needs_file = step.send.iter().any(|w| w == "p4up upload" || w == "p4up c6 upload");
    if needs_file && !step.upload {
        return Err(
            "p4up upload words need `upload = true` (the --upload file goes to the flash host for this step)".into()
        );
    }
    let captures = matches!(kind, Kind::Flash | Kind::Reset | Kind::LoadRam);
    if !captures && (!step.send.is_empty() || !step.checks.is_empty()) {
        return Err(format!(
            "a {kind:?} step captures nothing: send and checks belong to a flash, reset or load-ram step"
        ));
    }
    Ok(step)
}

pub fn parse(text: &str) -> Result<Scenario, String> {
    let root = minitoml::parse(text)?;
    let name = str_of(&root, "name")?.ok_or("name is missing")?.to_string();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err(format!("name '{name}': lowercase letters, digits and - only"));
    }
    let about = str_of(&root, "about")?.unwrap_or("").to_string();
    let profile = str_of(&root, "profile")?.ok_or("profile is missing (the image profile the row needs)")?.to_string();
    let Some(Value::Table(steps)) = root.get("step") else { return Err("no [step.NN] tables".into()) };
    let steps = steps
        .iter()
        .map(|(id, v)| match v {
            Value::Table(t) => step_of(id, t).map_err(|e| format!("step {id}: {e}")),
            _ => Err(format!("step {id} must be a [step.{id}] table")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if steps.iter().filter(|s| s.kind == Kind::Flash).count() > 1 {
        return Err("at most one flash step: a scenario flashes once per session".into());
    }
    if let Some(k) = root.keys().find(|k| !["name", "about", "profile", "step"].contains(&k.as_str())) {
        return Err(format!("unknown key '{k}'"));
    }
    Ok(Scenario { name, about, profile, steps })
}

/// What the command line must give for this scenario, checked before the lock and the badge: (`--image` with
/// `--slot`, `--ram-image`).
pub fn needs(sc: &Scenario) -> (bool, bool) {
    let needs_image = |s: &Step| s.kind == Kind::SetTrial || (s.kind == Kind::Flash && !s.optional);
    (sc.steps.iter().any(needs_image), sc.steps.iter().any(|s| s.kind == Kind::LoadRam))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_parses_and_every_file_is_listed() {
        for (n, text) in BUILTIN {
            let sc = parse(text).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert_eq!(&sc.name, n);
            assert!(!sc.steps.is_empty());
        }
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/scenarios");
        for f in std::fs::read_dir(dir).unwrap() {
            let f = f.unwrap().file_name().into_string().unwrap();
            let stem = f.strip_suffix(".toml").unwrap_or_else(|| panic!("{f}: not a .toml"));
            assert!(BUILTIN.iter().any(|(n, _)| *n == stem), "scenarios/{f} is not in scenario::BUILTIN");
        }
    }

    #[test]
    fn the_send_allowlist_mirrors_the_guard() {
        for ok in [
            "wifi scan",
            "wifi list",
            "wifi status",
            "wifi join",
            "wifi leave",
            "psram flips 80 0 3a98",
            "psram flips 400 ffffffff ea60",
            "c6link start",
            "c6link status",
            "c6link reset",
            "c6link burst 10",
            "c6link echo 7 8",
            "c6link diag 2 12345",
            "c6link diag 200",
            "c6link bl get",
            "c6link bl set 50 0",
            "svckill 3",
            "c6 status",
            "c6 rom",
            "c6 reset",
            "c6 log 120",
            "mem",
            "boot",
            "power reboot",
            "key enter",
            "key esc down",
            "key a up",
            "key k61 tap",
            "keys left left enter",
            "keys a b c d e f g h",
            "time get",
            "time lp",
            "time lp arm",
            "time set 1797000000 manual",
            "time set 1797000000 netauth caps=200",
            "setting get display.brightness",
            "setting set display.brightness 30 caps=0x4",
            "fs check",
            "fs check deep",
            "fs format foreign",
            "fs format blank",
            "fs wipe corrupt",
            "fs rm /apps/hello/app.elf",
            "fs sum /apps/hello/app.elf",
            "fs abort",
            "c6up status",
            "c6up abort",
            "c6up sd /c6/fw.c6img",
        ] {
            assert!(send_allowed(ok), "{ok}");
        }
        for bad in [
            "wifi",
            "wifi net",
            "wifi join lab secret",
            "psram flips",
            "psram flips 80 0",
            "psram flips 80 0 3A98",
            "psram flips 123456789 0 1",
            "psram flips 80 0 1 2",
            "psram fill 80 0 1",
            "c6link flash",
            "c6link",
            "c6link echo hello",
            "c6link diag 2 abc",
            "c6link burst -1",
            "c6link burst 123456",
            "c6link bl set 50",
            "c6 write c6img",
            "c6 sdio",
            "c6 rom now",
            "c6 reset 1",
            "c6  rom",
            "c6 log 0",
            "c6 log 121",
            "run home",
            "kill 1",
            "svckill x",
            "",
            "c6link  start",
            "power off",
            "power reboot now",
            "power",
            "key",
            "key enter hold",
            "key nokey",
            "key k0",
            "key k81",
            "key k05",
            "keys",
            "keys a b c d e f g h i",
            "keys a  b",
            "time",
            "time set now manual",
            "time set 1797000000 ntp",
            "time get caps=",
            "setting get /etc/x",
            "setting set a.b c;d",
            "setting set a.b c caps=4",
            "setting del a.b",
            "time set 1797000000 net caps=0x123456789",
            "fs",
            "fs format",
            "fs format everything",
            "fs wipe ok",
            "fs rm /apps/../sys",
            "fs upload /apps/a/app.elf",
            "fs put 4 /a",
            "fs data AAAA",
            "fs sum apps/a",
            "fs sum /a/../b",
            "fs sum /a;b",
            "fs sum /A",
            "fs check now",
            "fs append 4 /a",
            "c6up upload",
            "c6up usb 9",
            "c6up sd c6",
            "c6up sd /a/../b",
            "c6up status now",
        ] {
            assert!(!send_allowed(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_key_repeat_is_paced_keys_words_that_are_each_allowed_themselves() {
        let words = key_repeat("key down x12").unwrap();
        let five = "keys down down down down down";
        assert_eq!(words, [five, "wait 1", five, "wait 1", "keys down down", "wait 1"]);
        for n in 1..=REPEAT_MAX {
            let k = ["k80", "down", "backspace"][n % 3];
            let words = key_repeat(&format!("key {k} x{n}")).unwrap();
            let taps: usize = words.iter().map(|w| w.matches(k).count()).sum();
            assert_eq!(taps, n);
            // the queue bound: 8 taps are its 16 events
            assert!(words.iter().all(|w| w.matches(k).count() <= 8), "{words:?}");
            assert!(words
                .iter()
                .all(|w| send_allowed(w) && crate::remote::send_words_ok(std::slice::from_ref(w), 5).is_ok()));
        }
        assert!(send_allowed("key down x20"));
        for bad in ["key down x0", "key down x65", "key down x05", "key down x", "key down x-1", "key down x100"] {
            assert!(!send_allowed(bad), "{bad}");
        }
        for bad in ["key enterr x2", "keys down x2", "key down down x2", "key x2", "run x2"] {
            assert_eq!(key_repeat(bad), None, "{bad}");
        }
        // the step's limit counts the words written out
        let sc = |send: &str| {
            parse(&format!("name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"reset\"\nsecs = 9\nsend = \"{send}\"\n"))
        };
        assert!(sc("key down x64;key enter;key up x60").is_ok()); // 26 + 1 + 20
        assert!(sc("key down x64;key down x64").is_err_and(|e| e.contains("repeats written out")));
    }

    #[test]
    fn pacing_words_are_on_the_allowlist_and_host_side_only() {
        // #816: wait and until are judged by their own grammar, never by the console words
        for ok in ["wait 1", "wait 60", "until kernel ready", "until c6link ev=up peer_build="] {
            assert!(send_allowed(ok), "{ok}");
        }
        for bad in ["wait 0", "wait 61", "wait", "until", "until a;b", "until 'x'"] {
            assert!(!send_allowed(bad), "{bad}");
        }
        let bad = "name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"reset\"\nsecs = 9\nsend = \"wait 61\"\n";
        assert!(parse(bad).is_err_and(|e| e.contains("wait 61")));
        // #734: a cut is the last word but one of its step
        let cut = |send: &str| {
            parse(&format!("name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"reset\"\nsecs = 9\nsend = \"{send}\"\n"))
        };
        assert!(cut("ver;cut 150 c6mgr: > stage;fs check").is_ok());
        assert!(cut("cut 150 c6mgr: > stage;fs check;ver").is_err_and(|e| e.contains("right before")));
    }

    #[test]
    fn an_optional_flash_is_skipped_without_an_image_and_needs_nothing() {
        let sc = parse("name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"flash\"\noptional = true\n[step.02]\nkind = \"reset\"\nsecs = 9\n").unwrap();
        assert_eq!(needs(&sc), (false, false), "an optional flash asks for no --image");
        let strict = parse("name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"flash\"\n").unwrap();
        assert_eq!(needs(&strict), (true, false));
        assert!(parse("name = \"t\"\nprofile = \"p\"\n[step.01]\nkind = \"reset\"\noptional = true\n").is_err());
    }

    const MINI: &str =
        "name = \"t\"\nprofile = \"qemu-virt\"\n[step.01]\nkind = \"reset\"\nsecs = 20\nexpect.01 = \"up\"\n";

    #[test]
    fn a_scenario_file_is_validated_whole() {
        let sc = parse(MINI).unwrap();
        assert_eq!((sc.steps.len(), sc.steps[0].secs, sc.steps[0].checks.len()), (1, 20, 1));
        for (bad, why) in [
            (MINI.replace("kind = \"reset\"", "kind = \"set-trial\""), "captures nothing"),
            (MINI.replace("secs = 20", "secs = 0"), "secs"),
            (MINI.replace("secs = 20", "speed = 20"), "unknown key"),
            (MINI.replace("\"up\"", "\"(up)\""), "expect.01"),
            (MINI.replace("secs = 20", "send = \"c6 write c6img\""), "allowlist"),
            (MINI.replace("expect.01 = \"up\"", "perf.01 = \"a b ~ 3\""), "operator"),
            (MINI.replace("name = \"t\"", "name = \"T!\""), "name"),
            (MINI.replace("profile = \"qemu-virt\"\n", ""), "profile"),
            (format!("{MINI}[step.02]\nkind = \"flash\"\n[step.03]\nkind = \"flash\"\n"), "one flash"),
        ] {
            let e = parse(&bad).unwrap_err();
            assert!(e.contains(why), "{e} should mention {why}");
        }
    }
}
