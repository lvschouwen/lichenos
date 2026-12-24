//! The Bluetooth controller on the radio thread (#873, feature `ble`): starts and stops it as `lichen_c6_sdio::ble` says, and
//! moves its HCI packets between the link and esp-radio. What the host may do is decided there, not here.
//!
//! The controller belongs to the radio thread alone, which calls [`step`] wherever it waits: a join or a scan that runs does not
//! hold Bluetooth up. It is started only between Wi-Fi's own work ([`step`]`(true)`), so its memory is not taken while a join
//! takes its own.
//!
//! esp-radio halts the chip when the controller finds no memory, so a start is refused when the heap is too full for it.
use crate::radio::{self, LINE, now_us, say};
use crate::{sdio, threads, tick};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use esp_alloc::export::enumset::EnumSet;
use esp_alloc::{EspHeap, MemoryCapability};
use esp_hal::interrupt::{self, InterruptStatus};
use esp_hal::peripherals::{BT, Interrupt};
use esp_hal::system::Cpu;
use esp_radio::ble::{Config, controller::BleConnector};
use lichen_c6_diag::users::{self, Users};
use lichen_c6_sched::Tid;
use lichen_c6_sdio::ble::{Counts, Do, EVENT_MAX, EVENTS};
use lichen_link::msg::bt_refusal;

/// `c6/check.sh` tells the images apart by this text: present in kernel-c6-ble.bin, absent from kernel-c6.bin.
#[used]
static BLE_MARKER: &str = "LICHEN-C6-BLE-BUILD";

// ---- the heap, and who uses it ----

/// As large as the SRAM allows with 16 KB left over (`ble.ld` checks that): this build measures what both radios need.
pub const HEAP_BYTES: usize = 194 * 1024;
static mut HEAP: Region = Region([0; HEAP_BYTES]);
#[repr(C, align(16))]
struct Region([u8; HEAP_BYTES]);

/// The first user is the Wi-Fi driver with everything it shares, the second the Bluetooth controller.
static USERS: Users<{ users::words(HEAP_BYTES) }> = Users::new();
/// One bit per thread that works for the controller: its own task, and the radio thread during [`as_bt`].
static BT_THREADS: AtomicU32 = AtomicU32::new(0);
/// One of the controller's interrupt handlers runs.
static BT_ISR: AtomicBool = AtomicBool::new(false);

/// Gives the heap its memory, before any thread can allocate.
pub fn heap_init() {
    // SAFETY: called once at boot; nothing else names HEAP, and it lives for ever.
    unsafe {
        esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
            (&raw mut HEAP).cast(),
            HEAP_BYTES,
            MemoryCapability::Internal.into(),
        ));
    }
}

/// Bytes into the heap; far outside it for any other address.
fn at(ptr: usize) -> usize {
    ptr.wrapping_sub(&raw const HEAP as usize)
}

fn for_bt() -> bool {
    if threads::in_isr() { BT_ISR.load(Relaxed) } else { BT_THREADS.load(Relaxed) & bit(threads::current()) != 0 }
}

fn bit(t: Tid) -> u32 {
    1 << (t.0 & 31)
}

/// esp-alloc's hook after every allocation (0: it failed).
#[unsafe(no_mangle)]
fn _esp_alloc_alloc(_heap: &EspHeap, _caps: EnumSet<MemoryCapability>, ptr: usize, size: usize) {
    if ptr != 0 {
        USERS.took(at(ptr), size, for_bt());
    }
}

/// esp-alloc's hook before every deallocation.
#[unsafe(no_mangle)]
fn _esp_alloc_dealloc(_heap: &EspHeap, ptr: usize, size: usize) {
    USERS.gave(at(ptr), size);
}

/// What `f` allocates is the controller's. Radio thread only.
fn as_bt<R>(f: impl FnOnce() -> R) -> R {
    let me = bit(threads::current());
    BT_THREADS.fetch_or(me, Relaxed);
    let r = f();
    BT_THREADS.fetch_and(!me, Relaxed);
    r
}

/// esp-radio made thread `t`: the controller's when it was made for it. A thread that ended leaves its number to the next one.
pub fn task_made(t: Tid) {
    if for_bt() {
        BT_THREADS.fetch_or(bit(t), Relaxed);
    } else {
        BT_THREADS.fetch_and(!bit(t), Relaxed);
    }
}

// ---- the interrupt ----

unsafe extern "C" {
    /// esp-radio's handlers for the controller's two interrupt sources (ble/npl/os_adapter_esp32c6.rs).
    fn BT_MAC();
    fn LP_TIMER();
}

/// The radio interrupt in this build, from `k_trap` with `IN_ISR` set. Wi-Fi and the controller share one CPU line, so each
/// handler runs only when its own source is raised and mapped to that line. A source can be raised without being mapped: the
/// radio it belongs to was stopped, the state behind its handler is freed, and the other radio's interrupt came. ([`ON`] does
/// not tell: it is false while the controller starts, which needs its interrupts.)
///
/// The PLIC threshold is raised while they run, as esp-hal's own trap entry does: esp-radio asks the threshold whether it is in
/// an interrupt, and the controller's glue blocks when it is told that it is not. No other interrupt can come in here (`mie` is
/// off in the trap), so nothing else sees the difference.
///
/// Kept a function of its own: `c6/check.sh` checks that the shipped image has none of this name.
#[inline(never)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".rwtext.ble")]
extern "C" fn lichen_ble_isr() {
    let raised = InterruptStatus::current();
    let is = |s: Interrupt| raised.is_set(s as u8) && tick::line_of(s as u8) == LINE;
    tick::threshold(tick::THRESHOLD_IN_ISR);
    if is(Interrupt::WIFI_MAC) || is(Interrupt::WIFI_PWR) {
        radio::isr();
    }
    BT_ISR.store(true, Relaxed);
    if is(Interrupt::BT_MAC) {
        // SAFETY: esp-radio's interrupt entry, called from the CPU interrupt it mapped the source to; it runs the handler the
        // controller registered, or none.
        unsafe { BT_MAC() }
    }
    if is(Interrupt::LP_TIMER) {
        // SAFETY: as above.
        unsafe { LP_TIMER() }
    }
    BT_ISR.store(false, Relaxed);
    tick::threshold(tick::THRESHOLD);
}

#[inline(always)]
pub fn isr() {
    lichen_ble_isr()
}

// ---- the controller ----

/// The host's largest ACL packet (LE data length, Core Vol 6, Part B 4.5.10).
const ACL_BYTES: u16 = 251;
const ACL_COUNT: u16 = 24;
const EVENT_BYTES: u16 = 70;
const EVENT_HIGH: u16 = 30;
const EVENT_LOW: u16 = 8;
/// What the controller surely takes: its packet pools, the largest of them in one piece.
const ACL_POOL: usize = ACL_BYTES as usize * ACL_COUNT as usize;
const POOLS: usize = ACL_POOL + EVENT_BYTES as usize * (EVENT_HIGH + EVENT_LOW) as usize;
/// The controller library's own message buffers (12 of 256 B and 24 of 320 B, `r_esp_ble_msys_init` in esp-radio), taken one block
/// at a time while it runs: up to this much, out of the margin.
const MSYS: usize = 12 * 256 + 24 * 320;
/// For the message buffers, its other tables, whose size only a run shows, and what Wi-Fi may still ask for while Bluetooth is
/// on. Set for good when a run with both radios on has shown the peaks.
const MARGIN: usize = 24 * 1024;
const _: () = assert!(MARGIN >= 2 * MSYS);
const LOG_EVERY_MS: u32 = 10_000;

struct Radio {
    ctl: Option<BleConnector<'static>>,
    logged_ms: u32,
}
static mut RADIO: Radio = Radio { ctl: None, logged_ms: 0 };
/// The controller exists.
static ON: AtomicBool = AtomicBool::new(false);

pub fn is_on() -> bool {
    ON.load(Relaxed)
}

fn ms() -> u32 {
    (now_us() / 1000) as u32
}

/// Whatever is to be done for Bluetooth now. Radio thread only, and never from within itself.
pub fn step(may_start: bool) {
    let r = &raw mut RADIO;
    // SAFETY: only the radio thread comes here, and nothing below calls back into `step`: the one reference.
    let r = unsafe { &mut *r };
    while let Some(what) = sdio::ble_with(|b| b.take(may_start, ms())) {
        match what {
            Do::Start => start(r),
            Do::Stop => stop(r),
        }
        status();
        radio::status();
        r.logged_ms = ms();
    }
    let Some(ctl) = r.ctl.as_mut() else { return };
    pump(ctl);
    if ms().wrapping_sub(r.logged_ms) >= LOG_EVERY_MS {
        r.logged_ms = ms();
        status();
    }
}

/// Room for the controller, tried out for its largest piece.
fn has_room() -> bool {
    let free = radio::heap().free as usize;
    let mut piece = alloc::vec::Vec::<u8>::new();
    let whole = free >= POOLS + MARGIN && piece.try_reserve_exact(ACL_POOL).is_ok();
    // or the compiler drops an allocation nobody uses, and the answer is always yes
    core::hint::black_box(&piece);
    if !whole {
        say(format_args!("c6 ble: refused, {free} B free of the {} it asks", POOLS + MARGIN));
    }
    whole
}

fn start(r: &mut Radio) {
    if !as_bt(has_room) {
        return sdio::ble_with(|b| b.failed(bt_refusal::NO_MEMORY));
    }
    tick::line_on(LINE);
    let t0 = now_us();
    let cfg = Config::default()
        .with_acl_buf_size(ACL_BYTES)
        .with_acl_buf_count(ACL_COUNT)
        .with_hci_evt_buf_size(EVENT_BYTES)
        .with_hci_high_buffer_count(EVENT_HIGH)
        .with_hci_low_buffer_count(EVENT_LOW);
    // SAFETY: the BT peripheral's only user (kmain dropped esp_hal::init's Peripherals unused); a controller before this one was
    // dropped (`stop`).
    let bt = unsafe { BT::steal() };
    match as_bt(|| BleConnector::new(bt, cfg)) {
        Ok(ctl) => {
            r.ctl = Some(ctl);
            ON.store(true, Relaxed);
            say(format_args!("c6 ble: controller up in {} ms ({BLE_MARKER})", (now_us() - t0) / 1000));
            sdio::ble_with(|b| b.started());
        }
        Err(e) => {
            say(format_args!("c6 ble: init FAIL {e:?}"));
            sdio::ble_with(|b| b.failed(bt_refusal::FAULT));
        }
    }
}

fn stop(r: &mut Radio) {
    as_bt(|| drop(r.ctl.take()));
    // esp-radio leaves both sources on while Wi-Fi is up, with handlers whose state it has just freed; a start maps them again
    for source in [Interrupt::BT_MAC, Interrupt::LP_TIMER] {
        interrupt::disable(Cpu::ProCpu, source);
    }
    ON.store(false, Relaxed);
    say(format_args!("c6 ble: controller stopped"));
    sdio::ble_with(|b| b.stopped());
}

/// The host's command to the controller, its events to the host.
fn pump(ctl: &mut BleConnector<'static>) {
    if let Some(cmd) = sdio::ble_with(|b| b.take_cmd()) {
        // one whole packet, which it always takes; an error cannot come of a command
        let _ = as_bt(|| ctl.write(cmd.packet()));
    }
    let mut buf = [0u8; EVENT_MAX];
    for _ in 0..EVENTS {
        match ctl.next(&mut buf) {
            Ok(0) => break,
            Ok(n) => sdio::ble_with(|b| b.from_controller(buf.get(..n).unwrap_or(&[]))),
            // longer than any event: counted as one that does not parse
            Err(_) => sdio::ble_with(|b| b.from_controller(&[])),
        }
    }
}

/// Two lines: the heap by user (the peaks decide how large it must be), and the HCI counters.
fn status() {
    let (wifi, bt, h) = (USERS.get(false), USERS.get(true), radio::heap());
    say(format_args!(
        "c6 ble mem: {} wifi {} peak {}, ble {} peak {}, heap free {} min {} of {HEAP_BYTES}",
        if is_on() { "on" } else { "off" },
        wifi.now,
        wifi.peak,
        bt.now,
        bt.peak,
        h.free,
        h.min_free
    ));
    let Counts { cmds, events, refused, acl, off, bad, unasked, lost } = sdio::ble_with(|b| b.count);
    say(format_args!(
        "c6 ble hci: cmds={cmds} events={events} refused={refused} acl={acl} off={off} bad={bad} unasked={unasked} lost={lost}"
    ));
}
