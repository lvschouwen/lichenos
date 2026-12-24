//! Diagnostic console core (#660): line assembler, command parser and reply formatter. Pure logic: the kernel feeds
//! UART bytes in, acts on the parsed `Command`, fills a `Snapshot` and renders the reply. The console never reads
//! kernel state itself, so it cannot block the scheduler or race the apps.
//!
//! # Reply format (parsed by the bench tool, #661)
//! A reply is one or more lines, each `tag key=value key=value ...`, fields separated by one space, lines ended by
//! `\n`. The first word is the record tag; values never contain a space or `=` (text values are sanitised: bytes
//! outside printable ASCII, space and `=` become `_`, an empty text becomes `-`). Integers are decimal, except fault
//! `cause`/`pc`/`tval` which are `0x` + 8 lowercase hex digits. Every reply ends with exactly one terminator line:
//! `ok`, or `err reason=<token>` (reasons: see `ParseError::reason` and `LineError::reason`). Keys and their order
//! are stable; new keys are only ever appended to a line.
//!
//! ```text
//! ver kernel=<s> stage=<s> build=<s>          up ms=<n>
//! boot slot=<n> reset=<s> count=<n> apps=<all|none> degraded=<-|safe|pma0|pma1|psram>   (#682)
//! clk cpu_hz=<n> psram_hz=<n>   then 2 x  heat sensor=<die|board> mc=<n> peak_mc=<n> rise_mc=<n>   (since the start;
//!                           the steepest rise in 60 s that the limit counts, from 60 degrees on the die and 40 on the
//!                           board; mc=0: no reading, #860)
//! ipc sent=<n> recv=<n> dropped=<n> syscalls=<n>
//!                                             then 2 x  idle core=<0|1> kcycles=<n> tick=<n> bell=<n> other=<n>
//!                                                       held=<n> masked=<0|1>   (one line; #659 phase 2e)
//! wdt enabled=<0|1> timeout_ms=<n> feeds=<n> since_feed_ms=<n>
//! mem pools=<n> procs=<n>   then      ecc errors=<n> addr=0x<8 hex> bit=<n>   (the PSRAM ECC counter, #917)
//!                           then n x  pool name=<s> total=<n> used=<n> peak=<n>
//!                           then m x  memproc pid=<n> name=<s> used=<n>
//! ps count=<n>              then n x  proc pid=<n> name=<s> state=<ready|run|blocked|zombie> cycles=<n>
//! faults count=<n>          then n x  fault idx=<n> pid=<n> cause=0x.. pc=0x.. tval=0x.. cycle=<n>   (newest first)
//!                           (cycle= is core 0's CPU-cycle time at booking the end report, a round after the fault)
//! run app=<s> state=requested         kill pid=<n> state=requested      help cmds=<a,b,...>
//! ```
use crate::ipi::IdleStats;
use crate::power::Seen;
use core::fmt::{self, Display, Write};

/// Longest accepted line, terminator excluded.
pub const LINE_MAX: usize = 96;
/// Longest app name `run` accepts.
pub const APP_NAME_MAX: usize = 16;

/// Why a received line was dropped before parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineError {
    Overflow,
    NonPrintable,
}
impl LineError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Overflow => "line_too_long",
            Self::NonPrintable => "bad_byte",
        }
    }
}

/// Result of feeding one byte to the assembler.
#[derive(Debug, PartialEq, Eq)]
pub enum Feed<'a> {
    /// Nothing to act on yet (or an empty line).
    Pending,
    /// A complete printable-ASCII line, valid until the next `feed`.
    Line(&'a str),
    /// The line just ended was discarded.
    Error(LineError),
}

/// Fixed-buffer line assembler. CR or LF ends a line (an empty line is ignored, so CRLF works), BS and DEL erase the
/// last byte, bytes outside 0x20..=0x7e poison the line. A poisoned or overflowing line is swallowed up to its
/// terminator and reported once there, so the caller sends exactly one error reply.
pub struct LineAssembler<const N: usize = LINE_MAX> {
    buf: [u8; N],
    len: usize,
    bad: Option<LineError>,
    ready: bool,
    lenient_lead: bool,
}
impl<const N: usize> LineAssembler<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0, bad: None, ready: false, lenient_lead: false }
    }
    /// Like `new`, but non-printable bytes before the first printable byte of a line are dropped instead of
    /// poisoning it (#849: stale UART bytes ahead of the first word of a dev console). Junk after the first
    /// printable byte still poisons the line.
    pub const fn new_lenient_lead() -> Self {
        Self { buf: [0; N], len: 0, bad: None, ready: false, lenient_lead: true }
    }
    pub fn feed(&mut self, b: u8) -> Feed<'_> {
        if self.ready {
            self.ready = false;
            self.len = 0;
        }
        match b {
            b'\r' | b'\n' => return self.finish(),
            8 | 0x7f => self.len = self.len.saturating_sub(1),
            0x20..=0x7e => self.push(b),
            _ if self.lenient_lead && self.len == 0 && self.bad.is_none() => {}
            _ => self.bad = self.bad.or(Some(LineError::NonPrintable)),
        }
        Feed::Pending
    }
    fn push(&mut self, b: u8) {
        if self.bad.is_some() {
            return;
        }
        if self.len < N {
            self.buf[self.len] = b;
            self.len += 1;
        } else {
            self.bad = Some(LineError::Overflow);
        }
    }
    fn finish(&mut self) -> Feed<'_> {
        if let Some(e) = self.bad.take() {
            self.len = 0;
            return Feed::Error(e);
        }
        if self.len == 0 {
            return Feed::Pending;
        }
        self.ready = true;
        // Printable ASCII only, so this cannot fail; the fallback keeps the path panic-free.
        Feed::Line(core::str::from_utf8(&self.buf[..self.len]).unwrap_or(""))
    }
}
impl<const N: usize> Default for LineAssembler<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// A validated app name: 1..=16 bytes of `a-z 0-9 _ -`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppName {
    buf: [u8; APP_NAME_MAX],
    len: u8,
}
impl AppName {
    pub fn new(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= APP_NAME_MAX
            && b.iter().all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'));
        if !ok {
            return None;
        }
        let mut buf = [0; APP_NAME_MAX];
        buf[..b.len()].copy_from_slice(b);
        Some(Self { buf, len: b.len() as u8 })
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }
}

/// A parsed command. `Run` and `Kill` are requests: the kernel acts, the console does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Ver,
    Boot,
    Up,
    Clk,
    Mem,
    Ps,
    Ipc,
    Faults,
    Wdt,
    Help,
    Run(AppName),
    Kill(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    UnknownCommand,
    ExtraArgs,
    MissingArg,
    BadAppName,
    BadPid,
    PidRange,
}
impl ParseError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::UnknownCommand => "unknown_command",
            Self::ExtraArgs => "extra_args",
            Self::MissingArg => "missing_arg",
            Self::BadAppName => "bad_app_name",
            Self::BadPid => "bad_pid",
            Self::PidRange => "pid_range",
        }
    }
}

const SIMPLE: [(&str, Command); 10] = [
    ("ver", Command::Ver),
    ("boot", Command::Boot),
    ("up", Command::Up),
    ("clk", Command::Clk),
    ("mem", Command::Mem),
    ("ps", Command::Ps),
    ("ipc", Command::Ipc),
    ("faults", Command::Faults),
    ("wdt", Command::Wdt),
    ("help", Command::Help),
];
const HELP: &str = "ver,boot,up,clk,mem,ps,ipc,faults,wdt,run,kill,help";

fn one_arg(arg: Option<&str>, extra: bool) -> Result<&str, ParseError> {
    match (arg, extra) {
        (None, _) => Err(ParseError::MissingArg),
        (Some(_), true) => Err(ParseError::ExtraArgs),
        (Some(a), false) => Ok(a),
    }
}

/// Parse one line (words split on spaces, commands are case-sensitive). `pid_max` is the kernel's process-table size:
/// `kill` accepts 1..=pid_max (pid 0 is the kernel, never killable) and no leading zeros.
pub fn parse(line: &str, pid_max: u8) -> Result<Command, ParseError> {
    let mut words = line.split(' ').filter(|w| !w.is_empty());
    let name = words.next().ok_or(ParseError::Empty)?;
    let arg = words.next();
    let extra = words.next().is_some();
    match name {
        "run" => AppName::new(one_arg(arg, extra)?).map(Command::Run).ok_or(ParseError::BadAppName),
        "kill" => {
            let a = one_arg(arg, extra)?;
            if a.is_empty()
                || a.len() > 3
                || (a.len() > 1 && a.starts_with('0'))
                || !a.bytes().all(|c| c.is_ascii_digit())
            {
                return Err(ParseError::BadPid);
            }
            match a.parse::<u8>() {
                Ok(p) if (1..=pid_max).contains(&p) => Ok(Command::Kill(p)),
                _ => Err(ParseError::PidRange),
            }
        }
        _ => {
            let (_, cmd) = SIMPLE.iter().find(|(n, _)| *n == name).ok_or(ParseError::UnknownCommand)?;
            if arg.is_some() {
                return Err(ParseError::ExtraArgs);
            }
            Ok(*cmd)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcState {
    Ready,
    Running,
    Blocked,
    Zombie,
}
impl ProcState {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "run",
            Self::Blocked => "blocked",
            Self::Zombie => "zombie",
        }
    }
}

#[derive(Clone, Copy)]
pub struct VersionInfo<'a> {
    pub kernel: &'a str,
    pub stage: &'a str,
    pub build: &'a str,
}
#[derive(Clone, Copy)]
pub struct BootInfo<'a> {
    pub slot: u8,
    pub reset: &'a str,
    pub count: u32,
    /// The degraded-boot gate's token (`gate::Degraded::token`), None when the apps run (#682).
    pub degraded: Option<&'a str>,
}
#[derive(Clone, Copy)]
pub struct ClockInfo {
    pub cpu_hz: u32,
    pub psram_hz: u32,
}
#[derive(Clone, Copy)]
pub struct PoolInfo<'a> {
    pub name: &'a str,
    pub total: u32,
    pub used: u32,
    pub peak: u32,
}
/// The PSRAM ECC counter (#917): errors the controller counted since boot (corrected ones and any uncorrectable alike;
/// reads of bytes never written since ECC came on count too), and the last one's controller address and bit (0..127
/// within its 16 data bytes). All 0 while none was seen.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct EccInfo {
    pub errors: u32,
    pub addr: u32,
    pub bit: u32,
}
#[derive(Clone, Copy)]
pub struct ProcInfo<'a> {
    pub pid: u8,
    pub name: &'a str,
    pub state: ProcState,
    pub cycles: u64,
    pub mem_used: u32,
}
#[derive(Clone, Copy, Default)]
pub struct IpcInfo {
    pub sent: u32,
    pub recv: u32,
    pub dropped: u32,
    pub syscalls: u32,
}
#[derive(Clone, Copy)]
pub struct FaultRecord {
    pub pid: u8,
    pub cause: u32,
    pub pc: u32,
    pub tval: u32,
    pub cycle: u64,
}
#[derive(Clone, Copy)]
pub struct WdtInfo {
    pub enabled: bool,
    pub timeout_ms: u32,
    pub feeds: u32,
    pub since_feed_ms: u32,
}

/// Everything a reply can show, copied by the kernel at one instant. Slices hold the newest-first fault list and the
/// live pools and processes.
pub struct Snapshot<'a> {
    pub version: VersionInfo<'a>,
    pub boot: BootInfo<'a>,
    pub uptime_ms: u64,
    pub clock: ClockInfo,
    /// What the temperature monitors saw: the die, then the board.
    pub heat: [Seen; 2],
    pub pools: &'a [PoolInfo<'a>],
    pub procs: &'a [ProcInfo<'a>],
    pub ipc: IpcInfo,
    /// Each core's idle counters (`ipc`'s `idle` lines, by core): idle time in units of 1024 cycles, wakes by cause
    /// (tick, doorbell, neither), doorbell wakes held after their clear, and whether the doorbell was masked. All
    /// counters wrap; a core that does not meter a counter shows 0 there (core 0 has no idle time or ticks).
    pub idle: [IdleStats; 2],
    pub faults: &'a [FaultRecord],
    pub wdt: WdtInfo,
    pub ecc: EccInfo,
}

/// A text value made safe for the `key=value` grammar.
struct Tok<'a>(&'a str);
impl Display for Tok<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_char('-');
        }
        self.0.bytes().try_for_each(|b| f.write_char(if b.is_ascii_graphic() && b != b'=' { b as char } else { '_' }))
    }
}

/// Render the reply; if the sink fails midway, append `err reason=output_truncated` so the reply still ends in a
/// terminator (the sink may be full again, then the error is returned). The kernel's UART writer is blocking and
/// infallible in practice; this covers a bounded or test sink.
pub fn render_or_truncated<W: Write>(cmd: &Command, snap: &Snapshot, w: &mut W) -> fmt::Result {
    match render(cmd, snap, w) {
        Ok(()) => Ok(()),
        Err(_) => render_error(w, "output_truncated"),
    }
}

/// The reason a word gets when the kernel's cold code, which acts on it, is not installed (#856).
pub const NO_COLD_CODE: &str = "no_cold_code";

pub fn render_ok<W: Write>(w: &mut W) -> fmt::Result {
    w.write_str("ok\n")
}
pub fn render_error<W: Write>(w: &mut W, reason: &str) -> fmt::Result {
    writeln!(w, "err reason={}", Tok(reason))
}

/// Render the reply to `cmd` from `snap`, ending with `ok`. `Run` and `Kill` only acknowledge the request; the kernel
/// acts and can follow with its own `render_error` instead if it refuses.
pub fn render<W: Write>(cmd: &Command, snap: &Snapshot, w: &mut W) -> fmt::Result {
    match cmd {
        Command::Ver => {
            let v = &snap.version;
            writeln!(w, "ver kernel={} stage={} build={}", Tok(v.kernel), Tok(v.stage), Tok(v.build))?
        }
        Command::Boot => {
            let b = &snap.boot;
            let apps = if b.degraded.is_some() { "none" } else { "all" };
            let why = Tok(b.degraded.unwrap_or(""));
            writeln!(w, "boot slot={} reset={} count={} apps={apps} degraded={why}", b.slot, Tok(b.reset), b.count)?
        }
        Command::Up => writeln!(w, "up ms={}", snap.uptime_ms)?,
        Command::Clk => {
            writeln!(w, "clk cpu_hz={} psram_hz={}", snap.clock.cpu_hz, snap.clock.psram_hz)?;
            for (name, h) in ["die", "board"].iter().zip(&snap.heat) {
                writeln!(w, "heat sensor={name} mc={} peak_mc={} rise_mc={}", h.now_mc, h.peak_mc, h.rise_mc)?;
            }
        }
        Command::Mem => render_mem(snap, w)?,
        Command::Ps => render_ps(snap, w)?,
        Command::Ipc => {
            let i = &snap.ipc;
            writeln!(w, "ipc sent={} recv={} dropped={} syscalls={}", i.sent, i.recv, i.dropped, i.syscalls)?;
            for (core, s) in snap.idle.iter().enumerate() {
                let k = &s.wakes;
                writeln!(
                    w,
                    "idle core={core} kcycles={} tick={} bell={} other={} held={} masked={}",
                    s.idle_kcycles, k.tick, k.bell, k.other, k.held, k.masked as u8
                )?
            }
        }
        Command::Faults => render_faults(snap, w)?,
        Command::Wdt => {
            let d = &snap.wdt;
            writeln!(
                w,
                "wdt enabled={} timeout_ms={} feeds={} since_feed_ms={}",
                d.enabled as u8, d.timeout_ms, d.feeds, d.since_feed_ms
            )?
        }
        Command::Help => writeln!(w, "help cmds={HELP}")?,
        Command::Run(a) => writeln!(w, "run app={} state=requested", Tok(a.as_str()))?,
        Command::Kill(p) => writeln!(w, "kill pid={p} state=requested")?,
    }
    render_ok(w)
}

fn render_mem<W: Write>(snap: &Snapshot, w: &mut W) -> fmt::Result {
    writeln!(w, "mem pools={} procs={}", snap.pools.len(), snap.procs.len())?;
    // its own record (#917): the host parsers hold each record to its exact keys, so the head stays as it was
    let e = snap.ecc;
    writeln!(w, "ecc errors={} addr={:#010x} bit={}", e.errors, e.addr, e.bit)?;
    for p in snap.pools {
        writeln!(w, "pool name={} total={} used={} peak={}", Tok(p.name), p.total, p.used, p.peak)?;
    }
    for p in snap.procs {
        writeln!(w, "memproc pid={} name={} used={}", p.pid, Tok(p.name), p.mem_used)?;
    }
    Ok(())
}
fn render_ps<W: Write>(snap: &Snapshot, w: &mut W) -> fmt::Result {
    writeln!(w, "ps count={}", snap.procs.len())?;
    for p in snap.procs {
        writeln!(w, "proc pid={} name={} state={} cycles={}", p.pid, Tok(p.name), p.state.name(), p.cycles)?;
    }
    Ok(())
}
fn render_faults<W: Write>(snap: &Snapshot, w: &mut W) -> fmt::Result {
    writeln!(w, "faults count={}", snap.faults.len())?;
    for (i, f) in snap.faults.iter().enumerate() {
        writeln!(
            w,
            "fault idx={i} pid={} cause={:#010x} pc={:#010x} tval={:#010x} cycle={}",
            f.pid, f.cause, f.pc, f.tval, f.cycle
        )?;
    }
    Ok(())
}

/// `rtc<n>` for the ROM's raw reset cause (no name table is trusted yet), in `buf`.
pub fn reset_name(code: u32, buf: &mut [u8; 13]) -> &str {
    buf[..3].copy_from_slice(b"rtc");
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = code;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in 0..n {
        buf[3 + i] = digits[n - 1 - i];
    }
    core::str::from_utf8(&buf[..3 + n]).unwrap_or("rtc")
}

/// `v` as 8 lowercase hex digits in `out`.
pub fn hex_u32(v: u32, out: &mut [u8; 8]) -> &str {
    for (i, o) in out.iter_mut().enumerate() {
        *o = b"0123456789abcdef"[((v >> (28 - 4 * i)) & 0xF) as usize];
    }
    core::str::from_utf8(out).unwrap_or("-")
}

/// What one received line asks the kernel to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Do(Command),
    /// Answer `err reason=<token>`.
    Reject(&'static str),
}

/// The receive side: a line assembler and the parse, driven by a bounded burst of bytes per poll.
pub struct Rx {
    asm: LineAssembler,
}
impl Rx {
    pub const fn new() -> Self {
        Self { asm: LineAssembler::new() }
    }
    /// Take at most `burst` bytes from `next` (None = nothing waiting; stops there) and call `act` once per finished
    /// line or dropped line. A partial line stays buffered for the next poll, so the time spent per call is bounded.
    pub fn poll(
        &mut self,
        burst: usize,
        pid_max: u8,
        mut next: impl FnMut() -> Option<u8>,
        mut act: impl FnMut(Action),
    ) {
        for _ in 0..burst {
            let Some(b) = next() else { return };
            match self.asm.feed(b) {
                Feed::Pending => {}
                Feed::Error(e) => act(Action::Reject(e.reason())),
                Feed::Line(l) => act(match parse(l, pid_max) {
                    Ok(c) => Action::Do(c),
                    Err(e) => Action::Reject(e.reason()),
                }),
            }
        }
    }
}
impl Default for Rx {
    fn default() -> Self {
        Self::new()
    }
}

/// Does this boot put UART0 back on the 115200 console divider (#823)? Only a stage boot (a1 is the BootInfo page): a
/// system or watchdog reset keeps the divider the last run left, and the stage's console is 115200. A load-ram boot
/// (a1 is junk) keeps what the download path set: the bench reads the banner at that rate, and rewriting it to 115200
/// printed garbage from the first byte (#818 bench).
pub const fn reinit_uart0(a1: usize, handoff_addr: usize) -> bool {
    a1 == handoff_addr
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_stage_boot_resets_the_console_divider() {
        assert!(super::reinit_uart0(0x4FF0_0C00, 0x4FF0_0C00));
        assert!(!super::reinit_uart0(0x14, 0x4FF0_0C00)); // load-ram: the ROM leaves junk in a1
        assert!(!super::reinit_uart0(0, 0x4FF0_0C00));
    }
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::string::String;

    fn lines(bytes: &[u8]) -> std::vec::Vec<std::result::Result<String, LineError>> {
        let mut a = LineAssembler::<8>::new();
        let mut out = std::vec::Vec::new();
        for &b in bytes {
            match a.feed(b) {
                Feed::Pending => {}
                Feed::Line(l) => out.push(Ok(l.into())),
                Feed::Error(e) => out.push(Err(e)),
            }
        }
        out
    }

    #[test]
    fn lenient_lead_drops_leading_junk_only() {
        let run = |bytes: &[u8]| {
            let mut a = LineAssembler::<8>::new_lenient_lead();
            let mut out = std::vec::Vec::new();
            for &b in bytes {
                match a.feed(b) {
                    Feed::Pending => {}
                    Feed::Line(l) => out.push(Ok(std::string::String::from(l))),
                    Feed::Error(e) => out.push(Err(e)),
                }
            }
            out
        };
        assert_eq!(run(b"\xff\x00\x01mem\n"), [Ok("mem".into())]);
        assert_eq!(run(b"\r\n\x1bmem\r\nps\n"), [Ok("mem".into()), Ok("ps".into())]);
        assert_eq!(run(b"m\x01em\nps\n"), [Err(LineError::NonPrintable), Ok("ps".into())]);
        // the strict assembler still rejects the same first line
        assert_eq!(lines(b"\xffmem\n"), [Err(LineError::NonPrintable)]);
    }

    #[test]
    fn assembler_basics() {
        assert_eq!(lines(b"ps\n"), [Ok("ps".into())]);
        assert_eq!(lines(b"ps\r\nup\r\n"), [Ok("ps".into()), Ok("up".into())]);
        assert_eq!(lines(b"\n\r\n"), std::vec![]);
        assert_eq!(lines(b"psx\x08\x7f\x08\x08\x08up\n"), [Ok("up".into())]);
        assert_eq!(lines(b"\x08\x08ps\n"), [Ok("ps".into())]);
    }

    #[test]
    fn assembler_overflow_and_recovery() {
        assert_eq!(lines(b"12345678\n"), [Ok("12345678".into())]);
        assert_eq!(lines(b"123456789\nps\n"), [Err(LineError::Overflow), Ok("ps".into())]);
        // Backspace after overflow cannot rescue the line.
        assert_eq!(lines(b"123456789\x08\x08\nps\n"), [Err(LineError::Overflow), Ok("ps".into())]);
    }

    #[test]
    fn assembler_refuses_non_printable() {
        assert_eq!(lines(b"p\x01s\nps\n"), [Err(LineError::NonPrintable), Ok("ps".into())]);
        assert_eq!(lines(b"\tps\n"), [Err(LineError::NonPrintable)]);
        assert_eq!(lines(b"\xffps\n"), [Err(LineError::NonPrintable)]);
        // Non-printable first, then overflow: still one error.
        assert_eq!(lines(b"\x01123456789\n"), [Err(LineError::NonPrintable)]);
    }

    proptest! {
        #[test]
        fn assembler_never_panics_or_overflows(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
            let mut a = LineAssembler::<8>::new();
            for b in bytes {
                if let Feed::Line(l) = a.feed(b) {
                    prop_assert!(!l.is_empty() && l.len() <= 8);
                    prop_assert!(l.bytes().all(|c| (0x20..=0x7e).contains(&c)));
                }
            }
        }
        #[test]
        fn parse_never_panics(s in "\\PC{0,120}") {
            let _ = parse(&s, 64);
        }
    }

    #[test]
    fn parses_simple_commands() {
        for (n, c) in SIMPLE {
            assert_eq!(parse(n, 64), Ok(c));
            assert_eq!(parse(&std::format!("  {n}  "), 64), Ok(c));
            assert_eq!(parse(&std::format!("{n} x"), 64), Err(ParseError::ExtraArgs));
        }
        assert_eq!(parse("", 64), Err(ParseError::Empty));
        assert_eq!(parse("   ", 64), Err(ParseError::Empty));
        assert_eq!(parse("PS", 64), Err(ParseError::UnknownCommand));
        assert_eq!(parse("reboot", 64), Err(ParseError::UnknownCommand));
    }

    #[test]
    fn parses_run_and_kill() {
        assert_eq!(parse("run hello-1", 64).map(|c| matches!(c, Command::Run(a) if a.as_str() == "hello-1")), Ok(true));
        assert_eq!(parse("run", 64), Err(ParseError::MissingArg));
        assert_eq!(parse("run a b", 64), Err(ParseError::ExtraArgs));
        assert_eq!(parse("run Hello", 64), Err(ParseError::BadAppName));
        assert_eq!(parse("run ../x", 64), Err(ParseError::BadAppName));
        assert_eq!(parse("run 12345678901234567", 64), Err(ParseError::BadAppName));
        assert_eq!(parse("kill 7", 64), Ok(Command::Kill(7)));
        assert_eq!(parse("kill 64", 64), Ok(Command::Kill(64)));
        assert_eq!(parse("kill 65", 64), Err(ParseError::PidRange));
        assert_eq!(parse("kill 0", 64), Err(ParseError::PidRange));
        assert_eq!(parse("kill 256", 64), Err(ParseError::PidRange));
        assert_eq!(parse("kill 99999999", 64), Err(ParseError::BadPid));
        assert_eq!(parse("kill -1", 64), Err(ParseError::BadPid));
        assert_eq!(parse("kill x", 64), Err(ParseError::BadPid));
        assert_eq!(parse("kill", 64), Err(ParseError::MissingArg));
        assert_eq!(parse("kill 1 2", 64), Err(ParseError::ExtraArgs));
    }

    fn render_to(cmd: &Command, snap: &Snapshot) -> String {
        let mut s = String::new();
        render(cmd, snap, &mut s).unwrap();
        s
    }

    #[test]
    fn renders_every_command() {
        let pools = [
            PoolInfo { name: "kernel", total: 100, used: 40, peak: 50 },
            PoolInfo { name: "psram pool", total: 0, used: 0, peak: 0 },
        ];
        let procs =
            [ProcInfo { pid: 1, name: "a=b", state: ProcState::Running, cycles: 9_000_000_000, mem_used: 4096 }];
        let faults = [FaultRecord { pid: 1, cause: 5, pc: 0x4000_0010, tval: 0, cycle: 77 }];
        let snap = Snapshot {
            version: VersionInfo { kernel: "0.1.0", stage: "", build: "fw-abc" },
            boot: BootInfo { slot: 1, reset: "poweron", count: 3, degraded: None },
            uptime_ms: 1234,
            clock: ClockInfo { cpu_hz: 400_000_000, psram_hz: 120_000_000 },
            heat: [Seen { now_mc: 37_400, peak_mc: 52_100, rise_mc: 9_000 }, Seen::default()],
            pools: &pools,
            procs: &procs,
            ipc: IpcInfo { sent: 1, recv: 2, dropped: 3, syscalls: 4 },
            idle: [
                IdleStats { wakes: crate::ipi::Wakes { bell: 70, ..Default::default() }, ..Default::default() },
                IdleStats {
                    idle_kcycles: 2050,
                    wakes: crate::ipi::Wakes { tick: 6, bell: 64, other: 0, held: 1, run: 0, masked: true },
                    ticks: 6,
                },
            ],
            faults: &faults,
            wdt: WdtInfo { enabled: true, timeout_ms: 5000, feeds: 8, since_feed_ms: 12 },
            ecc: EccInfo { errors: 3, addr: 0xA8_0B4C, bit: 9 },
        };
        let t = |c| render_to(&c, &snap);
        assert_eq!(t(Command::Ver), "ver kernel=0.1.0 stage=- build=fw-abc\nok\n");
        assert_eq!(t(Command::Boot), "boot slot=1 reset=poweron count=3 apps=all degraded=-\nok\n");
        let safe = Snapshot { boot: BootInfo { degraded: Some("safe"), ..snap.boot }, ..snap };
        assert_eq!(render_to(&Command::Boot, &safe), "boot slot=1 reset=poweron count=3 apps=none degraded=safe\nok\n");
        assert_eq!(t(Command::Up), "up ms=1234\nok\n");
        assert_eq!(
            t(Command::Clk),
            "clk cpu_hz=400000000 psram_hz=120000000\nheat sensor=die mc=37400 peak_mc=52100 rise_mc=9000\nheat sensor=board mc=0 peak_mc=0 rise_mc=0\nok\n"
        );
        assert_eq!(
            t(Command::Mem),
            "mem pools=2 procs=1\necc errors=3 addr=0x00a80b4c bit=9\npool name=kernel total=100 used=40 peak=50\npool name=psram_pool total=0 used=0 peak=0\nmemproc pid=1 name=a_b used=4096\nok\n"
        );
        assert_eq!(t(Command::Ps), "ps count=1\nproc pid=1 name=a_b state=run cycles=9000000000\nok\n");
        assert_eq!(
            t(Command::Ipc),
            "ipc sent=1 recv=2 dropped=3 syscalls=4\nidle core=0 kcycles=0 tick=0 bell=70 other=0 held=0 masked=0\n\
             idle core=1 kcycles=2050 tick=6 bell=64 other=0 held=1 masked=1\nok\n"
        );
        assert_eq!(
            t(Command::Faults),
            "faults count=1\nfault idx=0 pid=1 cause=0x00000005 pc=0x40000010 tval=0x00000000 cycle=77\nok\n"
        );
        assert_eq!(t(Command::Wdt), "wdt enabled=1 timeout_ms=5000 feeds=8 since_feed_ms=12\nok\n");
        assert_eq!(t(Command::Help), "help cmds=ver,boot,up,clk,mem,ps,ipc,faults,wdt,run,kill,help\nok\n");
        assert_eq!(t(parse("run demo", 64).unwrap()), "run app=demo state=requested\nok\n");
        assert_eq!(t(Command::Kill(3)), "kill pid=3 state=requested\nok\n");
    }

    #[test]
    fn every_simple_command_is_in_help() {
        let help: std::vec::Vec<&str> = HELP.split(',').collect();
        for (n, _) in SIMPLE {
            assert!(help.contains(&n), "{n}");
        }
        assert!(help.contains(&"run") && help.contains(&"kill"));
        assert_eq!(help.len(), SIMPLE.len() + 2);
    }

    /// Fails exactly one write (the `fail_at`th), accepts the rest.
    struct Flaky {
        out: String,
        n: usize,
        fail_at: usize,
    }
    impl Write for Flaky {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.n += 1;
            if self.n == self.fail_at {
                return Err(fmt::Error);
            }
            self.out.push_str(s);
            Ok(())
        }
    }

    fn empty_snap() -> Snapshot<'static> {
        Snapshot {
            version: VersionInfo { kernel: "k", stage: "s", build: "b" },
            boot: BootInfo { slot: 0, reset: "r", count: 0, degraded: None },
            uptime_ms: 0,
            clock: ClockInfo { cpu_hz: 0, psram_hz: 0 },
            heat: Default::default(),
            pools: &[],
            procs: &[],
            ipc: IpcInfo::default(),
            idle: Default::default(),
            faults: &[],
            wdt: WdtInfo { enabled: false, timeout_ms: 0, feeds: 0, since_feed_ms: 0 },
            ecc: EccInfo::default(),
        }
    }

    #[test]
    fn sink_failure_ends_with_truncated_error() {
        let snap = empty_snap();
        let mut w = Flaky { out: String::new(), n: 0, fail_at: usize::MAX };
        render_or_truncated(&Command::Ps, &snap, &mut w).unwrap();
        assert_eq!(w.out, "ps count=0\nok\n");
        // Fail the first write of `ps`: the reply must still end with the truncation terminator, and never with `ok`.
        let mut w = Flaky { out: String::new(), n: 0, fail_at: 1 };
        render_or_truncated(&Command::Ps, &snap, &mut w).unwrap();
        assert!(w.out.ends_with("err reason=output_truncated\n") && !w.out.contains("ok\n"));
    }

    proptest! {
        #[test]
        fn text_fields_keep_the_grammar(name in "\\PC{0,12}", reset in any::<std::vec::Vec<u8>>(), build in "[\\x00-\\x7f]{0,12}") {
            let reset = String::from_utf8_lossy(&reset).into_owned();
            let pools = [PoolInfo { name: &name, total: 1, used: 2, peak: 3 }];
            let procs = [ProcInfo { pid: 1, name: &name, state: ProcState::Ready, cycles: 1, mem_used: 2 }];
            let mut snap = empty_snap();
            snap.version.build = &build;
            snap.boot.reset = &reset;
            snap.pools = &pools;
            snap.procs = &procs;
            let cases = [(Command::Ver, 1usize), (Command::Boot, 1), (Command::Mem, 4), (Command::Ps, 2)];
            for (cmd, n) in cases {
                let out = render_to(&cmd, &snap);
                let lines: std::vec::Vec<&str> = out.split_terminator('\n').collect();
                prop_assert_eq!(lines.len(), n + 1);
                prop_assert_eq!(*lines.last().unwrap(), "ok");
                for l in &lines[..n] {
                    let mut f = l.split(' ');
                    let tag = f.next().unwrap();
                    prop_assert!(!tag.is_empty() && !tag.contains('='));
                    for kv in f {
                        let (k, v) = kv.split_once('=').expect("k=v");
                        prop_assert!(!k.is_empty() && !v.is_empty() && !v.contains('='));
                        prop_assert!(v.bytes().all(|c| c.is_ascii_graphic()));
                    }
                }
            }
        }
    }

    #[test]
    fn renders_errors_and_empty_lists() {
        let mut s = String::new();
        render_error(&mut s, ParseError::PidRange.reason()).unwrap();
        render_error(&mut s, "a b").unwrap();
        render_error(&mut s, NO_COLD_CODE).unwrap();
        assert_eq!(s, "err reason=pid_range\nerr reason=a_b\nerr reason=no_cold_code\n");
        assert_eq!(LineError::Overflow.reason(), "line_too_long");
        assert_eq!(LineError::NonPrintable.reason(), "bad_byte");
    }

    #[test]
    fn reset_name_and_hex_are_exact() {
        let mut b = [0u8; 13];
        assert_eq!(reset_name(0, &mut b), "rtc0");
        assert_eq!(reset_name(15, &mut b), "rtc15");
        assert_eq!(reset_name(u32::MAX, &mut b), "rtc4294967295");
        let mut h = [0u8; 8];
        assert_eq!(hex_u32(0, &mut h), "00000000");
        assert_eq!(hex_u32(0xDEAD_BEEF, &mut h), "deadbeef");
    }

    fn run_rx(rx: &mut Rx, bytes: &[u8], burst: usize) -> (usize, std::vec::Vec<Action>) {
        let mut it = bytes.iter().copied();
        let mut out = std::vec::Vec::new();
        let mut taken = 0;
        rx.poll(
            burst,
            4,
            || {
                let b = it.next();
                taken += b.is_some() as usize;
                b
            },
            |a| out.push(a),
        );
        (taken, out)
    }

    #[test]
    fn rx_burst_is_bounded_and_resumes() {
        let mut rx = Rx::new();
        let input = b"up\nver\n";
        // Three bytes per poll: "up\n" completes in poll 1, "ver\n" needs polls 2 and 3.
        let mut seen = std::vec::Vec::new();
        let mut rest: &[u8] = input;
        while !rest.is_empty() {
            let (n, a) = run_rx(&mut rx, rest, 3);
            assert!(n <= 3);
            seen.extend(a);
            rest = &rest[n..];
        }
        assert_eq!(seen, [Action::Do(Command::Up), Action::Do(Command::Ver)]);
    }

    #[test]
    fn rx_more_than_64_bytes_across_polls() {
        let mut rx = Rx::new();
        let input: std::vec::Vec<u8> = b"up\n".iter().cycle().take(3 * 40).copied().collect();
        let mut rest: &[u8] = &input;
        let mut n_up = 0;
        while !rest.is_empty() {
            let (n, a) = run_rx(&mut rx, rest, 64);
            assert!(n <= 64);
            n_up += a.iter().filter(|x| **x == Action::Do(Command::Up)).count();
            rest = &rest[n..];
        }
        assert_eq!(n_up, 40);
    }

    #[test]
    fn rx_partial_crlf_overlong_and_bad() {
        let mut rx = Rx::new();
        assert_eq!(run_rx(&mut rx, b"cl", 64).1, []);
        assert_eq!(run_rx(&mut rx, b"k\r\n", 64).1, [Action::Do(Command::Clk)]);
        let long = [b'a'; LINE_MAX + 5];
        let mut v = long.to_vec();
        v.extend_from_slice(b"\nhelp\r\n");
        assert_eq!(run_rx(&mut rx, &v, 1000).1, [Action::Reject("line_too_long"), Action::Do(Command::Help)]);
        assert_eq!(
            run_rx(&mut rx, b"nope\nup x\n\x01\nkill 9\n", 64).1,
            [
                Action::Reject("unknown_command"),
                Action::Reject("extra_args"),
                Action::Reject("bad_byte"),
                Action::Reject("pid_range"),
            ]
        );
    }
}
