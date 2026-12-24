//! The SDIO slave's registers, DMA descriptors and interrupt (#736). Everything that needs no register lives in
//! `lichen-c6-sdio` (host-tested): the pools, the token and packet-length counters, the link device end. This file
//! only moves buffers between that engine and the hardware.
//!
//! Registers and sequences: IDF v6.1 `esp_hal_sd` (`sdio_slave_hal.c`, `esp32c6/sdio_slave_ll.h`) and
//! `soc/esp32c6/register/soc/sdio_{slc,slc_host,hinf}_reg.h`, as a register reference only (no IDF code is used).
//!
//! Shape: the ISR (`isr`, inlined into `k_trap`) reads the interrupt status, clears exactly what it read, ORs it into
//! `LATCH` and wakes the `sdio` thread. The thread owns the engine and all descriptor memory, so no DMA state is shared
//! with the ISR. One descriptor is one whole frame buffer (`FRAME_BUF`, the buffer size the host is told).
//!
//! Receive (host -> slave, the chip's `tx` registers): descriptors for armed buffers are linked behind each other;
//! the hardware clears `owner` and writes `length` and `eof` when a packet has landed. Transmit (slave -> host, the
//! `rx` registers), packet mode: each frame restarts the link with one descriptor and then raises `PKT_LEN` so the
//! host fetches exactly that frame; the host finishing the read raises `rx_eof`.
//!
//! Host-visible contract added here (the P4 side must match; it is not in the wire format). Before EVERY HELLO (its own
//! restart, a lost peer, a C6 reset) the host: waits for IO ready (CCCR I/O Ready, register 0x03 bit 1) with no CMD53 in flight; reads shared register 0 (the
//! resync counter) and registers 4..7 (the boot generation, a u32, never 0, the value TIME reports); sends slave
//! interrupt 0 (CONF_W7 bit 0, `essl::send_slave_intr`); waits at least 20 ms (ten of the C6's 2 ms wakes) for register 0 OR the
//! boot generation to change (register 0 changed and the boot generation unchanged: resynced; the boot generation changed: the
//! C6 rebooted, start again at the first step against the new boot); retries on timeout, because after a C6 reset the interrupt is lost in the ROM and the
//! stage and the slave is not up until the scheduler runs; and only then zeroes its own counters. The C6 meanwhile stops
//! both DMA paths, zeroes TOKEN and PKT_LEN, drops every buffer and the session, and re-arms. IO ready (HINF) is raised
//! by the sdio thread, once the scheduler runs. Full text: docs/c6-boot.md.
// `*(&raw mut X)` is the form that never makes a reference to a `static mut` (static_mut_refs); clippy reads it as noise
#![allow(clippy::deref_addrof)]
use crate::backlight::Ledc;
use crate::hw;
use crate::threads;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering, fence};
use lichen_c6_sdio::engine::{Bufs, Engine, FRAME_BUF, RX_BUFS, Time};
use lichen_c6_sdio::stats::Stats;
use lichen_c6_sdio::tx::TxStart;

/// CPU interrupt line of the SDIO slave (the tick has 9; IDF's C6 reserves 1, 3, 4, 6 and 7).
pub const LINE: u32 = 10;
/// The wait queue the thread sleeps on (1 and 2 are the ping/pong self-test).
pub const Q_SDIO: u16 = 3;

#[inline(always)]
unsafe fn rd(addr: usize) -> u32 {
    // SAFETY: caller passes a 4-byte aligned readable register or SRAM word.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
#[inline(always)]
unsafe fn wr(addr: usize, v: u32) {
    // SAFETY: caller passes a 4-byte aligned writable register or SRAM word.
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

const PCR_SDIO_SLAVE_CONF: usize = 0x6009_60B0;
const SLC: usize = 0x6001_7000;
const SLC_CONF0: usize = SLC;
const SLC_INT_ST: usize = SLC + 0x08;
const SLC_INT_ENA: usize = SLC + 0x0C;
const SLC_INT_CLR: usize = SLC + 0x10;
const SLC_RXLINK: usize = SLC + 0x3C;
const SLC_RXLINK_ADDR: usize = SLC + 0x40;
const SLC_TXLINK: usize = SLC + 0x44;
const SLC_TXLINK_ADDR: usize = SLC + 0x48;
const SLC_TOKEN1: usize = SLC + 0x64;
const SLC_CONF1: usize = SLC + 0x70;
const SLC_RX_DSCR_CONF: usize = SLC + 0xA8;
const SLC_LEN_CONF: usize = SLC + 0xF4;
const HOST: usize = 0x6001_8000;
const HOST_CONF_W0: usize = HOST + 0x6C;
const HOST_INT_CLR: usize = HOST + 0xD4;
const HOST_CONF: usize = HOST + 0x1F0;
const HINF_CFG_DATA1: usize = 0x6001_6004;
const INTMTX_SLC0_MAP: usize = 0x6001_0000 + 0x100;
const IO_MUX_SDIO_CMD: usize = 0x6009_004C;
const RNG_DATA: usize = 0x600B_2808;
/// The APM controller filters (`apm_ll_*_enable_ctrl_filter_all`, `soc/esp32c6/register/soc/*apm*_reg.h`): HP_APM,
/// LP_APM0 and LP_APM `FUNC_CTRL`, one enable bit per access path, all set at reset.
const APM_FUNC_CTRL: [usize; 3] = [0x6009_9000 + 0xC4, 0x6009_9800 + 0xC4, 0x600B_3800 + 0xC4];

// SLC_CONF0 / CONF1
const CONF0_TX_RST: u32 = 1 << 0;
const CONF0_RX_RST: u32 = 1 << 1;
const CONF0_LOOP_TESTS: u32 = (1 << 4) | (1 << 5);
const CONF0_RX_AUTO_WRBACK: u32 = 1 << 6;
const CONF0_TOKEN_AUTO_CLR: u32 = 1 << 14;
/// len_auto_clr, tx_stitch_en and rx_stitch_en: reset value 1, IDF clears them.
const CONF1_STITCH_AND_LEN_CLR: u32 = (1 << 4) | (1 << 5) | (1 << 6);
const RX_DSCR_TOKEN_NO_REPLACE: u32 = 1;
// links
const LINK_STOP: u32 = 1 << 28;
const LINK_START: u32 = 1 << 29;
const LINK_RESTART: u32 = 1 << 30;
// SLC interrupts: 0..7 are the host's slave interrupts
const INT_RESYNC: u32 = 1 << 0;
const INT_RX_UDF: u32 = 1 << 10;
const INT_TX_OVF: u32 = 1 << 11;
const INT_TX_DONE: u32 = 1 << 14;
const INT_RX_EOF: u32 = 1 << 17;
const INT_TX_DSCR_ERR: u32 = 1 << 19;
const INT_RX_DSCR_ERR: u32 = 1 << 20;
const INT_ENABLED: u32 = 0xFF | INT_RX_UDF | INT_TX_OVF | INT_TX_DONE | INT_RX_EOF | INT_TX_DSCR_ERR | INT_RX_DSCR_ERR;
// TOKEN1 / LEN_CONF writes
const TOKEN1_WR: u32 = 1 << 12;
const TOKEN1_INC_MORE: u32 = 1 << 14;
const LEN_WR: u32 = 1 << 20;
// HINF_CFG_DATA1: sdio_ioready1 bit 1, highspeed_enable bit 2, sdio_ver [23:12]
const HINF_IOREADY1: u32 = 1 << 1;
const HINF_HIGHSPEED: u32 = 1 << 2;
const HINF_VER_SHIFT: u32 = 12;
const HINF_VER: u32 = 0x232;
/// Send at the posedge and sample at the posedge: IDF's default for High Speed (50 MHz), `sdio_slave_types.h`.
const HOST_CONF_PSEND_PSAMPLE: u32 = (0x1F << 5) | (0x1F << 15);
const HOST_CONF_TIMING_MASK: u32 = 0x1F | (0x1F << 5) | (0x1F << 10) | (0x1F << 15);

/// One SLC DMA descriptor (`sdio_slave_ll_desc_t`): size [13:0], length [27:14], sosf 29, eof 30, owner 31.
#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    w0: u32,
    buf: u32,
    next: u32,
}
const OWNER: u32 = 1 << 31;
const EOF: u32 = 1 << 30;
const fn desc_w0(size: usize, length: usize, eof: bool, owner: bool) -> u32 {
    (size as u32 & 0x3FFF)
        | ((length as u32 & 0x3FFF) << 14)
        | if eof { EOF } else { 0 }
        | if owner { OWNER } else { 0 }
}

static mut BUFS: Bufs = Bufs::new();
/// One descriptor more than buffers: the last chained descriptor stays as the DMA's parking place and a new buffer is
/// always chained behind it and the link restarted (IDF's model; a drained list is never started afresh, rev-736 M2).
const RXD_N: usize = RX_BUFS + 1;
static mut RXD: [Desc; RXD_N] = [Desc { w0: 0, buf: 0, next: 0 }; RXD_N];
static mut TXD: Desc = Desc { w0: 0, buf: 0, next: 0 };
/// The engine, built by `init` before any thread runs; only the sdio thread uses it afterwards (and `publish` and
/// `stats`, which run with interrupts off).
static mut ENGINE: MaybeUninit<Engine<Ledc>> = MaybeUninit::uninit();
/// Interrupt status bits the ISR cleared and the thread has not looked at yet.
static LATCH: AtomicU32 = AtomicU32::new(0);
/// The receive descriptor the hardware link ends with (the one a new buffer is appended behind), and the oldest one
/// the hardware has not completed yet. Descriptors are used in ring order, buffers in arming order.
static mut RX_TAIL: Option<usize> = None;
static mut RX_HEAD: usize = 0;
/// The resync counter shown in shared register 0.
static mut RESYNC_GEN: u8 = 0;

fn engine() -> &'static mut Engine<Ledc> {
    // SAFETY: written once in `init`, before the thread exists. The sdio thread is the only user, except `publish` and
    // `stats`, which run inside `irq_off` (the thread cannot preempt them), and the thread's priority is above every
    // caller, so it never sits preempted inside an engine call.
    unsafe { (*(&raw mut ENGINE)).assume_init_mut() }
}

fn bufs() -> &'static mut Bufs {
    // SAFETY: one thread of control touches the buffers the pools say software owns; the DMA touches the others.
    unsafe { &mut *(&raw mut BUFS) }
}

fn rxd(i: usize) -> *mut Desc {
    // SAFETY: `i` is a ring index (< RXD_N); pointer arithmetic inside the static array.
    unsafe { (&raw mut RXD).cast::<Desc>().add(i % RXD_N) }
}

fn rx_buf_addr(i: u8) -> u32 {
    bufs().rx.get(usize::from(i)).map_or(0, |b| b.as_ptr() as u32)
}

fn modify(reg: usize, clear: u32, set: u32) {
    // SAFETY: a read-modify-write of one peripheral register.
    unsafe { wr(reg, (rd(reg) & !clear) | set) }
}

/// Pulse a reset bit in SLC_CONF0.
fn pulse_conf0(bit: u32) {
    modify(SLC_CONF0, 0, bit);
    modify(SLC_CONF0, bit, 0);
}

/// The interrupt handler body, inlined into `k_trap` (SRAM): read what is pending, clear exactly that, latch it. The
/// caller notifies `Q_SDIO`.
#[inline(always)]
pub fn isr() {
    // SAFETY: the SLC interrupt status and clear registers; clearing only the bits read keeps a bit that rises in
    // between pending for the next trap.
    unsafe {
        let st = rd(SLC_INT_ST);
        wr(SLC_INT_CLR, st);
        LATCH.fetch_or(st, Ordering::AcqRel);
    }
}

fn config_pins() {
    // CMD (18), CLK (19), D0..D3 (20..23): IO_MUX function 0 is the SDIO slave; input on, drive 3, pull-up on all but
    // CLK (IDF `configure_pin`; the host side pulls up as well)
    for n in 0..6usize {
        let pull_up = n != 1;
        // SAFETY: the IO_MUX registers of GPIO18..23, owned by this peripheral.
        unsafe { wr(IO_MUX_SDIO_CMD + 4 * n, (1 << 9) | (3 << 10) | if pull_up { 1 << 8 } else { 0 }) };
    }
}

fn hw_init() {
    config_pins();
    // bus clock on, register block reset (sdio_slave_ll_enable_bus_clock / reset_register)
    modify(PCR_SDIO_SLAVE_CONF, 0, 1);
    modify(PCR_SDIO_SLAVE_CONF, 0, 2);
    modify(PCR_SDIO_SLAVE_CONF, 2, 0);
    // sdio_slave_ll_init
    // SAFETY: SLC configuration registers, written before the interrupt is enabled.
    unsafe { wr(SLC_INT_ENA, 0) };
    modify(SLC_CONF0, CONF0_TOKEN_AUTO_CLR | CONF0_LOOP_TESTS, CONF0_RX_AUTO_WRBACK);
    modify(SLC_CONF1, CONF1_STITCH_AND_LEN_CLR, 0);
    modify(SLC_RX_DSCR_CONF, 0, RX_DSCR_TOKEN_NO_REPLACE);
    modify(HINF_CFG_DATA1, 0xFFF << HINF_VER_SHIFT, (HINF_VER << HINF_VER_SHIFT) | HINF_HIGHSPEED);
    modify(HOST_CONF, HOST_CONF_TIMING_MASK, HOST_CONF_PSEND_PSAMPLE);
    // SAFETY: host-side interrupt bits cleared; the enabled SLC set follows.
    unsafe {
        wr(HOST_INT_CLR, u32::MAX);
        wr(SLC_INT_CLR, u32::MAX);
        wr(SLC_INT_ENA, INT_ENABLED);
    }
    zero_counters();
}

/// PKT_LEN and the receive token counter back to 0 (`sdio_slave_reset`).
fn zero_counters() {
    // SAFETY: LEN_CONF and TOKEN1 take a write-enable bit with the value.
    unsafe {
        wr(SLC_LEN_CONF, LEN_WR);
        wr(SLC_TOKEN1, TOKEN1_WR);
    }
}

/// Shared registers the host reads (CONF_W0..): byte 0 is the resync counter, bytes 4..7 the boot generation.
fn set_shared_reg0(v: u8) {
    modify(HOST_CONF_W0, 0xFF, u32::from(v));
}

fn set_boot_gen_regs(g: u32) {
    // SAFETY: the word holding shared registers 4..7 (the host reads it byte by byte).
    unsafe { wr(HOST_CONF_W0 + 4, g) };
}

/// Append receive buffer `i` to the DMA list behind the tail descriptor and count its token. The very first buffer
/// after a reset starts the link; every later one is chained behind the tail and the link restarted, whether the list
/// is still running or has parked on its last finished descriptor.
fn hw_arm(i: u8) {
    // SAFETY: the statics are the sdio thread's; the descriptor chosen is not outstanding (the ring has one spare).
    unsafe {
        let tail = *(&raw const RX_TAIL);
        let n = tail.map_or(0, |t| (t + 1) % RXD_N);
        let d = rxd(n);
        let addr = d as u32;
        d.write_volatile(Desc { w0: desc_w0(FRAME_BUF, 0, false, true), buf: rx_buf_addr(i), next: 0 });
        fence(Ordering::SeqCst);
        match tail {
            Some(t) => {
                (&raw mut (*rxd(t)).next).write_volatile(addr);
                fence(Ordering::SeqCst);
                wr(SLC_TXLINK, LINK_RESTART);
            }
            None => {
                wr(SLC_TXLINK_ADDR, addr);
                wr(SLC_TXLINK, LINK_START);
            }
        }
        *(&raw mut RX_TAIL) = Some(n);
        // wdata and inc_more in one write: add 1 to the counter the host reads as TOKEN_RDATA
        wr(SLC_TOKEN1, 1 | TOKEN1_INC_MORE);
    }
}

fn hw_start_tx(s: TxStart) {
    let b = bufs();
    let addr = b.tx.get(usize::from(s.buf)).map_or(0, |x| x.as_ptr() as u32);
    // SAFETY: TXD is owned by the DMA from here until `rx_eof`; the frame buffer was given to it by the pool.
    unsafe {
        (&raw mut TXD).write_volatile(Desc {
            w0: desc_w0(usize::from(s.len), usize::from(s.len), true, true),
            buf: addr,
            next: 0,
        });
        fence(Ordering::SeqCst);
        // stop, reset and restart the link on this one descriptor (IDF `send_new_packet`), then raise PKT_LEN
        wr(SLC_RXLINK, LINK_STOP);
        pulse_conf0(CONF0_RX_RST);
        // an eof left over from the reset is not this frame's
        wr(SLC_INT_CLR, INT_RX_EOF);
        LATCH.fetch_and(!INT_RX_EOF, Ordering::AcqRel);
        wr(SLC_RXLINK_ADDR, (&raw const TXD) as u32);
        wr(SLC_RXLINK, LINK_START);
        wr(SLC_LEN_CONF, (s.pkt_len & 0xF_FFFF) | LEN_WR);
    }
}

/// Take every finished receive buffer from the head of the DMA list: owner cleared by the hardware.
fn reap_rx(e: &mut Engine<Ledc>) {
    while e.rx_head().is_some() {
        // SAFETY: a descriptor the DMA may still be writing; only the owner bit decides, then the rest is stable.
        let h = unsafe { *(&raw const RX_HEAD) };
        let w0 = unsafe { (&raw const (*rxd(h)).w0).read_volatile() };
        if w0 & OWNER != 0 {
            break;
        }
        fence(Ordering::SeqCst);
        // SAFETY: the sdio thread's own cursor.
        unsafe { *(&raw mut RX_HEAD) = (h + 1) % RXD_N };
        e.rx_done(((w0 >> 14) & 0x3FFF) as u16, w0 & EOF != 0);
    }
}

fn arm_all(e: &mut Engine<Ledc>) {
    while let Some(i) = e.rx_arm() {
        hw_arm(i);
    }
}

fn now() -> Time {
    let t = hw::systimer();
    Time { ms: (t / 16_000) as u32, us: t / 16 }
}

fn entropy() -> u32 {
    // SAFETY: the RNG data register (a read has no side effect beyond advancing the generator).
    let r = unsafe { rd(RNG_DATA) };
    r ^ (hw::systimer() as u32).rotate_left(7)
}

/// The host asked for a counter resync: stop both DMA paths, zero both counters, drop every buffer and the session,
/// re-arm, and show a new generation in shared register 0 so the host knows it is done.
fn resync(e: &mut Engine<Ledc>) {
    // SAFETY: both links stopped and reset before their memory is reused.
    unsafe {
        wr(SLC_RXLINK, LINK_STOP);
        wr(SLC_TXLINK, LINK_STOP);
    }
    pulse_conf0(CONF0_RX_RST | CONF0_TX_RST);
    zero_counters();
    // SAFETY: nothing owns the tail descriptor any more.
    unsafe {
        *(&raw mut RX_TAIL) = None;
        *(&raw mut RX_HEAD) = 0;
    }
    e.resync();
    arm_all(e);
    // SAFETY: only the sdio thread touches the counter.
    let g = unsafe {
        let g = (*(&raw const RESYNC_GEN)).wrapping_add(1);
        *(&raw mut RESYNC_GEN) = g;
        g
    };
    set_shared_reg0(g);
}

fn service() {
    let e = engine();
    let st = LATCH.swap(0, Ordering::AcqRel);
    if st & INT_RESYNC != 0 {
        resync(e);
    }
    if st & (INT_TX_DSCR_ERR | INT_RX_DSCR_ERR) != 0 {
        Stats::bump(&mut e.stats.hw_desc);
    }
    if st & INT_TX_OVF != 0 {
        Stats::bump(&mut e.stats.hw_ovf);
    }
    if st & INT_RX_UDF != 0 {
        Stats::bump(&mut e.stats.hw_udf);
    }
    reap_rx(e);
    if st & INT_RX_EOF != 0 && e.tx.busy() {
        e.tx_done();
    }
    // two rounds: a reply built in the first can start while the second builds the frame behind it
    for _ in 0..2 {
        e.poll(bufs(), now(), entropy());
        if let Some(s) = e.tx_next() {
            hw_start_tx(s);
        }
    }
    arm_all(e);
}

/// The sdio thread: wake on the interrupt, or every 2 ms for the link's timers and the diag line.
pub fn thread() -> ! {
    // IO ready only once a thread exists to answer: the fallback loop (no tick) never gets here, so the P4 sees a
    // slave that is not ready rather than one that enumerates and then stays silent (rev-736 L1)
    modify(HINF_CFG_DATA1, 0, HINF_IOREADY1);
    loop {
        threads::wait(Q_SDIO, 2);
        service();
    }
}

/// Let the DMA masters reach memory (#794): at reset the APM filters pass only masters in TEE mode, and only the HP
/// CPU starts in TEE mode, so the SLC DMA can neither land a host packet in a receive buffer (no descriptor ever
/// completes: HELLO written and lost) nor fetch a frame for the host. IDF's app startup does the same for every app
/// (`bootloader_init_mem`: `apm_hal_enable_ctrl_filter_all(false)`); the C6 has no TEE, and the CPU's own accesses stay
/// under the PMP guards. Returns the three registers ORed, as found and as left (0: every filter off).
fn apm_open() -> (u32, u32) {
    APM_FUNC_CTRL.iter().fold((0, 0), |(was, now), &r| {
        // SAFETY: an APM FUNC_CTRL register (R/W enable bits), read, then written before any DMA is started.
        unsafe {
            let found = rd(r);
            wr(r, 0);
            (was | found, now | rd(r))
        }
    })
}

/// Bring the slave up (before the threads run): the pins, the registers, the engine and the first receive buffers;
/// IO ready last, so the host never sees a half-built slave. `seed` mixes into the boot generation.
pub fn init(fw_id: u32, seed: u32) -> Readback {
    let (apm_was, apm) = apm_open();
    // the engine makes a 0 into 1 (TIME's gen is never 0): the registers must show what TIME shows
    let boot_gen = (entropy() ^ seed.rotate_left(13) ^ (hw::systimer() as u32)).max(1);
    // SAFETY: before any thread runs, interrupts off: the only access to the engine's static.
    unsafe {
        let e = Engine::new(fw_id, [0; 16], boot_gen, Ledc);
        // the radio build runs the Wi-Fi station (#770); the recovery kernel offers no Wi-Fi channel
        #[cfg(feature = "radio")]
        // the LoRa channel (#637) is offered with it; the radio stays `Off` (nothing is sent) until a driver says `Ready`
        #[cfg(feature = "radio")]
        let e = e.with_station().with_lora();
        (*(&raw mut ENGINE)).write(e);
    }
    hw_init();
    arm_all(engine());
    // SAFETY: the resync counter, before the host can look.
    unsafe { *(&raw mut RESYNC_GEN) = 0 };
    set_shared_reg0(0);
    set_boot_gen_regs(boot_gen);
    crate::tick::route(INTMTX_SLC0_MAP, LINE);
    // SAFETY: SLC_TOKEN1 (read-only field [27:16]) and the host-side PKT_LEN register, reads.
    unsafe { Readback { token: (rd(SLC_TOKEN1) >> 16) & 0xFFF, pkt_len: rd(HOST + 0x60) & 0xF_FFFF, apm_was, apm } }
}

/// What the hardware counters read after `init`: the host sees the same values (TOKEN_RDATA, PKT_LEN).
pub struct Readback {
    /// Receive buffers armed, as the hardware counts them (expect `RX_BUFS`).
    pub token: u32,
    /// Bytes queued for the host (expect 0).
    pub pkt_len: u32,
    /// The APM filter enables, ORed, as the ROM and stage left them (nonzero: the filters were on) and after
    /// `apm_open` (expect 0).
    pub apm_was: u32,
    pub apm: u32,
}

/// The text the link carries on its diag channel (the heartbeat's lines).
pub fn publish(text: &[u8]) {
    threads::irq_off(|| engine().set_line(text));
}

/// The station's next request from the P4 (#770): JOIN, LEAVE (a QUIESCE reads as one) or STATUS_REQ.
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn wifi_take() -> Option<lichen_link::wifi::Request> {
    threads::irq_off(|| engine().take_wifi())
}

/// The station's status, for the P4 (sent once per change, and again at every link-up).
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn wifi_status(s: lichen_link::wifi::Status) {
    threads::irq_off(|| engine().set_wifi_status(s));
}

/// A scan was asked for (#871); once per request.
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn scan_take() -> bool {
    threads::irq_off(|| engine().take_scan())
}

/// What the radio thread is doing is to end now: a LEAVE waits (#638).
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn leave_waits() -> bool {
    threads::irq_off(|| engine().leave_waits())
}

/// The scan's networks, for the host.
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn scan_put(found: &[lichen_link::wifi::ScanEntry]) {
    threads::irq_off(|| engine().put_scan(found));
}

/// The scan could not run.
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn scan_fault() {
    threads::irq_off(|| engine().put_scan_fault());
}

/// The station is associated (or not): the Ethernet channel carries frames only while it is (#870).
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn net_up(up: bool) {
    threads::irq_off(|| engine().set_net_up(up));
}

/// The next Ethernet frame from the P4 for the air, copied into `out` and released; its length.
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn net_take(out: &mut [u8]) -> Option<usize> {
    threads::irq_off(|| {
        let e = engine();
        let f = e.net_front(bufs())?;
        let n = f.len().min(out.len());
        out.get_mut(..n)?.copy_from_slice(f.get(..n)?);
        e.net_pop();
        Some(n)
    })
}

/// Whether the pump takes the next frame from the air: the queue toward the P4 has room, or no P4 reads (`net_put` drops it).
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn net_room() -> bool {
    threads::irq_off(|| engine().net_room())
}

/// A frame received on the station, for the P4. False: dropped (down, no session, bad length, or the queue is full).
#[cfg_attr(not(feature = "radio"), allow(dead_code))]
pub fn net_put(frame: &[u8]) -> bool {
    threads::irq_off(|| engine().put_net(frame))
}

/// The Ethernet channel's counters (#870), for the heartbeat's `c6 net:` line.
pub fn net_counters() -> lichen_c6_sdio::stats::NetCounters {
    threads::irq_off(|| engine().stats.net())
}

/// The radio thread's way to the LoRa path (#637): `f` runs with interrupts off (the SDIO thread owns the engine), so it is
/// short. What it queues for the P4 goes out at the SDIO thread's next pass.
#[cfg(all(feature = "radio", not(feature = "lora-dry")))]
pub fn lora_with<R>(f: impl FnOnce(&mut lichen_c6_sdio::lora::LoraPath) -> R) -> R {
    threads::irq_off(|| f(&mut engine().lora))
}

/// The radio thread's way to the Bluetooth path (#873), as [`lora_with`].
#[cfg(feature = "ble")]
pub fn ble_with<R>(f: impl FnOnce(&mut lichen_c6_sdio::ble::BlePath) -> R) -> R {
    threads::irq_off(|| f(&mut engine().ble))
}

/// TX requests the LoRa policy refused because the radio was off (#637), for the heartbeat's `c6 lora:` line.
pub fn lora_refused_off() -> u32 {
    threads::irq_off(|| engine().lora.refused_off)
}

/// Bench build `lora-dry` (#637): a radio that is `Ready` and takes every frame the C6's policy accepted, then reports it sent,
/// without a driver and without a single transmission: the P4's whole path (app, service, link, the C6's meter and its answers)
/// can be proven on the bench with nothing on air. Never in a production image (the gate's stays-out guard names the feature).
/// In the dry build only: `c6/check.sh` tells the images apart by this text, present in kernel-c6-lora-dry.bin, absent from kernel-c6.bin.
#[cfg(feature = "lora-dry")]
#[used]
static LORA_DRY_MARKER: &str = "LICHEN-C6-LORA-DRY-BUILD";

#[cfg(feature = "lora-dry")]
pub fn lora_dry_step() {
    threads::irq_off(|| {
        use lichen_link::lora::{RadioMode, RadioState};
        let l = &mut engine().lora;
        // as the driver does: the host's mode decides
        let want = if l.mode() == RadioMode::Off { RadioState::Off } else { RadioState::Ready };
        if l.state() != want {
            l.set_state(want);
        }
        if l.next_job().is_some() {
            l.job_done(true);
        }
        // a flat -110 dBm
        if let Some(plan) = l.sweep_start() {
            for i in 0..plan.count {
                l.sweep_level(i, 220);
            }
            l.sweep_end(Ok(()), 0);
        }
    });
}

/// Bench build `tx-fixed-20` (#770): the Wi-Fi TX power is held at 20 dBm and never changes. `c6/check.sh` tells the images
/// apart by this text, present in kernel-c6-tx-fixed-20.bin, absent from kernel-c6.bin.
#[cfg(feature = "tx-fixed-20")]
#[used]
static TX_FIXED_MARKER: &str = "LICHEN-C6-TX-FIXED-20-BUILD";

/// The SDIO path's diag fields (`Engine::diag_fields`), for the diag line's tail.
pub fn diag_tail() -> ([(&'static str, u32); lichen_c6_diag::TAIL_MAX], usize) {
    threads::irq_off(|| {
        let mut out = [("", 0u32); lichen_c6_diag::TAIL_MAX];
        let mut n = 0;
        engine().diag_fields(|k, v| {
            if let Some(slot) = out.get_mut(n) {
                *slot = (k, v);
                n += 1;
            }
        });
        (out, n)
    })
}
