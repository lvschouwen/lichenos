//! The closed set of commands lichen-bench runs on the flash host, and [`render`], the one place their shell text is
//! built. Remote files have fixed names under `~/badge/v3/`; no caller-supplied path reaches the remote shell, and the
//! port (the only free-form word) is validated again and quoted here.
use crate::esptool::{self, Invocation};
use crate::port::{shell_quote, validate_port};

/// esptool and python in the flash host's venv (v2's `~/badge-venv`).
pub const VENV: &str = "\"$HOME\"/badge-venv/bin";
pub const DIR: &str = "\"$HOME\"/badge/v3";

/// One lichen-bench job owns the flash host from its start to its end (#661 review H1, H2). [`Remote::JobHold`] is
/// a long-lived ssh session that holds it; every port command checks, on the flash host, that its own job's session
/// still does ([`PORT_GUARD`]):
/// - `flock -n` on `~/badge-logs/v3-job.lock` (fd 9, held by the session's shell and its `cat`), so a second job,
///   from this machine or any other, is refused with exit 75 instead of running in between;
/// - `~/badge-logs/v3-job.owner` names the job (`$J`, a token lichen-bench made for this run), so a port command of
///   a job whose session is gone, or of another job, is refused;
/// - with `pause`, ONE serial-logger pause for the whole job (tools/serial_log.py closes the port while
///   `<log>.pause` is younger than 10 minutes and confirms with `.paused`): the logger never reopens the CH340 between
///   a write and its verify, or while the chip sits in download mode between two steps. A fresh `.pause` that is not
///   ours means another tool (v2's badge.sh) is mid-use: refused. `.pause` is created even when no logger runs, so a
///   logger started mid-job stays off the port; a refresher keeps it fresh (`touch -c`) while the job lives. Only
///   existence is tested, never `-nt` (whole-second mtimes on some shells);
/// - the session prints `held`, then reads a line from its stdin every [`ALIVE_SECS`], the job's sign of life. EOF
///   ends it (lichen-bench closes the pipe at the end of the job, and ssh closes it when lichen-bench dies), and so
///   does [`SILENT_SECS`] without a line (#971): when the network drops the flash host is told nothing, and the
///   session would hold the badge until TCP gives up, hours later;
/// - `v3-job.info` says which command holds it and since when, for the refusal of the next job;
/// - at the end it first waits (bounded by [`PORT_CMD_MAX_SECS`]) for `v3-port.lock`, so a port command orphaned by
///   a lost link finishes before the logger may reopen the port; only then is the pause removed. Its notes go to
///   `~/badge-logs/v3-job.log`, never to the (maybe closed) ssh channel.
///
/// `pause` is false for jobs that talk to the badge through the logger's own console socket (diag commands, app
/// lifecycle loops): those need the logger on the port and run no port command.
pub fn job_hold(pause: bool) -> String {
    job_hold_for(pause, SILENT_SECS)
}

/// How often lichen-bench writes a line to its job session.
pub const ALIVE_SECS: u64 = 15;
/// How long the job session waits for one before it takes its lichen-bench for gone.
pub const SILENT_SECS: u32 = 60;

fn job_hold_for(pause: bool, silent: u32) -> String {
    let pause_part = if pause {
        "if [ -e \"$P.pause\" ] && [ -z \"$(find \"$P.pause\" -mmin +10 2>/dev/null)\" ]; then \
echo 'refusing: another tool has the serial logger paused (v2 badge.sh mid-use?)' >&2; exit 75; fi; \
i=0; while [ -e \"$P.paused\" ] && [ $i -lt 20 ]; do sleep 0.1; i=$((i+1)); done; \
L=0; pgrep -f \"$LOGGER_RE\" >/dev/null && L=1; \
if [ $L = 1 ] && [ -e \"$P.paused\" ]; then echo 'refusing: the serial logger says paused, but nobody asked it to' >&2; exit 75; fi; \
: > \"$P.pause\"; MINE=1; \
if [ $L = 1 ]; then i=0; while [ ! -e \"$P.paused\" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
[ -e \"$P.paused\" ] || { echo 'refusing: the serial logger did not release the port' >&2; exit 75; }; fi; \
(while kill -0 $$ 2>/dev/null; do touch -c \"$P.pause\"; sleep 20; done) 9>&- </dev/null >/dev/null 2>&1 & R=$!; "
    } else {
        ""
    };
    format!(
        "{LOGGER_RE_SET}B=\"$HOME\"/badge-logs; P=\"$B\"/badge-serial.log; MINE=0; R=; mkdir -p \"$B\" {DIR} || exit 1; \
exec 9>\"$B\"/v3-job.lock; \
flock -n 9 || {{ I=$(cat \"$B\"/v3-job.info 2>/dev/null); O=$(cat \"$B\"/v3-job.owner 2>/dev/null); \
case \"$I\" in *\"job $O,\"*) ;; *) I='no record of it';; esac; \
echo \"refusing: another job holds the badge on the flash host ($I)\" >&2; exit 75; }}; \
job_end() {{ exec >>\"$B\"/v3-job.log 2>&1 7>\"$B\"/v3-port.lock; \
flock -w {wait} 7 || {{ echo 'warning: a port command still runs; the logger pause is left to go stale' >&2; MINE=0; }}; \
[ -n \"$R\" ] && kill \"$R\" 2>/dev/null; [ \"$MINE\" = 1 ] && rm -f \"$P.pause\"; rm -f \"$B\"/v3-job.owner \"$B\"/v3-job.info; }}; \
trap job_end EXIT; trap 'exit 1' HUP INT TERM; \
printf '%s\\n' \"$J\" > \"$B\"/v3-job.owner || exit 1; \
printf 'lichen-bench %s, job %s, since %s\\n' \"${{W:-?}}\" \"$J\" \"$(date '+%F %T %z')\" > \"$B\"/v3-job.info; \
{pause_part}echo held; while :; do timeout {silent} sh -c 'read x'; rc=$?; [ $rc = 0 ] || break; done; \
if [ $rc = 124 ]; then echo \"$(date '+%F %T %z') job $J: no sign of life for {silent} s, giving the badge up\" \
>>\"$B\"/v3-job.log; fi; exit 0",
        wait = PORT_CMD_MAX_SECS + 30
    )
}

/// The serial logger DAEMON (`serial_log.py [<port> [<log>]]`), never its clients (`serial_log.py --session ...`,
/// run by the console path): review-661 L4. pgrep -f takes an extended regex over the whole command line.
pub const LOGGER_RE: &str = "[s]erial_log[.]py( [^-]|$)";
const LOGGER_RE_SET: &str = "LOGGER_RE='[s]erial_log[.]py( [^-]|$)'; ";

/// The prefix of every command that opens the badge's port on the flash host:
/// - its own job ([`job_hold`]) must still hold the flash host: `v3-job.owner` names `$J` and `v3-job.lock` is held;
/// - `flock -n` on `v3-port.lock` (fd 8, inherited by `timeout` and esptool or the helper), so a command orphaned
///   by a lost link still holds it: the job's end waits for it, and nothing else opens the CH340 meanwhile;
/// - the logger must be paused (by the job) or not running.
pub const PORT_GUARD: &str =
    "LOGGER_RE='[s]erial_log[.]py( [^-]|$)'; B=\"$HOME\"/badge-logs; P=\"$B\"/badge-serial.log; \
{ [ -n \"$J\" ] && [ \"$(cat \"$B\"/v3-job.owner 2>/dev/null)\" = \"$J\" ] && ! flock -n \"$B\"/v3-job.lock true; } || \
{ echo 'refusing: this command is not inside its own live lichen-bench job on the flash host' >&2; exit 75; }; \
exec 8>\"$B\"/v3-port.lock; \
flock -n 8 || { echo 'refusing: another command still has the badge port' >&2; exit 75; }; \
if pgrep -f \"$LOGGER_RE\" >/dev/null && [ ! -e \"$P.paused\" ]; then \
echo 'refusing: the serial logger has the port (the job did not pause it)' >&2; exit 75; fi; ";
/// The remote exit code of a refused job or port command (the reason is on stderr, relayed to ours).
pub const PORT_REFUSED: i32 = 75;
/// What a [`PORT_REFUSED`] becomes. Nothing else is tried on the port after it (no release reset either).
pub const PORT_REFUSED_MSG: &str =
    "the flash host refused the port (another job, a lost job session or the serial logger: see the message above)";
/// GNU `timeout`'s exit code when it cut a command off.
pub const TIMED_OUT: i32 = 124;
/// The longest one port command may run on the flash host (a whole 16 MB at the CH340's 460800 baud takes about
/// 6-7 minutes); `timeout -k 10` ends it after its own limit.
pub const PORT_CMD_MAX_SECS: u32 = 1200;
/// The limit of commands that never touch the port (files, sha256, the serial log, the console client).
pub const FILE_CMD_SECS: u32 = 300;

/// A job token: 8..32 lowercase hex digits (it reaches the remote shell unquoted, as `J=<token>`).
pub fn token_ok(t: &str) -> bool {
    (8..=32).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The remote limit, in seconds, of one esptool run.
pub fn esptool_secs(op: &esptool::Op) -> u32 {
    use esptool::Op;
    match op {
        Op::ChipId | Op::FlashId => 60,
        // 16 KB/s is well under the measured rate: a limit, not an estimate
        Op::ReadFlash { len, .. } => (60 + len / 16384).min(PORT_CMD_MAX_SECS),
        Op::WriteFlash { .. } | Op::VerifyFlash { .. } => PORT_CMD_MAX_SECS,
        Op::EraseAll(_) => 600,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteFile {
    /// Bytes about to be written to flash.
    Write,
    /// The partition table read from 0x8000.
    Table,
    /// A region read back from flash.
    Readback,
    /// A RAM image for load-ram.
    Image,
    /// The flash-host helper script.
    Capture,
    /// The file an `fs upload` word sends; the helper deletes it once read.
    Upload,
}

impl RemoteFile {
    pub fn name(self) -> &'static str {
        match self {
            RemoteFile::Write => "write.bin",
            RemoteFile::Table => "table.bin",
            RemoteFile::Readback => "readback.bin",
            RemoteFile::Image => "load-ram.bin",
            RemoteFile::Capture => "capture.py",
            RemoteFile::Upload => "upload.bin",
        }
    }
    pub fn path(self) -> String {
        format!("{DIR}/{}", self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Load a RAM image through the ROM download mode, print its output, hard-reset at the end.
    LoadRam,
    /// Hard-reset (EN) into the flashed image and print its output; no reset at the end.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub port: String,
    pub mode: CaptureMode,
    /// The whole run is cut off after this many seconds.
    pub secs: u32,
    /// No `lichen-v3 ` banner within this many seconds ends the run (a boot that never came up).
    pub boot_secs: u32,
    /// esptool's rate for the download-mode part.
    pub baud: u32,
    /// The UART rate the badge prints at after a hard reset (the ROM and the v3 stage leave 115200).
    pub console_baud: u32,
    /// Ignore the END line and run to the time limit.
    pub follow: bool,
    /// Prod mode (#659): a prod kernel never prints END. 0 = end at END; N = end N seconds after `kernel ready`.
    pub ready_secs: u32,
    /// Diag console words to send once the kernel is up, one after the other's reply (#674; [`send_words_ok`]).
    pub send: Vec<String>,
    /// How long each sent word may wait for its reply (1..=60 s; unused without `send`).
    pub reply_secs: u32,
}

/// The most send words one run takes (#674).
pub const SEND_MAX: usize = 48;

/// A send word (#674): `[a-z0-9]` words joined by single spaces, 1..=32 bytes; never blank, never a leading,
/// trailing or double space (review-674 L2). With CR LF these are the only bytes lichen-bench ever has written to
/// the badge's UART; the console's own grammar (v3/kcore/src/console.rs) decides what they mean.
pub fn send_word_ok(w: &str) -> bool {
    // the storage words carry paths and destroy a card: their own exact grammar, never the generic one
    match w.split(' ').next() {
        Some("fs") => return fs_word_ok(w),
        Some("c6up") => return c6up_word_ok(w),
        Some("setting") => return setting_word_ok(w),
        Some("p4up") => return p4up_word_ok(w),
        Some("pkg") => return pkg_word_ok(w),
        Some("time") if w.contains('=') => return time_caps_ok(w),
        _ => {}
    }
    (1..=32).contains(&w.len())
        && w.split(' ').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// The `caps=0x<hex>` of a dev word; `bare` also takes it without `0x` (the clock words).
fn caps_word(c: &str, bare: bool) -> bool {
    let Some(v) = c.strip_prefix("caps=") else { return false };
    let hex = v.strip_prefix("0x").or(bare.then_some(v));
    hex.is_some_and(|h| (1..=8).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A settings word (#850, `sys-dev` console; capture.py SETTING_WORD and the guard's row: keep equal): `setting get
/// <key>` or `setting set <key> <value>`, then optionally `caps=0x<hex>`; keys and values are `[A-Za-z0-9._-]`.
pub fn setting_word_ok(w: &str) -> bool {
    let token = |t: &str, max: usize| {
        (1..=max).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    // the console line limit (kcore LINE_MAX)
    w.len() <= 96
        && match w.split(' ').collect::<Vec<_>>()[..] {
            ["setting", "get", k] => token(k, 32),
            ["setting", "get", k, c] => token(k, 32) && caps_word(c, false),
            ["setting", "set", k, v] => token(k, 32) && token(v, 64),
            ["setting", "set", k, v, c] => token(k, 32) && token(v, 64) && caps_word(c, false),
            _ => false,
        }
}

/// A clock word that names its caps (#764, #850; capture.py TIME_CAPS_WORD): `time get|set ... caps=<hex>`.
pub fn time_caps_ok(w: &str) -> bool {
    let secs = |s: &str| (1..=10).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    match w.split(' ').collect::<Vec<_>>()[..] {
        ["time", "get", c] => caps_word(c, true),
        ["time", "set", s, "manual" | "net" | "netauth", c] => secs(s) && caps_word(c, true),
        _ => false,
    }
}

/// A storage word (#836, `sys-dev` console; capture.py FS_WORD: keep both equal): `fs check [deep]`, `fs format
/// <state>`, `fs wipe <state>`, `fs eject` and `fs insert` (the card reported absent, #863), `fs rm <path>`, `fs abort`, `fs sum <path>` and `fs upload <path>` (the helper's own: the `--upload` file, sent as the
/// console's put, data and commit lines). A path is absolute `[a-z0-9._-]` components, at most 80 bytes.
pub fn fs_word_ok(w: &str) -> bool {
    let component = |c: &str| {
        !matches!(c, "" | "." | "..")
            && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    };
    let path = |p: &str| p.len() <= 80 && p.strip_prefix('/').is_some_and(|r| r.split('/').all(component));
    match w.split(' ').collect::<Vec<_>>()[..] {
        ["fs", "check"] | ["fs", "check", "deep"] | ["fs", "abort"] | ["fs", "eject"] | ["fs", "insert"] => true,
        ["fs", "format", state] => matches!(state, "blank" | "foreign" | "corrupt" | "ok"),
        ["fs", "wipe", state] => matches!(state, "blank" | "foreign" | "corrupt"),
        ["fs", "sum" | "upload" | "rm", p] => path(p),
        _ => false,
    }
}

/// A C6 install word (#734, the sys-dev-net image (#909); capture.py C6UP_WORD: keep both equal): `c6up status`, `c6up
/// abort`, `c6up sd <path>` (a bundle on the card) and `c6up upload` (the helper's own: the `--upload` bundle, sent as
/// `c6up usb <len>` and the windows the badge asks for).
pub fn c6up_word_ok(w: &str) -> bool {
    match w.split(' ').collect::<Vec<_>>()[..] {
        ["c6up", "status" | "abort" | "upload"] => true,
        ["c6up", "sd", p] => fs_word_ok(&format!("fs sum {p}")),
        _ => false,
    }
}

/// A P4 slot update word (#640, #866, the sys-dev-prod image; capture.py P4UP_WORD: keep both equal): `p4up put <hex>`
/// (a chunk of the signed manifest, at most 40 bytes of lowercase hex), `verify`, `clear`, `abort`, `status`, `sd
/// <path>`, `c6 sd <path>`, and the helper's own `upload <n>` and `c6 upload <n>` (the `--upload` file's first `n`
/// bytes as the slot image over USB, and the rest as the C6 bundle). `p4up usb` and `p4up c6 usb` are the helper's
/// to send, never a `--send` word.
pub fn p4up_word_ok(w: &str) -> bool {
    let digits = |n: &str| (1..=7).contains(&n.len()) && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit());
    match w.split(' ').collect::<Vec<_>>()[..] {
        ["p4up", "verify" | "clear" | "abort" | "status"] => true,
        ["p4up", "put", h] => {
            (2..=80).contains(&h.len())
                && h.len() % 2 == 0
                && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        ["p4up", "sd", p] | ["p4up", "c6", "sd", p] => fs_word_ok(&format!("fs sum {p}")),
        ["p4up", "upload", n] | ["p4up", "c6", "upload", n] => digits(n),
        _ => false,
    }
}

/// An app publisher word (#640, a sys-dev image; capture.py PKG_WORD: keep both equal): `pkg list`, `pkg clear`, `pkg add <64
/// lowercase hex>` (an Ed25519 public key) and `pkg remove <16 lowercase hex>` (a publisher id).
pub fn pkg_word_ok(w: &str) -> bool {
    let hex = |h: &str, n: usize| h.len() == n && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    match w.split(' ').collect::<Vec<_>>()[..] {
        ["pkg", "list" | "clear"] => true,
        ["pkg", "add", k] => hex(k, 64),
        ["pkg", "remove", i] => hex(i, 16),
        _ => false,
    }
}

/// The largest `--upload` file: a whole C6 bundle (#734; capture.py UPLOAD_MAX). Over the kernel's staging block
/// (512 KiB) the helper sends it as an `fs put` piece and `fs append` pieces.
pub const UPLOAD_MAX: usize = 5 * 1024 * 1024;

/// How long a storage word may take whatever `--reply-timeout` says (capture.py FS_SECS): a format or a deep check
/// of a large card, and a whole upload at 115200.
pub fn fs_secs(word: &str) -> u32 {
    let mut w = word.split(' ');
    match (w.next(), w.next(), w.next()) {
        (Some("fs"), Some("format" | "upload"), _) => 600,
        (Some("fs"), Some("check"), Some("deep")) => 600,
        // a whole C6 install (#734): the window reads or the upload, the slot's erase and the stream
        (Some("c6up"), Some("sd" | "upload"), _) => 1800,
        // the P4 slot update (#640): a card or USB read, the slot's erase and write, the read-back
        (Some("p4up"), Some("sd" | "upload"), _) | (Some("p4up"), Some("c6"), Some("sd" | "upload")) => 1800,
        _ => 0,
    }
}

/// The most seconds one `wait <s>` pacing word holds the run (#816; capture.py PACE_WAIT_MAX_S: keep both equal).
pub const PACE_WAIT_MAX_S: u32 = 60;
/// The longest `until <text>` pacing text (#816; capture.py PACE_TEXT_MAX: keep both equal).
pub const PACE_TEXT_MAX: usize = 64;

/// A pacing word (#816), host-side only: `wait <1..60>` holds the next word that many seconds after the reply before
/// it, `until <text>` holds it until `text` (1..64 bytes of log text, words joined by single spaces) has been printed.
/// `cut <0..9999> <text>` (#734) is a power cut at a line: that many milliseconds after `text` was printed the badge is
/// reset through EN, in the middle of what the word after it does ([`cut_place_ok`]).
/// Never written to the badge: capture.py takes these words off the list, and only [`send_word_ok`] words reach the UART.
pub fn pace_word_ok(w: &str) -> bool {
    let (kind, arg) = w.split_once(' ').unwrap_or((w, ""));
    let log_text = |t: &str| {
        (1..=PACE_TEXT_MAX).contains(&t.len())
            && t.split(' ')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"_=.:,()[]>-".contains(&b)))
    };
    match kind {
        "wait" => {
            arg.len() <= 2
                && !arg.starts_with('0')
                && arg.bytes().all(|b| b.is_ascii_digit())
                && arg.parse::<u32>().is_ok_and(|s| (1..=PACE_WAIT_MAX_S).contains(&s))
        }
        "until" => log_text(arg),
        "cut" => arg.split_once(' ').is_some_and(|(ms, t)| {
            (1..=4).contains(&ms.len())
                && ms.bytes().all(|b| b.is_ascii_digit())
                && (ms == "0" || !ms.starts_with('0'))
                && log_text(t)
        }),
        _ => false,
    }
}

/// Whether a scenario or `--send` word is a pacing word (#816), not a console word.
pub fn is_pace_word(w: &str) -> bool {
    matches!(w.split(' ').next(), Some("wait" | "until" | "cut"))
}

/// A `cut` (#734) stands right before the run's last word, and the run ends at the cut. Before an `until`, for what the
/// badge does by itself (the install at its start), the run reads on: the gate waits for its text in the next start.
/// The last word is no `c6` one: a `c6 write` is never cut (#732).
pub fn cut_place_ok(words: &[String]) -> bool {
    let Some(at) = words.iter().position(|w| w.starts_with("cut ")) else { return true };
    at + 2 == words.len() && !words[at + 1].starts_with("cut ") && !crate::loadram::is_c6(&words[at + 1])
}

/// At most [`SEND_MAX`] words, each a console word ([`send_word_ok`]) or a pacing word ([`pace_word_ok`]), or why not.
pub fn send_words_ok(words: &[String], reply_secs: u32) -> std::result::Result<(), String> {
    if words.len() > SEND_MAX {
        return Err(format!("at most {SEND_MAX} --send words, not {}", words.len()));
    }
    let ok = |w: &String| if is_pace_word(w) { pace_word_ok(w) } else { send_word_ok(w) };
    match words.iter().find(|w| !ok(w)) {
        Some(w) => Err(format!(
            "--send {w:?}: a word is 1..32 of [a-z0-9 ], or a pacing word (wait <s>, until <text>, cut <ms> <text>)"
        )),
        None if !cut_place_ok(words) => {
            Err("cut <ms> <text> stands right before the last --send word, which is no c6 word".into())
        }
        None => send_time_ok(words, reply_secs),
    }
}

/// The waits of one run's words must fit the longest a port command may run (#950): each word its `reply_secs`, a
/// `wait <s>` its own seconds. The install and format words' longer deadlines of their own are not counted here.
pub fn send_time_ok(words: &[String], reply_secs: u32) -> std::result::Result<(), String> {
    let secs: u32 = words
        .iter()
        .map(|w| match w.split_once(' ') {
            Some(("wait", s)) => s.parse().unwrap_or(0),
            _ => reply_secs,
        })
        .sum();
    if secs > PORT_CMD_MAX_SECS {
        return Err(format!(
            "{} send words at {reply_secs} s reply wait add up to {secs} s, more than the {PORT_CMD_MAX_SECS} s a port \
             command may run: send fewer words or lower the reply timeout",
            words.len()
        ));
    }
    Ok(())
}

/// The serial log the owner follows on the flash host (`tail -f`); the logger writes it, lichen-bench appends
/// its own `--- lichen-bench` lines to it.
pub const SERIAL_LOG: &str = "\"$HOME\"/badge-logs/badge-serial.log";
/// The serial logger's client (tools/serial_log.py, installed by `badge.sh logger install`).
pub const LOGGER_CLIENT: &str = "\"$HOME\"/badge/serial_log.py";

/// A line for the owner's serial log: printable ASCII only, at most 240 bytes (built by `benchlog::line`).
pub fn log_text_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 240 && s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// A diag console command line (v3/kcore/src/console.rs): lowercase words, digits, `_` and `-`, one space between.
pub fn console_line_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && !s.starts_with(' ')
        && !s.ends_with(' ')
        && !s.contains("  ")
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_- ".contains(&b))
        && CONSOLE_VERBS.contains(&s.split(' ').next().unwrap_or(""))
}

/// The v3 diag console's commands (v3/kcore/src/console.rs): no other first word ever reaches the console.
pub const CONSOLE_VERBS: &[&str] =
    &["ver", "boot", "up", "clk", "mem", "ps", "ipc", "faults", "wdt", "help", "run", "kill"];

/// Standard base64 (the console line travels so through the remote shell, as v2's badge.sh sends it).
pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// Create `~/badge/v3` and `~/badge-logs`.
    Prepare,
    /// Write stdin to the file.
    Put(RemoteFile),
    /// Print the file.
    Get(RemoteFile),
    /// `sha256sum` of the file.
    Sha256(RemoteFile),
    /// One allowlisted esptool run, logger paused.
    Esptool(Invocation),
    /// The helper script, logger paused.
    Capture(Capture),
    /// Append one `HH:MM:SS <text>` line to the owner's serial log.
    LogLine(String),
    /// The session that holds the flash host for one job, with or without the logger pause (see [`job_hold`]).
    JobHold { pause: bool },
    /// One diag console command through the running serial logger's socket (the logger keeps the port; nothing is
    /// paused). The reply ends at its `ok` line or after 1 s of quiet (an `err` line), at most 5 s.
    Console { port: String, line: String },
    /// The `screen` word of a sys-dev image with the capture (#916) through the same socket, but waiting for the whole capture: it
    /// ends at the `screen end` line, or after 20 s of quiet, at most 280 s (a noisy 720x720 frame is about 170 s at 115200).
    Screen { port: String, line: String },
    /// What the serial logger has written since byte `from` of its log file `ino` (`soak`, #663): the line
    /// `log ino=<n> from=<n> lost=<0|1> logger=<0|1>`, then at most [`LOG_CHUNK`] bytes. `ino` 0 asks only where
    /// the log ends now. A rotated log is read to its end first; `lost=1` means bytes are gone unread.
    LogSince { ino: u64, from: u64 },
}

/// The most log bytes one [`Remote::LogSince`] returns.
pub const LOG_CHUNK: usize = 1 << 20;

fn log_since(ino: u64, from: u64) -> String {
    format!(
        "{LOGGER_RE_SET}F={SERIAL_LOG}; I={ino}; O={from}; L=0; \
C=$(stat -c %i \"$F\") || exit 1; S=$F; M=0; \
if [ \"$I\" = 0 ]; then I=$C; O=$(stat -c %s \"$F\"); \
elif [ \"$I\" = \"$C\" ]; then if [ \"$O\" -gt \"$(stat -c %s \"$F\")\" ]; then L=1; O=0; fi; \
elif [ \"$(stat -c %i \"$F\".1 2>/dev/null)\" = \"$I\" ]; then \
if [ \"$O\" -lt \"$(stat -c %s \"$F\".1)\" ]; then S=$F.1; M=1; else I=$C; O=0; fi; \
else L=1; I=$C; O=0; fi; \
A=0; if pgrep -f \"$LOGGER_RE\" >/dev/null && [ ! -e \"$F\".pause ]; then A=1; fi; \
echo \"log ino=$I from=$O lost=$L logger=$A more=$M\"; tail -c +$((O+1)) \"$S\" | timeout {FILE_CMD_SECS} head -c {LOG_CHUNK}"
    )
}

impl Remote {
    /// Whether the transport should show the remote output live (long runs).
    pub fn live(&self) -> bool {
        matches!(self, Remote::Capture(_) | Remote::Esptool(_))
    }
}

/// The remote limit of a capture: its own run, the prod settle after `kernel ready`, the download-mode part, and each
/// send word's wait (a c6 word's own deadline, #732: the helper outlives `secs` while a `c6 write` runs, and this limit
/// must never cut it off, since the helper's end is an EN reset).
pub fn capture_secs(c: &Capture) -> u32 {
    c.secs + c.ready_secs + 90 + c.send.iter().map(|w| word_secs(w, c.reply_secs)).sum::<u32>()
}

/// What one send word may hold the run (#816): a pacing word its wait (`wait <s>`) or its `until` bound (`reply_secs`),
/// a console word its [`c6_wait`].
pub fn word_secs(w: &str, reply_secs: u32) -> u32 {
    match w.split_once(' ') {
        Some(("wait", s)) if is_pace_word(w) => s.parse().unwrap_or(0),
        Some(("cut", _)) => 10 + reply_secs, // its own milliseconds; an `until` behind it then waits a second time
        _ if is_pace_word(w) => reply_secs,
        _ => c6_wait(w, reply_secs),
    }
}

/// `c6 write c6img` at its slowest (#732; the same sum as capture.py's `c6_write_secs`, both pinned to 921 by tests):
/// each of the kernel's 3 tries writes the whole c6img partition (2 MB) at the ROM's 115200 (1 KB FLASH_DATA blocks,
/// about 1100 bytes on the wire each), with the ROM's erase (40 s/MB) and MD5 (8 s/MB) allowances, plus 15 s for the
/// bundle check, the ROM entry and the C6's boot log.
pub const fn c6_write_secs() -> u32 {
    const BUNDLE: u64 = 0x20_0000;
    const MB: u64 = BUNDLE >> 20;
    let wire = (BUNDLE * 1100 / 1024 * 10).div_ceil(115_200);
    (3 * (wire + 40 * MB + 8 * MB + 15)) as u32
}

/// The longest a `c6 write c6img` holds the helper's run from its send (rev-732 M1; capture.py's C6_WRITE_CAP, both
/// pinned to 1100): `c6_write_secs` is only its floor, progress lines extend it up to this. Under the flash host's
/// orphan wait (`job_hold`: PORT_CMD_MAX_SECS + 30 = 1230 s).
pub const C6_WRITE_CAP: u32 = 1100;
const _: () = assert!(C6_WRITE_CAP >= c6_write_secs() && C6_WRITE_CAP < PORT_CMD_MAX_SECS + 30);

/// The most one `screen` send word holds a run (#972): its capture (capture.py's SCREEN_CAP, 280 s) and the requests
/// for lost rows after it, SCREEN_ASKS of at most a few seconds each.
pub const SCREEN_SECS: u32 = 520;

/// How long a send word waits for its reply: `reply_secs`, or a c6 word's own deadline when that is longer (as
/// capture.py's `c6_wait`: `c6 info` the ROM entry, its probe reads and the 3 s boot log; `c6 sdio` its 700 ms wait
/// and the card init's bound).
pub fn c6_wait(word: &str, reply_secs: u32) -> u32 {
    let own = match word {
        // the helper waits c6_write_secs from the send, longer while the kernel reports progress, never past the cap
        "c6 write c6img" => C6_WRITE_CAP,
        "c6 info" => 30,
        "c6 sdio" => 15,
        _ => 0,
    };
    if crate::screenshot::fbcap::is_screen(word) {
        reply_secs.max(SCREEN_SECS)
    } else if word.split(' ').next() == Some("c6") {
        reply_secs.max(own)
    } else {
        reply_secs.max(fs_secs(word))
    }
}

/// The remote shell text for `cmd`, or why it is refused. The job token `$J` is set by the transport.
pub fn render(cmd: &Remote) -> Result<String, String> {
    let mkdir = format!("timeout 30 mkdir -p {DIR} \"$HOME\"/badge-logs");
    Ok(match cmd {
        Remote::Prepare => mkdir,
        Remote::Put(f) => format!("{mkdir} && timeout {FILE_CMD_SECS} cat > {}", f.path()),
        Remote::Get(f) => format!("timeout {FILE_CMD_SECS} cat {}", f.path()),
        Remote::Sha256(f) => format!("timeout {FILE_CMD_SECS} sha256sum {}", f.path()),
        Remote::Esptool(inv) => {
            validate_port(&inv.port, Some(&inv.port)).map_err(|e| e.to_string())?;
            let argv = inv.argv(|f| f.path());
            esptool::audit(inv, &argv)?;
            // the paths carry "$HOME" for the remote shell: quote every other word
            let words: Vec<String> =
                argv.iter().map(|a| if a.starts_with(DIR) { a.clone() } else { shell_quote(a) }).collect();
            // review-661 M1, #673 L8: esptool never writes to the ssh channel: its output goes to a file under the
            // port lock (so a lost link means no SIGPIPE) and is shown when it is done. SIGHUP is NOT defended
            // against, and cannot be under `timeout`: GNU timeout catches it, forwards it and arms its `-k` timer, so
            // esptool would get SIGKILL 10 s later whatever it ignores (no `nohup`, which only looked safe). The risk
            // is accepted because sshd sends no SIGHUP to a session without a pty, and lichen-bench never asks for one.
            format!(
                "{PORT_GUARD}O=\"$B\"/v3-esptool.out; trap '' HUP PIPE; \
timeout -k 10 {} {VENV}/esptool {} </dev/null >\"$O\" 2>&1; rc=$?; cat \"$O\" 2>/dev/null; exit $rc",
                esptool_secs(&inv.op),
                words.join(" ")
            )
        }
        Remote::Capture(c) => {
            validate_port(&c.port, Some(&c.port)).map_err(|e| e.to_string())?;
            if c.secs == 0 || c.secs > 3600 || c.boot_secs == 0 || c.boot_secs > c.secs {
                return Err(format!("capture times out of range: {} s, boot {} s", c.secs, c.boot_secs));
            }
            let mode = match c.mode {
                CaptureMode::LoadRam => "load-ram",
                CaptureMode::Reset => "reset",
            };
            if c.ready_secs > 3600 {
                return Err(format!("ready time out of range: {} s", c.ready_secs));
            }
            let mut s = format!(
                "{PORT_GUARD}timeout -k 10 {} {VENV}/python -I {} {mode} {} {} {} {} {} {} {}",
                capture_secs(c),
                RemoteFile::Capture.path(),
                shell_quote(&c.port),
                c.secs,
                c.boot_secs,
                c.baud,
                c.console_baud,
                u8::from(c.follow),
                c.ready_secs
            );
            if c.mode == CaptureMode::LoadRam {
                s.push(' ');
                s.push_str(&RemoteFile::Image.path());
            }
            if !c.send.is_empty() {
                send_words_ok(&c.send, c.reply_secs)?;
                if !(1..=60).contains(&c.reply_secs) {
                    return Err(format!("reply time out of range: {} s", c.reply_secs));
                }
                s.push_str(&format!(" send {}", c.reply_secs));
                for w in &c.send {
                    s.push(' ');
                    s.push_str(&shell_quote(w));
                }
            }
            s
        }
        Remote::JobHold { pause } => job_hold(*pause),
        Remote::LogSince { ino, from } => log_since(*ino, *from),
        Remote::LogLine(text) => {
            if !log_text_ok(text) {
                return Err("a serial-log line must be 1..240 printable ASCII bytes".into());
            }
            // the text is the inner shell's $1, so the outer quoting is the only one
            format!(
                "timeout 30 sh -c 'mkdir -p \"$HOME\"/badge-logs && printf \"%s %s\\n\" \"$(date +%H:%M:%S)\" \"$1\" \
>> \"$HOME\"/badge-logs/badge-serial.log' lichen-bench {}",
                shell_quote(text)
            )
        }
        Remote::Console { port, line } => {
            validate_port(port, Some(port)).map_err(|e| e.to_string())?;
            if !console_line_ok(line) {
                return Err(format!("not a diag console line: {line:?}"));
            }
            format!(
                "timeout 30 {VENV}/python -I {LOGGER_CLIENT} --b64 --session {} {} 1 5 ok",
                shell_quote(port),
                base64(line.as_bytes())
            )
        }
        Remote::Screen { port, line } => {
            validate_port(port, Some(port)).map_err(|e| e.to_string())?;
            if !crate::screenshot::fbcap::is_screen(line) || crate::screenshot::fbcap::parse(line, 720, 720).is_err() {
                return Err(format!("not a screen word: {line:?}"));
            }
            format!(
                "timeout 300 {VENV}/python -I {LOGGER_CLIENT} --b64 --session {} {} 20 280 {}",
                shell_quote(port),
                base64(line.as_bytes()),
                shell_quote("screen end")
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esptool::{After, Op};
    use std::path::Path;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    #[test]
    fn the_screen_session_waits_for_the_end_line_and_takes_only_screen_words() {
        let c = render(&Remote::Screen { port: P.into(), line: "screen 2".into() }).unwrap();
        assert!(c.starts_with("timeout 300 ") && c.contains("--session") && c.contains(" 20 280 "), "{c}");
        assert!(c.contains("screen end"));
        for bad in ["screen 9", "ps", "screen x", "screenx"] {
            assert!(render(&Remote::Screen { port: P.into(), line: bad.into() }).is_err(), "{bad}");
        }
    }

    #[test]
    fn esptool_runs_paused_from_the_venv_with_fixed_paths() {
        let inv =
            Invocation::new(P, Op::ReadFlash { offset: 0x8000, len: 0xC00, file: RemoteFile::Table }, After::NoReset);
        let s = render(&Remote::Esptool(inv)).unwrap();
        assert!(s.starts_with(PORT_GUARD));
        assert!(
            s.contains(&format!(
                "{VENV}/esptool --chip esp32p4 --port {P} --baud 460800 --before default-reset \
             --after no-reset read-flash 0x8000 0xc00 \"$HOME\"/badge/v3/table.bin </dev/null >\"$O\" 2>&1"
            )),
            "{s}"
        );
    }

    #[test]
    fn every_command_has_a_remote_time_limit() {
        let inv = Invocation::new(P, Op::ChipId, After::NoReset);
        assert!(render(&Remote::Esptool(inv)).unwrap().contains(&format!("timeout -k 10 60 {VENV}/esptool")));
        let read = Op::ReadFlash { offset: 0, len: 0x100_0000, file: RemoteFile::Readback };
        assert_eq!(esptool_secs(&read), 1084, "a whole-flash read fits its limit");
        assert!(esptool_secs(&read) <= PORT_CMD_MAX_SECS);
        for f in [Remote::Get(RemoteFile::Table), Remote::Sha256(RemoteFile::Write)] {
            assert!(render(&f).unwrap().starts_with("timeout 300 "));
        }
        let c = render(&Remote::Console { port: P.into(), line: "ps".into() }).unwrap();
        assert!(c.starts_with("timeout 30 "), "{c}");
    }

    fn has(tool: &str) -> bool {
        std::process::Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// The shells the job script must work in: ssh runs it under the flash host's login shell (bash or a POSIX sh).
    fn shells() -> Vec<&'static str> {
        ["sh", "bash"].into_iter().filter(|s| has(s)).collect()
    }

    fn sh(shell: &str, home: &std::path::Path, j: &str, script: &str) -> std::process::Output {
        std::process::Command::new(shell)
            .arg("-c")
            .arg(format!("J={j}; {script}"))
            .env("HOME", home)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    /// A job session on a real shell; returns it once it said `held` (or its exit code when it refused).
    fn hold(
        shell: &str,
        home: &std::path::Path,
        j: &str,
        pause: bool,
    ) -> std::result::Result<std::process::Child, i32> {
        use std::io::BufRead;
        let mut c = std::process::Command::new(shell)
            .arg("-c")
            .arg(format!("J={j}; {}", job_hold(pause)))
            .env("HOME", home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(c.stdout.take().unwrap()).read_line(&mut line).unwrap();
        if line == "held\n" {
            Ok(c)
        } else {
            Err(c.wait().unwrap().code().unwrap_or(-1))
        }
    }

    fn end(mut c: std::process::Child) {
        drop(c.stdin.take());
        assert!(c.wait().unwrap().success());
    }

    /// Whether these shell tests can run here: flock present, and no real serial logger on this machine.
    fn shell_tests_run() -> bool {
        has("flock")
            && !(has("pgrep") && sh("sh", Path::new("/"), "x", &format!("pgrep -f '{LOGGER_RE}'")).status.success())
    }

    /// H1/H2 on a real shell: one job at a time, port commands only inside their own live job, one pause for the
    /// job, removed when the session reaches EOF (the EXIT trap ran).
    #[test]
    fn a_job_session_owns_the_flash_host_until_its_stdin_closes() {
        if !shell_tests_run() {
            return;
        }
        for shell in shells() {
            let d = crate::lock::tests::tmpdir(&format!("jobhold-{shell}"));
            let pause = d.join("badge-logs/badge-serial.log.pause");
            let job = hold(shell, &d, "aaaa1111", true).expect("held");
            assert!(pause.exists(), "{shell}: one pause for the whole job");
            assert_eq!(hold(shell, &d, "bbbb2222", true).err(), Some(75), "{shell}: a second job is refused");
            assert!(pause.exists(), "{shell}: the refused job left the first one's pause alone");
            let ran = |j: &str| sh(shell, &d, j, &format!("{PORT_GUARD}echo ran"));
            assert!(String::from_utf8_lossy(&ran("aaaa1111").stdout).contains("ran"), "{shell}");
            assert_eq!(ran("bbbb2222").status.code(), Some(75), "{shell}: another job's token");
            assert_eq!(ran("").status.code(), Some(75), "{shell}: no token");
            let port = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(d.join("badge-logs/v3-port.lock"))
                .unwrap();
            port.lock().unwrap();
            assert_eq!(ran("aaaa1111").status.code(), Some(75), "{shell}: an orphaned command still has the port");
            drop(port);
            end(job);
            assert!(!pause.exists(), "{shell}: the pause ends with the job");
            assert!(!d.join("badge-logs/v3-job.owner").exists(), "{shell}");
            assert_eq!(ran("aaaa1111").status.code(), Some(75), "{shell}: the job is over: its token is dead");
        }
    }

    /// Waits for the event `file` marks. `alive` is false once the process that should create it has ended; the
    /// limit only keeps a broken script from hanging the run, no step depends on how long anything takes.
    fn await_file(file: &Path, what: &str, mut alive: impl FnMut() -> bool) {
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(50);
        while !file.exists() {
            // the process may have created it just before it ended
            assert!(alive() || file.exists(), "{what}: the process ended first");
            assert!(std::time::Instant::now() < limit, "{what}: not seen");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// An esptool that says it runs, prints only once the test lets it `go`, then records whether the pause held.
    fn fake_esptool(home: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let venv = home.join("badge-venv/bin");
        std::fs::create_dir_all(&venv).unwrap();
        let fake = "#!/bin/sh\n: > \"$HOME\"/started\nwhile [ ! -e \"$HOME\"/go ]; do sleep 0.05; done\n\
                    for i in 1 2 3 4 5 6 7 8; do echo progress $i; echo err $i >&2; done\n\
                    if [ -e \"$HOME\"/badge-logs/badge-serial.log.pause ]; then echo paused; else echo unpaused; fi \
                    > \"$HOME\"/written\n";
        std::fs::write(venv.join("esptool"), fake).unwrap();
        std::fs::set_permissions(venv.join("esptool"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// M1 on a real shell: the caller's pipes close (a lost ssh link) while esptool runs and prints. esptool still
    /// finishes, and the job's end removes the pause only after it did. Ordered by events, not by time (#933).
    #[test]
    fn a_lost_link_neither_kills_esptool_nor_ends_the_pause_before_it() {
        if !shell_tests_run() || !has("timeout") {
            return;
        }
        for shell in shells() {
            let d = crate::lock::tests::tmpdir(&format!("lostlink-{shell}"));
            fake_esptool(&d);
            let pause = d.join("badge-logs/badge-serial.log.pause");
            let mut job = hold(shell, &d, "aaaa1111", true).expect("held");
            let inv = Invocation::new(P, Op::ChipId, After::NoReset);
            let mut cmd = std::process::Command::new(shell)
                .arg("-c")
                .arg(format!("J=aaaa1111; {}", render(&Remote::Esptool(inv)).unwrap()))
                .env("HOME", &*d)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            await_file(&d.join("started"), "esptool runs", || cmd.try_wait().unwrap().is_none());
            drop((cmd.stdin.take(), cmd.stdout.take(), cmd.stderr.take())); // the link is gone
            drop(job.stdin.take());
            // the job's EXIT trap opens its log first, then waits for the port lock esptool still has
            await_file(&d.join("badge-logs/v3-job.log"), "the job ends", || job.try_wait().unwrap().is_none());
            assert!(job.try_wait().unwrap().is_none(), "{shell}: the job ended before esptool finished");
            assert!(pause.exists(), "{shell}: the pause holds while esptool runs");
            std::fs::write(d.join("go"), b"").unwrap();
            assert!(job.wait().unwrap().success(), "{shell}");
            let written = std::fs::read_to_string(d.join("written"))
                .unwrap_or_else(|_| panic!("{shell}: esptool was killed by the lost link, or outlived the job"));
            assert_eq!(written, "paused\n", "{shell}: the pause ended before esptool did");
            assert!(!pause.exists(), "{shell}: the pause ends after it");
            let out = std::fs::read_to_string(d.join("badge-logs/v3-esptool.out")).unwrap();
            assert!(out.contains("progress 8") && out.contains("err 8"), "{shell}: {out}");
            let _ = cmd.wait();
        }
    }

    #[test]
    fn a_fresh_foreign_pause_refuses_the_job_and_stays() {
        if !shell_tests_run() {
            return;
        }
        for shell in shells() {
            let d = crate::lock::tests::tmpdir(&format!("foreignpause-{shell}"));
            std::fs::create_dir_all(d.join("badge-logs")).unwrap();
            let pause = d.join("badge-logs/badge-serial.log.pause");
            std::fs::write(&pause, b"").unwrap();
            assert_eq!(hold(shell, &d, "aaaa1111", true).err(), Some(75), "{shell}");
            assert!(pause.exists(), "{shell}: never remove another tool's pause");
            std::fs::remove_file(&pause).unwrap();
            let job = hold(shell, &d, "aaaa1111", false).expect("held");
            assert!(!pause.exists(), "{shell}: a console job does not pause the logger");
            end(job);
        }
    }

    /// A job session with a 3 s limit under a `HOME` of its own; its first line.
    fn start_job(shell: &str, home: &Path, j: &str) -> (std::process::Child, String) {
        let mut c = std::process::Command::new(shell)
            .arg("-c")
            .arg(format!("J={j}; W=soak; {}", job_hold_for(true, 3)))
            .env("HOME", home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(c.stdout.take().unwrap()), &mut line).unwrap();
        (c, line)
    }

    /// #971: the other side of a dropped network says nothing at all, not even EOF.
    #[test]
    fn silence_ends_a_job_session_and_a_slow_living_job_keeps_it() {
        use std::io::Write;
        if !shell_tests_run() || !has("timeout") {
            return;
        }
        for shell in shells() {
            let d = crate::lock::tests::tmpdir(&format!("silent-{shell}"));
            let (mut job, line) = start_job(shell, &d, "aaaa1111");
            assert_eq!(line, "held\n", "{shell}");
            assert!(d.join("badge-logs/v3-job.info").exists(), "{shell}: the script ran under the test's HOME");
            let mut life = job.stdin.take().unwrap();
            // well past the limit, a line at a time
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(500));
                life.write_all(b"\n").unwrap();
            }
            assert!(job.try_wait().unwrap().is_none(), "{shell}: a living job lost the badge");
            let (refused, _) = start_job(shell, &d, "bbbb2222");
            let why = String::from_utf8_lossy(&refused.wait_with_output().unwrap().stderr).into_owned();
            assert!(why.contains("lichen-bench soak, job aaaa1111, since 2"), "{shell}: {why}");
            // silence, the pipe still open: the session gives up, and only after the port command it waits for
            let port = std::fs::File::create(d.join("badge-logs/v3-port.lock")).unwrap();
            port.lock().unwrap();
            let log = d.join("badge-logs/v3-job.log");
            await_file(&log, "the silent job ends", || job.try_wait().unwrap().is_none());
            let pause = d.join("badge-logs/badge-serial.log.pause");
            assert!(job.try_wait().unwrap().is_none() && pause.exists(), "{shell}: the port command comes first");
            drop(port);
            assert!(job.wait().unwrap().success(), "{shell}");
            assert!(!pause.exists() && !d.join("badge-logs/v3-job.info").exists(), "{shell}");
            assert!(std::fs::read_to_string(&log).unwrap().contains("no sign of life for 3 s"), "{shell}");
            drop(life);
        }
    }

    /// L3: every command has a remote time limit, the file ones too.
    #[test]
    fn file_commands_have_time_limits_too() {
        assert!(render(&Remote::Prepare).unwrap().starts_with("timeout 30 mkdir -p "));
        let put = render(&Remote::Put(RemoteFile::Write)).unwrap();
        assert!(put.contains(&format!("timeout {FILE_CMD_SECS} cat > ")), "{put}");
    }

    /// L4: the pause logic looks for the logger daemon, never for a console client of it.
    #[test]
    fn the_logger_pattern_matches_the_daemon_only() {
        if !has("grep") {
            return;
        }
        let matches = |cmdline: &str| {
            std::process::Command::new("grep")
                .args(["-Eq", LOGGER_RE])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    use std::io::Write;
                    c.stdin.take().unwrap().write_all(cmdline.as_bytes())?;
                    c.wait()
                })
                .map(|s| s.success())
                .unwrap()
        };
        assert!(matches("python3 /home/u/badge/serial_log.py /dev/serial/by-id/usb-1a86-port0"));
        assert!(matches("python3 /home/u/badge/serial_log.py"));
        assert!(matches("python3 serial_log.py /dev/serial/by-id/x /home/u/badge-logs/badge-serial.log"));
        assert!(!matches("python -I /home/u/badge/serial_log.py --b64 --session /dev/serial/by-id/x cHM= 1 5 ok"));
        assert!(!matches("python3 /home/u/badge/serial_log.py --monitor /dev/serial/by-id/x"));
        assert!(!matches("tail -f serial_log.pyc"));
        assert!(job_hold(true).starts_with(LOGGER_RE_SET) && PORT_GUARD.starts_with(LOGGER_RE_SET));
    }

    #[test]
    fn tokens_are_plain_hex() {
        assert!(token_ok("0123abcd"));
        assert!(!token_ok("0123"));
        assert!(!token_ok("0123abcg"));
        assert!(!token_ok("$(reboot)"));
    }

    #[test]
    fn a_bad_port_never_renders() {
        let inv = Invocation::new("/dev/serial/by-id/x;reboot", Op::ChipId, After::NoReset);
        assert!(render(&Remote::Esptool(inv)).is_err());
        let c = Capture {
            port: "/dev/ttyUSB0".into(),
            mode: CaptureMode::Reset,
            secs: 20,
            boot_secs: 10,
            baud: 460800,
            console_baud: 115200,
            follow: false,
            ready_secs: 0,
            send: Vec::new(),
            reply_secs: 0,
        };
        assert!(render(&Remote::Capture(c)).is_err());
    }

    #[test]
    fn log_lines_and_console_lines_are_validated() {
        let s = render(&Remote::LogLine("--- lichen-bench run start".into())).unwrap();
        assert!(s.starts_with("timeout 30 sh -c "), "{s}");
        assert!(s.ends_with(" lichen-bench '--- lichen-bench run start'"), "{s}");
        // on a real shell: the line lands in the log as one line, quotes and $ untouched
        let d = crate::lock::tests::tmpdir("logline");
        let text = "--- it's $HOME `x`";
        let out = sh("sh", &d, "x", &render(&Remote::LogLine(text.into())).unwrap());
        assert!(out.status.success(), "{out:?}");
        let log = std::fs::read_to_string(d.join("badge-logs/badge-serial.log")).unwrap();
        assert!(log.ends_with(&format!(" {text}\n")) && log.lines().count() == 1, "{log}");
        assert!(render(&Remote::LogLine("a\nb".into())).is_err());
        assert!(render(&Remote::LogLine(String::new())).is_err());
        let c = render(&Remote::Console { port: P.into(), line: "run heartbeat".into() }).unwrap();
        assert!(c.contains("serial_log.py --b64 --session") && c.contains(&base64(b"run heartbeat")), "{c}");
        assert!(!c.contains("pause"), "the console goes through the running logger");
        for bad in ["", "fw send x", "run Heartbeat", "ps; reboot", "ps  x", " ps"] {
            assert!(render(&Remote::Console { port: P.into(), line: bad.into() }).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"run heartbeat"), "cnVuIGhlYXJ0YmVhdA==");
    }

    #[test]
    fn capture_renders_its_arguments_in_order() {
        // #950: words times reply wait stay inside one port command
        let words = |n: usize, w: &str| vec![w.to_string(); n];
        assert!(send_words_ok(&words(48, "ver"), 25).is_ok(), "1200 s exactly");
        assert!(send_words_ok(&words(48, "ver"), 26).is_err_and(|e| e.contains("1248 s")));
        assert!(send_words_ok(&words(20, "until kernel ready"), 60).is_ok());
        assert!(send_words_ok(&words(21, "until kernel ready"), 60).is_err());
        assert!(send_words_ok(&words(48, "wait 25"), 60).is_ok(), "a wait counts its own seconds");
        let c = Capture {
            port: P.into(),
            mode: CaptureMode::LoadRam,
            secs: 20,
            boot_secs: 10,
            baud: 460800,
            console_baud: 115200,
            follow: true,
            ready_secs: 0,
            send: Vec::new(),
            reply_secs: 0,
        };
        let s = render(&Remote::Capture(c.clone())).unwrap();
        assert!(
            s.ends_with(&format!("capture.py load-ram {P} 20 10 460800 115200 1 0 \"$HOME\"/badge/v3/load-ram.bin")),
            "{s}"
        );
        let bad = Capture { boot_secs: 30, ..c.clone() };
        assert!(render(&Remote::Capture(bad)).is_err());
        // #674: the send words ride at the end, quoted, after their reply time
        let send = Capture { send: vec!["ver".into(), "run heartbeat".into()], reply_secs: 3, ..c.clone() };
        let s = render(&Remote::Capture(send.clone())).unwrap();
        assert!(s.ends_with("load-ram.bin send 3 ver 'run heartbeat'"), "{s}");
        assert_eq!(capture_secs(&send), capture_secs(&c) + 6);
        // #732: a c6 word adds its own deadline, so the remote limit never cuts a C6 write off (capture.py pins 921 too)
        assert_eq!((c6_write_secs(), C6_WRITE_CAP), (921, 1100));
        let c6 = Capture { send: vec!["c6 write c6img".into(), "c6 status".into()], reply_secs: 3, ..c.clone() };
        assert_eq!(capture_secs(&c6), capture_secs(&c) + 1100 + 3, "the remote limit covers the write's cap");
        assert_eq!((c6_wait("c6 info", 3), c6_wait("c6 sdio", 3), c6_wait("ver", 3)), (30, 15, 3));
        assert!(render(&Remote::Capture(c6.clone())).unwrap().ends_with("send 3 'c6 write c6img' 'c6 status'"));
        for words in [
            vec!["ver;reboot".to_string()],
            vec!["Ver".into()],
            vec!["a".repeat(33)],
            vec![String::new()],
            vec!["ver".to_string(); SEND_MAX + 1],
            vec![" ".into()],
            vec![" ver".into()],
            vec!["ver ".into()],
            vec!["run  x".into()],
        ] {
            assert!(render(&Remote::Capture(Capture { send: words.clone(), ..send.clone() })).is_err(), "{words:?}");
        }
        assert!(render(&Remote::Capture(Capture { reply_secs: 0, ..send.clone() })).is_err());
        assert!(render(&Remote::Capture(Capture { reply_secs: 61, ..send })).is_err());
    }

    #[test]
    fn pacing_words_are_host_side_and_bounded() {
        // #816: a pacing word rides in the send list, is never a console word, and holds the run by its own time
        for ok in ["wait 1", "wait 60", "until kernel ready", "until c6link ev=up peer_build="] {
            assert!(pace_word_ok(ok) && send_words_ok(&[ok.into()], 5).is_ok(), "{ok}");
        }
        for bad in ["wait 0", "wait 61", "wait 05", "wait", "until", "until a;b", "until 'x'", "until  x", "until x "] {
            assert!(!pace_word_ok(bad), "{bad}");
            assert!(send_words_ok(&[bad.into()], 5).is_err(), "{bad}");
        }
        // #734: a cut stands before the last word, and that one may be cut
        for ok in ["cut 0 c6mgr: > stage", "cut 9999 kernel ready"] {
            assert!(pace_word_ok(ok) && send_words_ok(&[ok.into(), "c6up upload".into()], 5).is_ok(), "{ok}");
            assert!(send_words_ok(&[ok.into(), "until c6mgr: good gate open".into()], 5).is_ok(), "{ok}");
        }
        for bad in ["cut", "cut 5", "cut x stage", "cut 05 stage", "cut 10000 stage", "cut -1 stage", "cut 5  stage"] {
            assert!(!pace_word_ok(bad), "{bad}");
        }
        for bad in [
            &["cut 5 stage"][..],
            &["cut 5 stage", "c6 write c6img"],
            &["cut 5 stage", "ver", "ver"],
            &["cut 5 stage", "cut 5 stage", "ver"],
        ] {
            let words: Vec<String> = bad.iter().map(|w| (*w).into()).collect();
            assert!(send_words_ok(&words, 5).is_err(), "{bad:?}");
        }
        let send = Capture {
            send: vec!["wait 5".into(), "until kernel ready".into(), "ver".into()],
            reply_secs: 3,
            ..capture_c()
        };
        assert_eq!(capture_secs(&send), capture_secs(&capture_c()) + 5 + 3 + 3);
        let s = render(&Remote::Capture(send)).unwrap();
        assert!(s.ends_with("send 3 'wait 5' 'until kernel ready' ver"), "{s}");
    }

    fn capture_c() -> Capture {
        Capture {
            port: P.into(),
            mode: CaptureMode::Reset,
            secs: 20,
            boot_secs: 10,
            baud: 460800,
            console_baud: 115200,
            follow: true,
            ready_secs: 0,
            send: Vec::new(),
            reply_secs: 3,
        }
    }

    #[test]
    fn the_pkg_words_are_publisher_words_only() {
        let key = "ab".repeat(32);
        for ok in ["pkg list", "pkg clear", &format!("pkg add {key}"), "pkg remove 0123456789abcdef"] {
            assert!(pkg_word_ok(ok) && send_word_ok(ok), "{ok}");
        }
        for bad in [
            "pkg",
            "pkg add",
            "pkg add ab",
            &format!("pkg add {}", key.to_uppercase()),
            "pkg remove 01",
            "pkg trust x",
            "pkg list now",
        ] {
            assert!(!pkg_word_ok(bad) && !send_word_ok(bad), "{bad}");
        }
    }
}
