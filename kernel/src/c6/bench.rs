//! The c6 dev commands' console and state (#720, feature `c6-dev`): UART0 lines starting with `c6 ` are parsed,
//! refused or run here (`lichen_kcore::c6bench`); every other line goes to the #660 console (`diag::line`). Core 0's
//! serve loop calls `console_poll` (through `diag::poll`) and `poll` once per pass; neither waits.
//!
//! - `c6 write c6img` first checks the bundle in the P4's `c6img` partition (header, then each part's CRC-32 and MD5
//!   against the manifest, a piece per pass) and only then enters the C6's ROM. The bundle reaches that partition with
//!   the bench's verified `write-region --force-data`; nothing here receives bulk data over the console.
//! - After every ROM session the C6 is reset to boot its own flash (`c6::reset_pulse`, never the level-only release),
//!   UART1 goes back to 115200 and the C6's boot log is copied to the console for `LOG_MS` as `c6log` lines: the proof
//!   it booted while the screen may be dark. The job's record and terminator follow that window. A C6 whose write did
//!   not verify is written again in the same command (`c6retry`, at most `WRITE_TRIES` tries in all, the retries at
//!   115200); after the last it is never released (it stays in its ROM loader; `c6 status` says `c6=dirty`) until a
//!   write verifies or the P4 resets (`c6` module doc).
//! - `c6 log <s>` copies the C6's UART for `s` seconds (at most `c6bench::LOG_MAX_S`) without touching the C6, then
//!   ends with `c6log end`, the `c6status` record and `ok` (a bench c6 reply needs a record): a boot that takes longer
//!   than `LOG_MS` (a crash loop, #735) stays visible.
use super::jobs::{Kind, RomJob, Step};
use super::link::{Link, BASE_BAUD};
use super::sdio;
use crate::global::Global;
use crate::platform::{self, hw};
use crate::timebase::now_us;
use crate::{kreply, kreplyln};
use boot_core::c6img::{self, Bundle};
use boot_core::flash::FlashRead;
// the c6-dev bench route writes and installs slot A's C6 partition, the old single c6img (#734 split it per slot)
use boot_core::layout::C6IMG_A as C6IMG;
use boot_core::md5::Md5;
use core::mem::MaybeUninit;
use lichen_kcore::c6bench::{self as cb, C6Cmd, C6State, EndAction, State};
use lichen_kcore::c6rom::{crc32, FLAG_SECURE_BOOT, FLAG_SECURE_DOWNLOAD};
use lichen_kcore::console::{Feed, LineAssembler};

/// UART0 bytes taken per pass.
const RX_BURST: usize = 64;
/// How long the C6's boot log is copied after a release.
const LOG_MS: u64 = 3_000;
/// The longest `c6log` text per line; a longer C6 line is cut into several.
const LOG_LINE: usize = 120;
/// A progress record at most this often while a job runs.
const PROG_US: u64 = 1_000_000;
/// Bytes of the `c6img` partition checked per pass (64 B SPI transactions).
const CHECK_PER_PASS: u32 = 0x4000;

/// Work outside the ROM, a bounded piece per pass. One at a time, in the static: no box.
#[allow(clippy::large_enum_variant)]
enum Work {
    Idle,
    /// The bundle in the `c6img` partition: the header, then each part's CRC-32 and MD5; then the write.
    Check(Check),
    /// `c6 sdio`: the C6 was reset; the card init runs at this time.
    Sdio(u64),
}

struct Check {
    bundle: Option<Bundle>,
    part: usize,
    pos: u32,
    crc: u32,
    md5: Md5,
}

/// What a finished job reports once the c6log window is over.
enum Final {
    Rom(Kind, Result<(), &'static str>),
    Sdio(Result<(), &'static str>),
    /// `c6 log`: the window ended.
    Log,
}

struct LogCopy {
    until: Option<u64>,
    line: [u8; LOG_LINE],
    n: usize,
    dropped: u32,
}

struct Bench {
    rx: LineAssembler,
    link: Link,
    job: Option<RomJob>,
    work: Work,
    fin: Option<Final>,
    bundle: Option<Bundle>,
    st: State,
    log: LogCopy,
    dark_ms: u32,
    last_prog: u64,
    /// The finished job's record, printed after the c6log window.
    rec: Option<RomJob>,
    /// Which try of the current `c6 write c6img` runs (`c6bench::retry_write`).
    write_tries: u8,
}

/// Uninitialised until the first pass, so the state lives in .bss, not in the loaded image (the load window).
static BENCH: Global<MaybeUninit<Bench>> = Global::new(MaybeUninit::uninit());
static READY: Global<bool> = Global::new(false);
/// The c6img header while `step_check` reads it.
static HDR: Global<[u8; c6img::HEADER_LEN]> = Global::new([0; c6img::HEADER_LEN]);

impl Bench {
    fn new() -> Bench {
        Bench {
            rx: LineAssembler::new(),
            link: Link::new(),
            job: None,
            work: Work::Idle,
            fin: None,
            bundle: None,
            st: State::new(),
            log: LogCopy { until: None, line: [0; LOG_LINE], n: 0, dropped: 0 },
            dark_ms: 0,
            last_prog: 0,
            rec: None,
            write_tries: 0,
        }
    }
}

/// Core 0's serve loop only, outside any trap; no caller keeps the reference across a call into this file.
fn bench() -> &'static mut Bench {
    // SAFETY: one thread of control (above); each borrow ends before the next `bench()`. READY says BENCH holds a
    // value: it is set once, here, right after the write and before the first reference to the value.
    unsafe {
        let b = BENCH.get();
        if !*READY.get() {
            b.write(Bench::new());
            *READY.get() = true;
        }
        b.assume_init_mut()
    }
}

/// UART0 for this pass: c6 lines here, the rest to the #660 console.
pub fn console_poll() {
    let b = bench();
    for _ in 0..RX_BURST {
        let Some(c) = hw::uart::get_byte() else { return };
        let mut line = [0u8; lichen_kcore::console::LINE_MAX];
        let n = match b.rx.feed(c) {
            Feed::Pending => continue,
            Feed::Error(e) => {
                crate::diag::line(Err(e.reason()));
                continue;
            }
            Feed::Line(l) if cb::is_c6(l) => {
                line[..l.len()].copy_from_slice(l.as_bytes());
                l.len()
            }
            Feed::Line(l) => {
                crate::diag::line(Ok(l));
                continue;
            }
        };
        b.command(core::str::from_utf8(&line[..n]).unwrap_or(""));
    }
}

/// One pass of the dev commands' work: the ROM job, the bounded work, the boot-log copy, the report, progress.
pub fn poll() {
    let b = bench();
    b.step_job();
    b.step_work();
    b.log.poll();
    if b.log.until.is_none() {
        if let Some(f) = b.fin.take() {
            b.report(f);
        }
    }
    b.progress();
}

fn reply_err(reason: &str) {
    kreplyln!("err reason={reason}");
}

impl Bench {
    fn busy(&self) -> bool {
        self.job.is_some() || !matches!(self.work, Work::Idle) || self.fin.is_some()
    }

    fn command(&mut self, line: &str) {
        let cmd = match cb::parse(line) {
            Ok(c) => c,
            Err(e) => return reply_err(e.reason()),
        };
        self.st.busy = self.busy();
        if let Err(r) = cb::check(&cmd, &self.st) {
            return reply_err(r);
        }
        let r = match cmd {
            C6Cmd::Info => {
                self.start_rom(Kind::Info, None);
                Ok(())
            }
            C6Cmd::WriteC6img => {
                self.bundle = None;
                self.work = Work::Check(Check { bundle: None, part: 0, pos: 0, crc: 0, md5: Md5::new() });
                Ok(())
            }
            C6Cmd::Sdio => sdio::start().map(|_| {
                // the C6 was reset into its own flash
                self.st.c6 = C6State::Running;
                self.work = Work::Sdio(now_us() + sdio::BOOT_WAIT_US);
            }),
            C6Cmd::Log(s) => {
                // UART1 as a job leaves it (115200, FIFOs emptied); the C6 is not touched
                if Link::uart(BASE_BAUD) {
                    self.log.start_ms(u64::from(s) * 1000);
                    self.fin = Some(Final::Log);
                    kreplyln!("c6log window_s={s}");
                    Ok(())
                } else {
                    Err("uart")
                }
            }
            C6Cmd::Rom => {
                // Held in ROM with no job and no release, so a P4 reset finds the C6 where a bench step leaves it. `c6 status` is not
                // told (bytes: the c6-dev image is at the load-ram bound, #818).
                hw::c6::enter_rom();
                self.st.c6 = C6State::Rom;
                kreply!("c6rom r=1\nok\n");
                Ok(())
            }
            C6Cmd::Reset => {
                kreply!("c6reset r=1\nok\n");
                platform::flush();
                hw::rwdt::system_reset()
            }
            C6Cmd::Status => {
                self.status();
                Ok(())
            }
        };
        if let Err(e) = r {
            reply_err(e);
        }
    }

    // ---- ROM jobs ----

    /// Start a ROM job; its reply comes when it ends, also when the start itself fails (`c6fail ... held=rom`).
    /// `dark_start` is a retry's first try's.
    fn start_rom(&mut self, kind: Kind, dark_start: Option<u64>) {
        kreplyln!("c6prog op={} phase=enter", kind.name());
        platform::flush();
        // The start resets the C6 into its ROM loader first thing, so from here it is held, also when the start fails
        // after that (rev-720 L2): `c6 status` and the failure's record say so.
        if self.st.c6 != C6State::Dirty {
            self.st.c6 = C6State::Rom;
        }
        let baud = if kind == Kind::Write { cb::write_baud(self.write_tries) } else { None };
        match RomJob::start(kind, &mut self.link, baud, dark_start) {
            Ok(job) => {
                self.job = Some(job);
                self.last_prog = now_us();
            }
            Err(e) => self.fin = Some(Final::Rom(kind, Err(e))),
        }
    }

    fn step_job(&mut self) {
        let Some(job) = self.job.as_mut() else { return };
        let r = match job.poll(&mut self.link, self.bundle.as_ref()) {
            Step::Run => return,
            Step::Done => Ok(()),
            Step::Fail(e) => Err(e),
        };
        let Some(job) = self.job.take() else { return };
        self.end_rom(job, r);
    }

    /// A ROM job ended: release, hold or write again, as `c6bench::end_rom` decides (a C6 left dirty by a write is
    /// never released onto that flash; a dirty write is retried up to `WRITE_TRIES` times, the retries at 115200).
    fn end_rom(&mut self, job: RomJob, r: Result<(), &'static str>) {
        self.dark_ms = ((now_us() - job.dark_start) / 1000) as u32;
        let writes = job.kind == Kind::Write;
        let (after, action) = cb::end_rom(self.st.c6, writes, r.is_ok(), job.dirty, self.write_tries);
        self.st.c6 = after;
        match action {
            EndAction::Retry => {
                // the C6 holds a half-written flash: write the (checked) bundle again in this same command
                self.write_tries += 1;
                let why = r.err().unwrap_or("-");
                kreplyln!("c6retry op=write try={} reason={why} phase={}", self.write_tries, job.phase_name());
                self.start_rom(Kind::Write, Some(job.dark_start));
                return;
            }
            EndAction::Release => {
                // UART1 at the boot log's rate before EN rises, so the ROM's first line is not lost to the old rate
                let _ = Link::uart(BASE_BAUD);
                hw::c6::reset_pulse();
                self.log.start();
            }
            EndAction::Hold => {}
        }
        self.fin = Some(Final::Rom(job.kind, r));
        self.rec = Some(job);
    }

    // ---- bounded work ----

    fn step_work(&mut self) {
        if let Work::Sdio(at) = self.work {
            if now_us() >= at {
                self.work = Work::Idle;
                self.fin = Some(Final::Sdio(sdio::finish()));
            }
            return;
        }
        let r = match &mut self.work {
            Work::Check(c) => step_check(c),
            _ => return,
        };
        match r {
            Ok(false) => {}
            Ok(true) => {
                // the bundle passed every check: take it and write it
                let Work::Check(c) = core::mem::replace(&mut self.work, Work::Idle) else { return };
                self.bundle = c.bundle;
                self.write_tries = 1;
                self.start_rom(Kind::Write, None);
            }
            Err(r) => {
                self.work = Work::Idle;
                self.fin = Some(Final::Rom(Kind::Write, Err(r)));
            }
        }
    }

    // ---- status and reports ----

    fn status(&self) {
        let job = self.job.as_ref();
        kreplyln!(
            "c6status busy={} job={} phase={} c6={} dark_ms={} log_dropped={}",
            self.busy() as u8,
            job.map_or("-", |j| j.kind.name()),
            job.map_or("-", |j| j.phase_name()),
            self.st.c6.name(),
            self.dark_ms,
            self.log.dropped
        );
        kreplyln!("ok");
    }

    fn progress(&mut self) {
        let now = now_us();
        let Some(j) = self.job.as_ref() else { return };
        if now - self.last_prog < PROG_US {
            return;
        }
        self.last_prog = now;
        kreplyln!(
            "c6prog op={} phase={} done={} total={} dark_ms={}",
            j.kind.name(),
            j.phase_name(),
            j.done,
            j.total,
            (now - j.dark_start) / 1000
        );
    }

    fn report(&mut self, f: Final) {
        let (kind, r) = match f {
            Final::Sdio(r) => return r.map_or_else(reply_err, |_| kreplyln!("ok")),
            // the bench tool's c6 reply needs a record before `ok` (lichen-bench C6_END): the status record ends it
            Final::Log => {
                kreplyln!("c6log end dropped={}", self.log.dropped);
                return self.status();
            }
            Final::Rom(k, r) => (k, r),
        };
        // held: the C6 sits in its ROM loader (a dirty flash, or a job whose start failed after the reset into ROM)
        let held = if self.st.c6 == C6State::Running { "" } else { " held=rom" };
        let rec = self.rec.take();
        match (rec, r) {
            (Some(j), Err(e)) => {
                kreplyln!("c6fail op={} phase={} dark_ms={}{held}", kind.name(), j.phase_name(), self.dark_ms);
                return reply_err(e);
            }
            // the start failed (the C6 is held) or the bundle check refused it (the C6 untouched)
            (None, Err(e)) if !held.is_empty() => {
                kreplyln!("c6fail op={} phase=enter dark_ms=0{held}", kind.name());
                return reply_err(e);
            }
            (None, Err(e)) => return reply_err(e),
            (Some(j), Ok(())) if kind == Kind::Info => self.report_info(&j),
            (Some(j), Ok(())) => {
                let label = self.bundle.as_ref().map_or(&b"-"[..], |b| b.label());
                kreplyln!(
                    "c6write parts={} baud={} label={} dark_ms={}",
                    j.written,
                    j.baud,
                    core::str::from_utf8(label).unwrap_or("-"),
                    self.dark_ms
                );
            }
            (None, Ok(())) => {}
        }
        kreplyln!("ok");
    }

    fn report_info(&self, j: &RomJob) {
        let c = &j.chip;
        kreplyln!(
            "c6info chip={} flags={:#x} crypt={} secure_boot={} flash_crypt={} secure_download={} api={} magic={:#x} dark_ms={}",
            c.chip_id,
            c.flags,
            c.crypt_cnt,
            (c.flags & FLAG_SECURE_BOOT != 0) as u8,
            c.crypt_cnt.count_ones() % 2,
            (c.flags & FLAG_SECURE_DOWNLOAD != 0) as u8,
            c.api_version,
            c.magic,
            self.dark_ms
        );
        kreplyln!(
            "c6read head={} rom_md5_4k={} p4_md5_4k={} match={}",
            Hex(&j.magic),
            Hex(&j.rom_md5),
            Hex(&j.p4_md5),
            (j.rom_md5 == j.p4_md5) as u8
        );
    }
}

/// One piece of the bundle check: Ok(true) once the header and every part passed, Ok(false) to go on next pass.
fn step_check(c: &mut Check) -> Result<bool, &'static str> {
    let mut f = hw::flash::SpiFlash::take().ok_or("flash_busy")?;
    let Some(b) = c.bundle else {
        // the header: every field rule and its CRC-32 (the SHA-256s are the bench's, before the partition write)
        // SAFETY: core 0's serve loop only, outside any trap; the reference ends with this block (rev-720 L3: the 4 KB
        // header lives in .bss, off core 0's stack).
        let hdr = unsafe { HDR.get() };
        f.read(C6IMG.offset, hdr).map_err(|_| "flash_read")?;
        c.bundle = Some(c6img::parse(hdr, C6IMG.size).map_err(|_| "bad_bundle")?);
        return Ok(false);
    };
    let Some(p) = b.parts().get(c.part).copied() else { return Ok(true) };
    let end = (c.pos + CHECK_PER_PASS).min(p.len);
    let mut buf = [0u8; 1024];
    while c.pos < end {
        let n = (end - c.pos).min(buf.len() as u32) as usize;
        f.read(C6IMG.offset + p.data_offset + c.pos, &mut buf[..n]).map_err(|_| "flash_read")?;
        c.crc = crc32(c.crc, &buf[..n]);
        c.md5.update(&buf[..n]);
        c.pos += n as u32;
    }
    if c.pos < p.len {
        return Ok(false);
    }
    // the kernel's check of the manifest: the CRC-32 the ROM path re-checks, and the MD5 the ROM reports after the write
    let md5 = core::mem::replace(&mut c.md5, Md5::new()).finalize();
    if c.crc != p.crc32 {
        return Err("part_crc");
    }
    if md5 != p.md5 {
        return Err("part_md5");
    }
    (c.part, c.pos, c.crc) = (c.part + 1, 0, 0);
    Ok(false)
}

struct Hex<'a>(&'a [u8]);
impl core::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl LogCopy {
    fn start(&mut self) {
        self.start_ms(LOG_MS);
    }

    fn start_ms(&mut self, ms: u64) {
        (self.until, self.n) = (Some(now_us() + ms * 1000), 0);
    }

    /// Copy the C6's UART output into `c6log` lines until the window ends (printable ASCII only, others as `.`).
    fn poll(&mut self) {
        let Some(until) = self.until else { return };
        for _ in 0..256 {
            let Some(c) = hw::uart::u1::get_byte() else { break };
            match c {
                b'\r' => {}
                b'\n' => self.flush(),
                _ => {
                    self.line[self.n] = if (0x20..0x7f).contains(&c) { c } else { b'.' };
                    self.n += 1;
                    if self.n == LOG_LINE {
                        self.flush();
                    }
                }
            }
        }
        if now_us() >= until {
            self.flush();
            self.until = None;
        }
    }

    fn flush(&mut self) {
        if self.n == 0 {
            return;
        }
        if platform::console_free() < self.n + 16 {
            self.dropped += 1;
        } else {
            kreplyln!("c6log {}", core::str::from_utf8(&self.line[..self.n]).unwrap_or(""));
        }
        self.n = 0;
    }
}
