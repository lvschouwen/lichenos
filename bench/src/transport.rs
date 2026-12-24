//! The hardware boundary: [`Transport`] runs a [`Remote`] on the flash host. [`Ssh`] is the real one; the tests use
//! [`fake::FakeBadge`], which emulates the flash, the chip answer and the capture helper behind the same calls.
use crate::error::{bench, io, Result};
use crate::remote::{render, Remote, RemoteFile};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
}

/// Mask every MAC address (six hex pairs joined by `:` or `-`; esptool prints the chip's on connect) as
/// `xx:xx:xx:xx:xx:xx`, in place: the line stays (a CHECK line keeps its verdict), the address never reaches the
/// terminal, a saved log or a report.
pub fn mask_mac(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let hex = |b: u8| b.is_ascii_hexdigit();
    let mut i = 0;
    while i + 17 <= out.len() {
        let w = &out[i..i + 17];
        let sep = w[2];
        let is_mac = (sep == b':' || sep == b'-')
            && (0..6).all(|k| hex(w[3 * k]) && hex(w[3 * k + 1]) && (k == 5 || w[3 * k + 2] == sep));
        if is_mac {
            for k in 0..6 {
                out[i + 3 * k] = b'x';
                out[i + 3 * k + 1] = b'x';
            }
            i += 17;
        } else {
            i += 1;
        }
    }
    out
}

/// What of a command's output is masked: the badge's own text (esptool, the UART capture), never a file download.
pub fn shown(cmd: &Remote, data: &[u8]) -> Vec<u8> {
    match cmd {
        Remote::Esptool(_) | Remote::Capture(_) | Remote::Console { .. } | Remote::LogSince { .. } => mask_mac(data),
        _ => data.to_vec(),
    }
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

pub trait Transport {
    /// Run one command; a non-zero remote exit is an `Output`, not an error (callers decide).
    fn run(&mut self, cmd: &Remote) -> Result<Output>;
    /// Store `data` in the fixed remote file `f`.
    fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()>;
    /// Read the fixed remote file `f`.
    fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>>;
    /// Take the flash host for one job (`remote::job_hold`): refused (exit 3) while another job holds it, or with
    /// `pause` when the serial logger does not let go of the port. Held until [`Transport::end_job`].
    fn begin_job(&mut self, pause: bool) -> Result<()>;
    /// Give the flash host back (the logger pause ends with it). Never fails the job: a problem is only reported.
    fn end_job(&mut self);
    /// Upload the flash-host helper unless this transport did already.
    fn put_helper(&mut self, data: &[u8]) -> Result<()> {
        self.put(data, RemoteFile::Capture)
    }
    /// Append one line to the owner's serial log on the flash host. The only writer of `--- lichen-bench` lines:
    /// callers go through `benchlog::log`, which builds and sanitises the text.
    fn log_line(&mut self, text: &str) -> Result<()> {
        let out = self.run(&Remote::LogLine(text.to_string()))?;
        if out.code != 0 {
            return bench(format!("appending to the serial log failed (exit {})", out.code));
        }
        Ok(())
    }
}

/// ssh to the flash host. The host is validated by `badgecmd::badge` (`port::validate_host`); `--` ends ssh's options
/// before it, and the command is one argument, the text [`render`] built.
///
/// - No `-t`: the remote command gets a pipe as stdin that stays open while this side lives. When lichen-bench dies
///   (Ctrl-C, a lost link) it reaches EOF, which ends the capture helper and the job session (#661 review H1).
/// - `ServerAliveInterval` ends a session whose link died within a minute; every remote command also carries its
///   own `timeout` (see `remote::render`), so nothing waits forever on either side.
/// - Every command runs as `J=<token>; ...`: the token of this run's job session, checked by `remote::PORT_GUARD`.
/// - ssh's stderr is read here, the host name and MAC addresses masked, then shown: no host name reaches the
///   terminal or a log (`LogLevel=ERROR` keeps ssh's own banners out).
pub struct Ssh {
    pub host: String,
    /// Echo the remote stdout of long commands as it arrives.
    pub live: bool,
    /// The helper was uploaded by this command already (one upload per command, not per loop cycle).
    pub helper_sent: bool,
    /// This run's job token (`remote::token_ok`).
    pub token: String,
    job: Option<JobSession>,
}

/// The ssh session of `remote::job_hold`; its stdin is the job's lifeline.
struct JobSession {
    child: std::process::Child,
    /// Dropping it closes the lifeline ([`lifeline`]).
    alive: Option<std::sync::mpsc::Sender<()>>,
    relay: Option<std::thread::JoinHandle<()>>,
}

/// A line into `pipe` every `every`, the job's sign of life (`remote::job_hold`), from a thread of its own so that a
/// long port command does not stop it. The pipe is closed as soon as the returned sender is dropped.
fn lifeline(mut pipe: impl Write + Send + 'static, every: std::time::Duration) -> std::sync::mpsc::Sender<()> {
    let (alive, ended) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        while ended.recv_timeout(every) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            if pipe.write_all(b"\n").and_then(|()| pipe.flush()).is_err() {
                break;
            }
        }
    });
    alive
}

/// The command word of this run, for the record of who holds the bench, here (`lock`) and on the flash host.
pub fn command_name() -> String {
    let word = std::env::args().nth(1).unwrap_or_default();
    let ok = (1..=24).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    if ok {
        word
    } else {
        "?".into()
    }
}

/// A token no other run shares: the pid and the clock, in hex.
pub fn new_token() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{:08x}{:016x}", std::process::id(), nanos as u64)
}

/// How long the job session may take to say `held`: the ssh connect, the logger's release, and slack.
const HOLD_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// `text` with the flash host's name and MAC addresses masked.
pub fn scrub(text: &[u8], host: &str) -> Vec<u8> {
    let masked = mask_mac(text);
    if host.is_empty() {
        return masked;
    }
    String::from_utf8_lossy(&masked).replace(host, "<flash-host>").into_bytes()
}

fn end_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Ssh {
    pub fn new(host: String) -> Ssh {
        Ssh { host, live: true, helper_sent: false, token: new_token(), job: None }
    }

    fn command(&self, script: &str) -> Command {
        let mut c = Command::new("ssh");
        let script = format!("J={}; W='{}'; {script}", self.token, command_name());
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR"]);
        c.args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4", "--", &self.host, &script]);
        c
    }

    /// Start the job session and wait for its `held` line (or its refusal).
    fn hold(&mut self, pause: bool) -> Result<()> {
        if !crate::remote::token_ok(&self.token) {
            return bench("internal: a bad job token");
        }
        let script = render(&Remote::JobHold { pause }).map_err(crate::error::BenchError::Refused)?;
        let mut child = self
            .command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| io("ssh", e))?;
        let stdin = child.stdin.take();
        let relay = self.relay_stderr(&mut child);
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(so) = child.stdout.take() {
            std::thread::spawn(move || {
                use std::io::BufRead;
                // `held`, or "" at EOF; any other line (a login script's chatter) is skipped
                let mut r = std::io::BufReader::new(so);
                let mut line = String::new();
                while r.read_line(&mut line).unwrap_or(0) > 0 && line != "held\n" {
                    line.clear();
                }
                let _ = tx.send(line);
            });
        }
        let line = match rx.recv_timeout(HOLD_WAIT) {
            Ok(l) => l,
            Err(_) => {
                // no answer at all (a hung link): never wait on it further
                end_child(&mut child);
                return bench(format!(
                    "the job session on the flash host did not answer within {} s",
                    HOLD_WAIT.as_secs()
                ));
            }
        };
        if line == "held\n" {
            let every = std::time::Duration::from_secs(crate::remote::ALIVE_SECS);
            let alive = stdin.map(|s| lifeline(s, every));
            self.job = Some(JobSession { child, alive, relay });
            return Ok(());
        }
        // anything else ends the session (a refusal prints nothing on stdout, so its stdout reached EOF)
        drop(stdin);
        let code = child.wait().ok().and_then(|s| s.code());
        if let Some(r) = relay {
            let _ = r.join();
        }
        match code {
            Some(crate::remote::PORT_REFUSED) => crate::error::refused(
                "the flash host is busy: another job holds it, or the serial logger did not let go (see above)",
            ),
            Some(255) => bench("ssh to the flash host failed (exit 255)"),
            c => bench(format!("the job session on the flash host did not start (exit {c:?})")),
        }
    }

    /// ssh's stderr, scrubbed, line by line to ours, on its own thread (so a full pipe never blocks the remote side).
    fn relay_stderr(&self, child: &mut std::process::Child) -> Option<std::thread::JoinHandle<()>> {
        let err = child.stderr.take()?;
        let host = self.host.clone();
        Some(std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(err).split(b'\n').map_while(|l| l.ok()) {
                let mut l = scrub(&line, &host);
                l.push(b'\n');
                let _ = std::io::stderr().lock().write_all(&l);
            }
        }))
    }

    /// Read stdout to the end, echoing whole lines (MACs masked) when `live`.
    fn read_stdout(child: &mut std::process::Child, live: bool, fold: bool) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let mut shown = 0; // bytes of `out` up to the last whole line already echoed
        let mut quiet = UploadQuiet { fold, ..UploadQuiet::default() };
        let plain = verbose();
        if let Some(mut so) = child.stdout.take() {
            loop {
                let n = so.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
                if let Some(end) = out.iter().rposition(|&b| b == b'\n').map(|i| i + 1).filter(|&e| live && e > shown) {
                    let mut o = std::io::stdout().lock();
                    let text = if plain { out[shown..end].to_vec() } else { quiet.filter(&out[shown..end]) };
                    let _ = o.write_all(&mask_mac(&text));
                    let _ = o.flush();
                    shown = end;
                }
            }
        }
        if live && shown < out.len() {
            let text = if plain { out[shown..].to_vec() } else { quiet.filter(&out[shown..]) };
            let _ = std::io::stdout().lock().write_all(&mask_mac(&text));
        }
        if live && !plain {
            let mut tail = Vec::new();
            quiet.flush_into(&mut tail);
            quiet.announce_into(&mut tail);
            let _ = std::io::stdout().lock().write_all(&tail);
        }
        Ok(out)
    }
}

/// The live echo of a capture: an upload's progress (the helper's console passes every `fs data ok off=<n>` reply through): hidden, and one
/// summary line when the run of them ends (chunks, bytes, ms), so a 5 MiB upload does not put 200 KB of lines into the caller's
/// context. With `fold` (a capture) the boot log and every other console line is folded too: the echo keeps the helper's own
/// `--- ` notes (sends, replies), the `>> ` echoes and any line that looks like an error, panic or crash, and puts one line
/// for the rest when the first kept line follows it (lines, kernel-ready time, build). The full text stays in `out`, which the
/// run's log keeps. `LICHEN_BENCH_VERBOSE=1` restores every line.
#[derive(Default)]
struct UploadQuiet {
    chunks: u32,
    bytes: u64,
    since: Option<std::time::Instant>,
    fold: bool,
    hidden: u32,
    folded_at: u32,
    ready: Option<String>,
    build: Option<String>,
}

/// A console line the echo keeps (a fold hides the others): the helper's notes, and the markers of a failure.
fn keep_line(line: &str) -> bool {
    if line.starts_with("--- ") || line.starts_with(">> ") {
        return true;
    }
    let l = line.to_ascii_lowercase();
    ["panic", "crash", "fault", "error", "fail", "exception", "watchdog", "assert", "err reason=", "trap"]
        .iter()
        .any(|m| l.contains(m))
}

impl UploadQuiet {
    /// The part of `lines` (whole lines) to show.
    fn filter(&mut self, lines: &[u8]) -> Vec<u8> {
        let mut shown = Vec::new();
        for line in lines.split_inclusive(|&b| b == b'\n') {
            let text = String::from_utf8_lossy(line);
            let off = text.trim_end().strip_prefix("fs data ok off=").and_then(|n| n.parse::<u64>().ok());
            match off {
                Some(n) => {
                    self.since.get_or_insert_with(std::time::Instant::now);
                    self.chunks += 1;
                    self.bytes = n;
                }
                None => {
                    self.flush_into(&mut shown);
                    let t = text.trim_end();
                    if self.fold && !keep_line(t) {
                        self.hide(t);
                    } else {
                        self.announce_into(&mut shown);
                        shown.extend_from_slice(line);
                    }
                }
            }
        }
        shown
    }

    /// A line the fold hides: counted, and its kernel-ready time and build id remembered for the summary.
    fn hide(&mut self, line: &str) {
        self.hidden += 1;
        if self.ready.is_none() && line.starts_with('[') && line.contains("kernel ready") {
            self.ready = line.strip_prefix('[').and_then(|r| r.split_once(']')).map(|(t, _)| t.trim().to_string());
        }
        if self.build.is_none() {
            let sha = line.split_once("lichen-v3 ").and_then(|(_, r)| r.split_whitespace().next());
            self.build = sha.map(|s| format!("fw-{s}"));
        }
    }

    /// The one line for the hidden lines so far, before the next kept line (and again for the lines after it, at the end).
    fn announce_into(&mut self, shown: &mut Vec<u8>) {
        if self.hidden == self.folded_at {
            return;
        }
        let ready = self.ready.as_deref().map_or("not seen".to_string(), |t| format!("{t} s"));
        let build = self.build.as_deref().unwrap_or("unknown");
        let line = if self.folded_at == 0 {
            format!(
                "boot: {} lines, kernel ready at {ready}, build {build}; full log in the run's log file\n",
                self.hidden
            )
        } else {
            format!("({} more console lines hidden; full log in the run's log file)\n", self.hidden - self.folded_at)
        };
        shown.extend_from_slice(line.as_bytes());
        self.folded_at = self.hidden;
    }

    fn flush_into(&mut self, shown: &mut Vec<u8>) {
        if let Some(t) = self.since.take() {
            let ms = t.elapsed().as_millis();
            shown.extend_from_slice(
                format!(
                    "upload: {} chunks, {} bytes, {ms} ms (per-chunk lines are in the log)\n",
                    self.chunks, self.bytes
                )
                .as_bytes(),
            );
            self.chunks = 0;
            self.bytes = 0;
        }
    }
}

fn verbose() -> bool {
    std::env::var_os("LICHEN_BENCH_VERBOSE").is_some_and(|v| v == "1")
}

impl Drop for Ssh {
    fn drop(&mut self) {
        self.end_job();
    }
}

impl Transport for Ssh {
    fn begin_job(&mut self, pause: bool) -> Result<()> {
        if self.job.is_some() {
            return bench("internal: a job is already held");
        }
        self.hold(pause)
    }

    fn end_job(&mut self) {
        let Some(mut j) = self.job.take() else { return };
        drop(j.alive.take()); // EOF: the session waits for the port lock, ends the pause and exits
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match j.child.try_wait() {
                Ok(Some(s)) if s.success() => break,
                Ok(Some(s)) => {
                    eprintln!("lichen-bench: the job session ended with {s}");
                    break;
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50))
                }
                _ => {
                    // the remote side carries on by itself: it waits for the port lock, then ends the pause
                    eprintln!("lichen-bench: the job session did not end within 30 s; the flash host finishes it");
                    end_child(&mut j.child);
                    break;
                }
            }
        }
        if let Some(r) = j.relay.take() {
            let _ = r.join();
        }
    }

    fn put_helper(&mut self, data: &[u8]) -> Result<()> {
        if !self.helper_sent {
            self.put(data, RemoteFile::Capture)?;
            self.helper_sent = true;
        }
        Ok(())
    }

    fn run(&mut self, cmd: &Remote) -> Result<Output> {
        let script = render(cmd).map_err(crate::error::BenchError::Refused)?;
        let mut child = self
            .command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| io("ssh", e))?;
        let stdin = child.stdin.take(); // held open until the command is done: its EOF means "we are gone"
        let relay = self.relay_stderr(&mut child);
        let out = match Self::read_stdout(&mut child, self.live && cmd.live(), matches!(cmd, Remote::Capture(_))) {
            Ok(o) => o,
            Err(e) => {
                end_child(&mut child);
                return Err(io("ssh read", e));
            }
        };
        drop(stdin);
        let status = child.wait().map_err(|e| io("ssh", e))?;
        if let Some(r) = relay {
            let _ = r.join();
        }
        let out = self::shown(cmd, &out);
        // ssh's own failures are 255; a signal has no code
        match status.code() {
            Some(255) => bench("ssh to the flash host failed (exit 255)"),
            Some(code) => Ok(Output { code, stdout: out }),
            None => bench("ssh was killed by a signal"),
        }
    }

    fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()> {
        let script = render(&Remote::Put(f)).map_err(crate::error::BenchError::Refused)?;
        let mut child = self
            .command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| io("ssh", e))?;
        let relay = self.relay_stderr(&mut child);
        if let Some(mut si) = child.stdin.take()
            && let Err(e) = si.write_all(data)
        {
            drop(si);
            end_child(&mut child);
            return Err(io("ssh upload", e));
        }
        let status = child.wait().map_err(|e| io("ssh", e))?;
        if let Some(r) = relay {
            let _ = r.join();
        }
        if !status.success() {
            return bench(format!("upload of {} failed ({status})", f.name()));
        }
        Ok(())
    }

    fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>> {
        let out = self.run(&Remote::Get(f))?;
        if out.code != 0 {
            return bench(format!("download of {} failed (exit {})", f.name(), out.code));
        }
        Ok(out.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esptool::{After, Invocation, Op};

    #[test]
    fn macs_are_masked_in_place_and_the_line_stays() {
        let got = mask_mac(b"MAC: 00:11:22:aa:BB:55\nCHECK x FAIL peer 0a-1b-2c-3d-4e-5f\nCHECK hmac PASS 12:34\n");
        assert_eq!(got, b"MAC: xx:xx:xx:xx:xx:xx\nCHECK x FAIL peer xx-xx-xx-xx-xx-xx\nCHECK hmac PASS 12:34\n");
        let r = crate::logparse::parse(&String::from_utf8_lossy(&got));
        assert_eq!(r.checks[0].verdict, "FAIL", "a masked line keeps its verdict");
    }

    #[test]
    fn the_lifeline_writes_lines_until_it_is_dropped_and_then_closes() {
        use std::io::Read;
        let (mut read, write) = std::io::pipe().unwrap();
        let alive = lifeline(write, std::time::Duration::from_millis(5));
        let mut two = [0u8; 2];
        read.read_exact(&mut two).unwrap();
        assert_eq!(&two, b"\n\n");
        drop(alive);
        let mut rest = Vec::new();
        read.read_to_end(&mut rest).unwrap(); // returns: the pipe was closed
        assert!(rest.iter().all(|&b| b == b'\n'));
    }

    #[test]
    fn remote_errors_never_show_the_host() {
        let got = scrub(b"connect to host flash-host port 22: refused, peer 00:11:22:33:44:55", "flash-host");
        assert_eq!(got, b"connect to host <flash-host> port 22: refused, peer xx:xx:xx:xx:xx:xx");
    }

    #[test]
    fn a_file_download_is_never_masked() {
        let bin = b"\x0011:22:33:44:55:66\xff".to_vec();
        assert_eq!(shown(&Remote::Get(RemoteFile::Table), &bin), bin);
        let inv = Invocation::new("/dev/serial/by-id/usb-1a86_x", Op::ChipId, After::NoReset);
        assert_ne!(shown(&Remote::Esptool(inv), &bin), bin);
    }
}

#[cfg(test)]
pub mod fake {
    //! A badge on a flash host, in memory: 16 MB of flash, a chip name, the logger pause, the capture helper.
    use super::*;
    use crate::esptool::Op;
    use crate::remote::{CaptureMode, PORT_REFUSED};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    pub struct FakeBadge {
        pub flash: Vec<u8>,
        pub chip: String,
        pub files: HashMap<RemoteFile, Vec<u8>>,
        /// Every rendered command, in order (render must succeed, so the audit runs).
        pub log: Vec<String>,
        pub ops: Vec<Remote>,
        /// The logger never lets go of the port.
        pub logger_stuck: bool,
        /// Flip one bit of what is written (a bad write the verify must catch).
        pub corrupt_write: bool,
        /// Flip one bit of an upload (a bad transfer the sha256 must catch).
        pub corrupt_upload: bool,
        /// What the capture helper prints, and its exit code.
        pub capture_output: Vec<u8>,
        /// Outputs for the next captures, one each, before `capture_output` takes over (a scenario's steps).
        pub capture_queue: Vec<Vec<u8>>,
        pub capture_code: i32,
        /// Number of hard resets the badge saw.
        pub resets: u32,
        /// After this many verified writes the chip answers as another one (a refusal halfway through a job).
        pub chip_after_writes: Option<(usize, String)>,
        writes: usize,
        /// Every `--- lichen-bench` line written to the serial log, in order.
        pub serial_log: Vec<String>,
        /// Console replies, one per Console command, in order.
        pub console: Vec<String>,
        /// After this many captures the helper fails (exit 1: a bench error, e.g. ssh or esptool trouble).
        pub fail_capture_after: Option<u32>,
        captures: u32,
        /// A job is held (begin_job .. end_job), and whether it paused the logger.
        pub job: Option<bool>,
        /// Jobs begun and ended, and the pauses among them.
        pub jobs_begun: u32,
        pub jobs_ended: u32,
        pub pauses: u32,
        /// Port commands that ran outside a paused job (each job pauses once for all of them).
        pub unpaused_port_cmds: u32,
        /// Another job holds the flash host: begin_job is refused.
        pub host_busy: bool,
    }

    impl FakeBadge {
        pub fn new(table: &[u8]) -> Self {
            let mut flash = vec![0xFF; crate::region::FLASH_SIZE as usize];
            flash[0x8000..0x8000 + table.len()].copy_from_slice(table);
            FakeBadge {
                flash,
                chip: "ESP32-P4".into(),
                files: HashMap::new(),
                log: Vec::new(),
                ops: Vec::new(),
                logger_stuck: false,
                corrupt_write: false,
                corrupt_upload: false,
                capture_output: Vec::new(),
                capture_queue: Vec::new(),
                capture_code: 0,
                resets: 0,
                chip_after_writes: None,
                writes: 0,
                serial_log: Vec::new(),
                console: Vec::new(),
                fail_capture_after: None,
                captures: 0,
                job: None,
                jobs_begun: 0,
                jobs_ended: 0,
                pauses: 0,
                unpaused_port_cmds: 0,
                host_busy: false,
            }
        }

        /// How many captures ran.
        pub fn captures(&self) -> u32 {
            self.captures
        }

        /// Whether anything was written to flash (a write-flash or erase-flash ran).
        pub fn wrote(&self) -> bool {
            self.ops
                .iter()
                .any(|o| matches!(o, Remote::Esptool(i) if matches!(i.op, Op::WriteFlash { .. } | Op::EraseAll(_))))
        }

        fn esptool(&mut self, inv: &crate::esptool::Invocation) -> Output {
            let fail = |m: &str| Output { code: 2, stdout: m.as_bytes().to_vec() };
            if self.chip != "ESP32-P4" {
                return fail("A fatal error occurred: This chip is not ESP32-P4. Wrong --chip argument?");
            }
            let out = match &inv.op {
                Op::ChipId => Output {
                    code: 0,
                    stdout: format!("Chip type:          {} (revision v1.0)\n", self.chip).into_bytes(),
                },
                Op::FlashId => Output { code: 0, stdout: b"Detected flash size: 16MB\n".to_vec() },
                Op::ReadFlash { offset, len, file } => {
                    let (o, l) = (*offset as usize, *len as usize);
                    self.files.insert(*file, self.flash[o..o + l].to_vec());
                    Output::default()
                }
                Op::WriteFlash { offset, file } => {
                    let mut data = self.files.get(file).cloned().unwrap_or_default();
                    if self.corrupt_write && !data.is_empty() {
                        data[0] ^= 1;
                    }
                    let o = *offset as usize;
                    // erase whole sectors, then write
                    let end = o + data.len().div_ceil(0x1000) * 0x1000;
                    self.flash[o..end].fill(0xFF);
                    self.flash[o..o + data.len()].copy_from_slice(&data);
                    Output::default()
                }
                Op::VerifyFlash { offset, file } => {
                    let data = self.files.get(file).cloned().unwrap_or_default();
                    let o = *offset as usize;
                    if self.flash[o..o + data.len()] == data[..] {
                        self.writes += 1;
                        Output { code: 0, stdout: b"-- verify OK (digest matched)\n".to_vec() }
                    } else {
                        fail("Verification failed")
                    }
                }
                Op::EraseAll(_) => {
                    self.flash.fill(0xFF);
                    Output::default()
                }
            };
            if inv.after == crate::esptool::After::HardReset && out.code == 0 {
                self.resets += 1;
            }
            out
        }
    }

    impl Transport for FakeBadge {
        fn run(&mut self, cmd: &Remote) -> Result<Output> {
            let script = render(cmd).map_err(crate::error::BenchError::Refused)?;
            self.log.push(script);
            self.ops.push(cmd.clone());
            if let Some((n, chip)) = &self.chip_after_writes
                && self.writes >= *n
            {
                self.chip = chip.clone();
            }

            let port_cmd = matches!(cmd, Remote::Esptool(_) | Remote::Capture(_));
            if port_cmd && self.logger_stuck {
                return Ok(Output { code: PORT_REFUSED, stdout: Vec::new() });
            }
            if port_cmd && self.job != Some(true) {
                self.unpaused_port_cmds += 1;
            }
            Ok(match cmd {
                Remote::Prepare | Remote::Put(_) => Output::default(),
                Remote::Get(f) => Output { code: 0, stdout: self.files.get(f).cloned().unwrap_or_default() },
                Remote::Sha256(f) => {
                    let d = Sha256::digest(self.files.get(f).cloned().unwrap_or_default());
                    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
                    Output { code: 0, stdout: format!("{hex}  {}\n", f.name()).into_bytes() }
                }
                Remote::Esptool(inv) => self.esptool(inv),
                Remote::LogLine(_) | Remote::JobHold { .. } | Remote::LogSince { .. } => Output::default(),
                Remote::Console { .. } | Remote::Screen { .. } => {
                    let reply = if self.console.is_empty() {
                        "err reason=no_reply".to_string()
                    } else {
                        self.console.remove(0)
                    };
                    Output { code: 0, stdout: reply.into_bytes() }
                }
                Remote::Capture(c) => {
                    if self.chip != "ESP32-P4" {
                        return Ok(Output { code: 4, stdout: Vec::new() });
                    }
                    self.captures += 1;
                    if self.fail_capture_after.is_some_and(|n| self.captures > n) {
                        return Ok(Output { code: 1, stdout: b"Traceback: serial exception".to_vec() });
                    }
                    if c.mode == CaptureMode::Reset || c.mode == CaptureMode::LoadRam {
                        self.resets += 1;
                    }
                    let stdout = if self.capture_queue.is_empty() {
                        self.capture_output.clone()
                    } else {
                        self.capture_queue.remove(0)
                    };
                    Output { code: self.capture_code, stdout }
                }
            })
        }

        fn begin_job(&mut self, pause: bool) -> Result<()> {
            assert!(self.job.is_none(), "a job inside a job");
            render(&Remote::JobHold { pause }).map_err(crate::error::BenchError::Refused)?;
            if self.host_busy || (pause && self.logger_stuck) {
                return crate::error::refused("the flash host is busy");
            }
            self.jobs_begun += 1;
            self.pauses += u32::from(pause);
            self.job = Some(pause);
            Ok(())
        }

        fn end_job(&mut self) {
            if self.job.take().is_some() {
                self.jobs_ended += 1;
            }
        }

        fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()> {
            render(&Remote::Put(f)).map_err(crate::error::BenchError::Refused)?;
            self.ops.push(Remote::Put(f));
            let mut d = data.to_vec();
            if self.corrupt_upload && !d.is_empty() {
                d[0] ^= 1;
            }
            self.files.insert(f, d);
            Ok(())
        }

        fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>> {
            self.ops.push(Remote::Get(f));
            Ok(self.files.get(&f).cloned().unwrap_or_default())
        }

        fn log_line(&mut self, text: &str) -> Result<()> {
            render(&Remote::LogLine(text.to_string())).map_err(crate::error::BenchError::Refused)?;
            self.serial_log.push(text.to_string());
            Ok(())
        }
    }
}

#[cfg(test)]
mod upload_quiet_tests {
    use super::UploadQuiet;

    #[test]
    fn a_run_of_fs_data_ok_lines_becomes_one_summary_line() {
        let mut q = UploadQuiet::default();
        let mut text = String::from("--- send fs upload /a\n");
        for i in 1..=300u64 {
            text.push_str(&format!("fs data ok off={}\n", i * 512));
        }
        text.push_str("fs upload ok bytes=153600 sha=ab\n");
        let out = String::from_utf8(q.filter(text.as_bytes())).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert_eq!(lines[0], "--- send fs upload /a");
        assert!(lines[1].starts_with("upload: 300 chunks, 153600 bytes, "), "{}", lines[1]);
        assert_eq!(lines[2], "fs upload ok bytes=153600 sha=ab", "an error, a retry or the result passes in full");
    }

    #[test]
    fn lines_split_over_reads_and_other_output_pass_unchanged() {
        let mut q = UploadQuiet::default();
        assert_eq!(q.filter(b"err reason=no_card\n"), b"err reason=no_card\n");
        assert!(q.filter(b"fs data ok off=512\n").is_empty());
        let mut tail = Vec::new();
        q.flush_into(&mut tail);
        assert!(String::from_utf8(tail).unwrap().starts_with("upload: 1 chunks, 512 bytes"));
    }

    #[test]
    fn a_capture_echo_folds_the_boot_log_and_keeps_notes_errors_and_panics() {
        let mut q = UploadQuiet { fold: true, ..UploadQuiet::default() };
        let text = "ESP-ROM:esp32p4\n[     0.004512] p4.0 lichen-v3 db36835f platform esp32p4 abi 2 prod\n\
[     0.007722] p4.0 kernel: boot info a1=0x14\n[     3.765993] p4.0 kernel ready: 9 apps on core 1\n\
--- send ver\n[     4.1] p4.0 heartbeat ok\n--- got ver kernel=x\n--- reply ver ok\n\
[     9.0] p4.0 PANIC: store fault at 0x0\n";
        let mut out = String::from_utf8(q.filter(text.as_bytes())).unwrap();
        let mut tail = Vec::new();
        q.flush_into(&mut tail);
        q.announce_into(&mut tail);
        out.push_str(&String::from_utf8(tail).unwrap());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0], "boot: 4 lines, kernel ready at 3.765993 s, build fw-db36835f; full log in the run's log file",
            "{out}"
        );
        assert_eq!(lines[1], "--- send ver");
        assert!(lines[2].starts_with("(1 more console lines hidden"), "{out}");
        assert_eq!(
            &lines[3..],
            ["--- got ver kernel=x", "--- reply ver ok", "[     9.0] p4.0 PANIC: store fault at 0x0"],
            "{out}"
        );
        assert!(!out.contains("ESP-ROM") && !out.contains("heartbeat"), "{out}");
    }
}
