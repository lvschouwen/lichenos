//! The P4 end of the C6 link over SDIO (#794, feature `c6-link-bench`: a dev kernel image, `kernel-c6-link-bench.bin`,
//! never the prod image; check.sh keeps its symbols and texts out of every other image until #793 frees prod and
//! c6-dev space). The session is `lichen_link_host::Session` (host-tested against the C6's engine); this file is the
//! glue on core 0: the bus (`Wire`) over the SDMMC host and `sdio::essl`, the card init after every C6 reset, the
//! console and the per-pass poll. It waits for nothing: each pass is one bounded bus step of the session.
//!
//! Console (UART0, one reply line each): `c6link start` (claim slot 1, reset the C6; the session then runs by itself),
//! `c6link status`, `c6link echo <text>`, `c6link diag <kind> [text]` (any kind byte, the device counts the ones it
//! refuses), `c6link bl set <display %> <keyboard %>` / `c6link bl get`, `c6link burst <n>`, `c6link reset` (reset the
//! C6 mid-session). Events print as `c6link ev=...` lines.
//!
//! Dev-image limit (as `c6-dev`, rev-720 L1): `sdio::init` after a C6 reset runs in one pass, bounded by its own retry
//! constants (a slave that answers CMD5 but never reports ready costs up to about 2.2 s); the glue waits `BOOT_WAIT_US`
//! after every bus failure before it tries, so a rebooting C6 is not probed while it is still starting.
use super::sdio as c6sdio;
use crate::global::Global;
use crate::kreplyln;
use crate::platform::hw::{self, sdio, sdmmc};
use crate::timebase::now_us;
use core::mem::MaybeUninit;
use lichen_kcore::console::{Feed, LineAssembler, LINE_MAX};
use lichen_link_host::session::{DownWhy, HostEvent, Phase, Session};
use lichen_link_host::{Wire, BL_GET, BL_SET, DIAG_ECHO};
use lichen_platform_esp32p4::dma::KernelBuf;

#[cfg(feature = "c6-dev")]
compile_error!("c6-link-bench and c6-dev both read UART0: build them as separate images");

const RX_BURST: usize = 64;
/// The pause after a failed bus step or card init before the next try (the C6's firmware needs ~700 ms to come up).
const RETRY_US: u64 = c6sdio::BOOT_WAIT_US;
/// Consecutive failures double the pause up to `RETRY_US << BACKOFF_MAX` (11 s), so a dead C6 is not re-enumerated (up
/// to 2.2 s blocking each time) every 700 ms.
const BACKOFF_MAX: u8 = 4;
/// The longest burst the console takes (the session caps it too).
const BURST_CAP: u16 = 1000;
/// A packet buffer: the longest frame, whole DMA lines.
const PKT_LEN: usize = 1536;
const SCRATCH_LEN: usize = 64;
const _: () = assert!(PKT_LEN.is_multiple_of(64) && PKT_LEN >= lichen_link::MAX_FRAME);

#[repr(C, align(64))]
struct Aligned<const N: usize>([u8; N]);

static PKT: Global<Aligned<PKT_LEN>> = Global::new(Aligned([0; PKT_LEN]));
static SCRATCH: Global<Aligned<SCRATCH_LEN>> = Global::new(Aligned([0; SCRATCH_LEN]));
/// In bss, written by `start`: a `Session` with its buffers is 5 KB, and initialised statics are image bytes (`.data`),
/// which the load-ram bound (0x4FF38FC0, #800) counts; the zeroed bss is not.
static SESSION: Global<MaybeUninit<Session>> = Global::new(MaybeUninit::uninit());
const BUILD_ID: u32 = 0x6C6C_0794;
static BUS: Global<BusState> =
    Global::new(BusState { running: false, inited: false, card_ok: false, retry_at: 0, fails: 0, last_token: 0 });
/// The pass-through packet buffer and the register scratch line, validated by the DMA map at `start`.
static BUFS: Global<Option<(KernelBuf, KernelBuf)>> = Global::new(None);
static RX: Global<LineAssembler> = Global::new(LineAssembler::new());

struct BusState {
    running: bool,
    /// `SESSION` holds a session (set by `start`).
    inited: bool,
    /// The card is initialised (CMD5 ... selected); false after any bus failure, so a reset C6 is enumerated again.
    card_ok: bool,
    /// No card init and no bus step before this time (us).
    retry_at: u64,
    /// Consecutive failed bus steps or card inits (the exponent of the pause), 0 once the card answers again.
    fails: u8,
    /// The last TOKEN_RDATA word as read (raw, all 32 bits; 0 before the first), for `ev=down` (#794). Zero-initialised
    /// like the rest, so `BUS` stays in .bss (outside the load-ram bound).
    last_token: u32,
}

/// The `Wire` over the SDMMC host. Borrowed for one pass.
struct Essl<'a> {
    h: &'a mut sdmmc::Host<sdmmc::Mmio>,
    st: &'a mut BusState,
    pkt: &'a KernelBuf,
    scratch: &'a KernelBuf,
}

impl Essl<'_> {
    /// A bus step failed: the card state is gone (a C6 reset, or a dead bus), enumerate it again after the pause.
    fn lost(&mut self) {
        self.st.card_ok = false;
        self.st.retry_at = now_us().saturating_add(RETRY_US << self.st.fails.min(BACKOFF_MAX));
        self.st.fails = self.st.fails.saturating_add(1);
    }

    fn ok<T>(&mut self, r: Result<T, sdio::Error>) -> Result<T, ()> {
        r.map_err(|_| self.lost())
    }
}

impl Wire for Essl<'_> {
    type Err = ();

    fn io_ready(&mut self) -> Result<bool, ()> {
        if !self.st.card_ok {
            if now_us() < self.st.retry_at {
                return Ok(false);
            }
            let r = c6sdio::init_quiet(self.h);
            if r.is_err() {
                self.lost();
                return Ok(false);
            }
            self.st.card_ok = true;
        }
        let r = sdio::read_byte(self.h, 0, sdio::CCCR_FN_READY);
        let ready = self.ok(r).map(|v| v & 2 != 0)?;
        if ready {
            self.st.fails = 0;
        }
        Ok(ready)
    }

    fn read_conf(&mut self, pos: u32) -> Result<u8, ()> {
        let r = sdio::essl::Link::read_conf(self.h, pos);
        self.ok(r)
    }

    fn send_slave_intr(&mut self, mask: u8) -> Result<(), ()> {
        let r = sdio::essl::Link::send_slave_intr(self.h, mask);
        self.ok(r)
    }

    fn read_token(&mut self) -> Result<u32, ()> {
        let r = sdio::essl::Link::read_reg(self.h, self.scratch, sdio::essl::TOKEN_RDATA);
        let word = self.ok(r)?;
        self.st.last_token = word;
        Ok(sdio::essl::token(word))
    }

    fn read_pkt_len(&mut self) -> Result<u32, ()> {
        let r = sdio::essl::Link::read_reg(self.h, self.scratch, sdio::essl::PKT_LEN);
        self.ok(r).map(sdio::essl::pkt_len)
    }

    fn write_packet(&mut self, frame: &[u8]) -> Result<(), ()> {
        let r = sdio::essl::fill(self.h, self.pkt, frame)
            .and_then(|()| sdio::essl::packet(self.h, true, self.pkt, frame.len() as u32));
        self.ok(r)
    }

    fn read_packet(&mut self, out: &mut [u8]) -> Result<(), ()> {
        let r = sdio::essl::packet(self.h, false, self.pkt, out.len() as u32)
            .and_then(|()| sdio::essl::drain(self.h, self.pkt, out));
        self.ok(r)
    }
}

/// UART0 for this pass: `c6link` lines here, the rest to the #660 console. Core 0's serve loop only.
pub fn console_poll() {
    // SAFETY: core 0's serve loop is the only caller and the reference ends with this call.
    let rx = unsafe { RX.get() };
    for _ in 0..RX_BURST {
        let Some(c) = hw::uart::get_byte() else { return };
        let mut line = [0u8; LINE_MAX];
        let n = match rx.feed(c) {
            Feed::Pending => continue,
            Feed::Error(e) => {
                crate::diag::line(Err(e.reason()));
                continue;
            }
            Feed::Line(l) if l.starts_with("c6link ") || l == "c6link" => {
                line[..l.len()].copy_from_slice(l.as_bytes());
                l.len()
            }
            Feed::Line(l) => {
                crate::diag::line(Ok(l));
                continue;
            }
        };
        command(core::str::from_utf8(&line[..n]).unwrap_or(""));
    }
}

/// The session, once `start` made it.
fn session(st: &BusState) -> Option<&'static mut Session> {
    // SAFETY: written once by `start` (core 0's serve loop) before `inited` is set; every user is core 0's serve loop and
    // none keeps the reference past its call.
    st.inited.then(|| unsafe { SESSION.get().assume_init_mut() })
}

/// Once per serve pass: one step of the session, then its events.
pub fn poll() {
    // SAFETY: core 0's serve loop only (as `console_poll`); the references end with this call.
    let (st, bufs) = unsafe { (BUS.get(), BUFS.get()) };
    let Some(sess) = session(st) else { return };
    if !st.running {
        return;
    }
    let (Some(h), Some((pkt, scratch))) = (c6sdio::host(), bufs.as_ref().map(|b| (&b.0, &b.1))) else {
        return;
    };
    let now = now_us();
    let entropy = (now as u32).wrapping_mul(2_654_435_761).rotate_left(11) ^ (now >> 7) as u32;
    let mut w = Essl { h, st, pkt, scratch };
    sess.poll(&mut w, (now / 1000) as u32, entropy);
    while let Some(e) = sess.pop_event() {
        print_event(&e, sess, &mut w);
    }
}

/// The slave registers the #794 hello_timeout rows decide on, each read by one 4-byte CMD53 (the IDMAC path HELLO
/// takes, never exercised on the badge before #794): the boot generation (CONF_W0 + 4; `ev=resynced` shows it read by
/// CMD52 as well, so equal values prove the CMD53 read path), TOKEN_RDATA, PKT_LEN and the slave's INT_RAW. A failed
/// read shows as `u32::MAX` and does not mark the card lost (the session's own next step does that).
fn regs53(w: &mut Essl<'_>) -> [u32; 4] {
    [sdio::essl::CONF_W0 + 4, sdio::essl::TOKEN_RDATA, sdio::essl::PKT_LEN, sdio::essl::INT_RAW]
        .map(|r| sdio::essl::Link::read_reg(w.h, w.scratch, r).unwrap_or(u32::MAX))
}

fn why(w: DownWhy) -> &'static str {
    match w {
        DownWhy::Bus => "bus",
        DownWhy::PeerLost => "peer_lost",
        DownWhy::HelloTimeout => "hello_timeout",
        DownWhy::Refused => "refused",
        DownWhy::BadFrame => "bad_frame",
        DownWhy::Stuck => "stuck",
    }
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::WaitReady => "wait_ready",
        Phase::Probe => "probe",
        Phase::Settle { .. } => "settle",
        Phase::SendHello { .. } => "send_hello",
        Phase::Hello { .. } => "hello",
        Phase::Up => "up",
        Phase::Backoff { .. } => "backoff",
    }
}

fn text(b: &[u8]) -> &str {
    let b = b.get(..b.len().min(400)).unwrap_or(&[]);
    core::str::from_utf8(b).unwrap_or("<binary>")
}

fn print_event(e: &HostEvent, s: &Session, w: &mut Essl<'_>) {
    match *e {
        HostEvent::Resynced { boot_gen } => {
            let [g, t, p, i] = regs53(w);
            kreplyln!("c6link ev=resynced gen={boot_gen} counters=zero gen53={g} tok={t:#x} pkt={p:#x} int_raw={i:#x}")
        }
        HostEvent::Rebooted { boot_gen } => kreplyln!("c6link ev=rebooted gen={boot_gen} restart=step1"),
        HostEvent::Up { peer_build } => kreplyln!("c6link ev=up peer_build={peer_build:#x}"),
        // what tells a HELLO never written (token stalls, hello=0) from one written and unanswered (#794)
        HostEvent::Down(d) => kreplyln!(
            "c6link ev=down why={} hello={} stalls={} last_tok={:#x}",
            why(d),
            s.stats().hello_sent,
            s.stats().token_stalls,
            w.st.last_token
        ),
        HostEvent::Line => kreplyln!("c6link ev=line text={}", text(s.line())),
        HostEvent::EchoReply => kreplyln!("c6link ev=echo text={}", text(s.echo())),
        HostEvent::Backlight([op, status, d, k]) => {
            kreplyln!("c6link ev=bl op={op:#x} status={status} display={d} keyboard={k}")
        }
    }
}

/// One `c6link` line, answered.
#[inline(never)]
fn command(line: &str) {
    let mut it = line.split_ascii_whitespace();
    let _ = it.next();
    // SAFETY: core 0's serve loop, outside `poll`; the references end with this call.
    let st = unsafe { BUS.get() };
    let verb = it.next();
    match verb {
        Some("start") => return start(st),
        Some("reset") => {
            hw::c6::reset_pulse();
            kreplyln!("c6link reset ok");
            return;
        }
        _ => {}
    }
    let Some(sess) = session(st) else {
        kreplyln!("c6link err reason=not_started");
        return;
    };
    match verb {
        Some("status") => status(sess, st),
        Some("echo") => reply_req("echo", sess.request_diag(DIAG_ECHO, tail(line, 2).as_bytes())),
        Some("diag") => diag(sess, line),
        Some("bl") => backlight(sess, it),
        Some("burst") => {
            let n = it.next().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0).min(BURST_CAP);
            sess.request_burst(n);
            kreplyln!("c6link burst n={n} ok");
        }
        _ => kreplyln!("c6link err reason=verb"),
    }
}

/// The line from its `n`th space-separated word on, whole (an echo may hold spaces).
fn tail(line: &str, n: usize) -> &str {
    line.splitn(n.saturating_add(1), ' ').nth(n).unwrap_or("")
}

fn reply_req(what: &str, r: Result<(), lichen_link_host::ReqError>) {
    match r {
        Ok(()) => kreplyln!("c6link {what} queued"),
        Err(lichen_link_host::ReqError::Busy) => kreplyln!("c6link {what} err=busy"),
        Err(lichen_link_host::ReqError::TooLong) => kreplyln!("c6link {what} err=too_long"),
    }
}

fn diag(sess: &mut Session, line: &str) {
    let Some(kind) = line.split(' ').nth(2).and_then(|k| k.parse::<u8>().ok()) else {
        kreplyln!("c6link err reason=kind");
        return;
    };
    reply_req("diag", sess.request_diag(kind, tail(line, 3).as_bytes()));
}

fn backlight<'a>(sess: &mut Session, mut it: impl Iterator<Item = &'a str>) {
    let r = match it.next() {
        Some("set") => {
            let (d, k) = (it.next().and_then(|v| v.parse::<u8>().ok()), it.next().and_then(|v| v.parse::<u8>().ok()));
            match (d, k) {
                (Some(d), Some(k)) => sess.request_backlight(&[BL_SET, d, k]),
                _ => {
                    kreplyln!("c6link err reason=bl_args");
                    return;
                }
            }
        }
        Some("get") => sess.request_backlight(&[BL_GET]),
        _ => {
            kreplyln!("c6link err reason=bl_verb");
            return;
        }
    };
    reply_req("bl", r);
}

fn start(st: &mut BusState) {
    // SAFETY: core 0's serve loop, outside `poll`.
    let bufs = unsafe { BUFS.get() };
    if bufs.is_none() {
        // SAFETY: only the addresses of the statics are taken; the DMA map checks each lies in kernel RAM, line aligned.
        let (pa, sa) =
            unsafe { (PKT.get() as *mut Aligned<PKT_LEN> as u32, SCRATCH.get() as *mut Aligned<SCRATCH_LEN> as u32) };
        let m = crate::dma::map();
        match (m.buf(pa, PKT_LEN as u32, sdmmc::DMA_ALIGN), m.buf(sa, SCRATCH_LEN as u32, sdmmc::DMA_ALIGN)) {
            (Ok(p), Ok(s)) => *bufs = Some((p, s)),
            _ => {
                kreplyln!("c6link start err=dma_buf");
                return;
            }
        }
    }
    if let Err(e) = c6sdio::start() {
        kreplyln!("c6link start err={e}");
        return;
    }
    if !st.inited {
        // SAFETY: core 0's serve loop; nothing reads SESSION before `inited` is set.
        unsafe { SESSION.get() }.write(Session::new(BUILD_ID));
        st.inited = true;
    }
    st.running = true;
    st.card_ok = false;
    st.retry_at = now_us().saturating_add(RETRY_US);
    st.fails = 0;
    kreplyln!("c6link start ok");
}

fn status(s: &Session, st: &BusState) {
    let t = s.stats();
    kreplyln!(
        "c6link status running={} card={} phase={} up={} down={} resyncs={} resync_timeouts={} reboots={} bus_errors={} hello={} tx={} rx={} refused={} stalls={} lines={} echoes={} bl={} bad_len={} burst={} tokens_free={}",
        st.running as u8,
        st.card_ok as u8,
        phase_name(s.phase()),
        t.up,
        t.down,
        t.resyncs,
        t.resync_timeouts,
        t.reboots_seen,
        t.bus_errors,
        t.hello_sent,
        t.tx_frames,
        t.rx_frames,
        t.rx_refused,
        t.token_stalls,
        t.lines,
        t.echo_replies,
        t.bl_replies,
        t.bad_len,
        t.burst_frames,
        s.counters().free_buffers()
    );
}
