//! The keyboard service on core 0 (#629): the I2C0 master, the TCA8418 driver (`lichen_kcore::tca8418`) and the raw key
//! queue (`lichen_kcore::input`). It is a polled service like the others: `poll` runs once per serve pass, ends the
//! transfer that finished, starts the next one, and never waits. The app-facing input service, focus and IPC binding are
//! #633's: they wrap `pop` and `status`.
//!
//! The chip's reset is the C6's EN line (GPIO12). Nothing here drives it (`gpio::routable` refuses the pad); the C6
//! manager (#734) owns it, and the driver finds a reset by the readback and configures the chip again.
//!
//! Lifetime: `start` is the first subscriber's and `stop` the last one's (#633). Nothing polls the chip while stopped.
//!
//! Wake-ups: the I2C0 controller's source and, when the board has the ~INT wire (`int_pin`), the keyboard's pad
//! interrupt (GPIO_INTR0, low level) both go through #628's interrupt matrix. Without the INT wire (a stock badge) the
//! driver polls the chip every `tca8418::POLL_MS`.
use crate::global::Global;
use crate::irq::{self, INPUT};
use crate::platform::hw;
use crate::timebase::now_us;
use hw::gpio::{self, IntType, Pad, Pull};
use hw::intmtx::src;
use lichen_kcore::i2c::{Error, Txn, Xfer};
use lichen_kcore::input::{Queue, Raw};
use lichen_kcore::irq::Trigger;
use lichen_kcore::tca8418::{self, Kbd};

/// I2C bus clock: the TCA8418 allows 400 kHz.
pub const BUS_HZ: u32 = 400_000;
/// Raw events held for the consumer; a full queue drops the newest and counts it.
pub const QUEUE: usize = 64;
const PRIO: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    Bus(hw::i2c::InitError),
    Irq(irq::Error),
    Pin,
    /// `start` twice without a `stop`.
    Running,
}

struct Input {
    running: bool,
    xfer: Xfer,
    kbd: Kbd,
    q: Queue<QUEUE>,
    /// The transaction on the bus now, to take its read bytes.
    rx_len: usize,
    i2c_line: usize,
    /// The pad interrupt's CLIC line and pin, when wired.
    int: Option<(usize, u32)>,
    int_masked: bool,
    /// Pad interrupt deliveries (the IRQ path's own count, for the bench row).
    int_kicks: u32,
    /// I2C0 end-of-transfer deliveries through the interrupt matrix (the wire-free proof of the #628 path).
    i2c_wakes: u32,
}

static STATE: Global<Input> = Global::new(Input {
    running: false,
    xfer: Xfer::new(),
    kbd: Kbd::new(false),
    q: Queue::new(),
    rx_len: 0,
    i2c_line: 0,
    int: None,
    int_masked: false,
    int_kicks: 0,
    i2c_wakes: 0,
});

/// Core 0 only; every entry takes the reference once and ends with its call (as `irq::irq`).
fn st() -> &'static mut Input {
    debug_assert!(crate::smp::hartid() == 0);
    // SAFETY: core 0's serve pass and check rows are the only callers and none nests.
    unsafe { STATE.get() }
}

/// The service is started (between `start` and `stop`).
pub fn running() -> bool {
    st().running
}

/// Bring the bus up, claim the lines and start configuring the chip (the first `poll`s do it). `int_pin` is the P4 pad
/// the chip's ~INT is wired to, if any.
pub fn start(int_pin: Option<u32>) -> Result<(), StartError> {
    let s = st();
    if s.running {
        return Err(StartError::Running);
    }
    hw::i2c::init(BUS_HZ).map_err(StartError::Bus)?;
    s.i2c_line = irq::claim(src::I2C0, INPUT, Trigger::Level, PRIO).map_err(StartError::Irq)?;
    s.int = None;
    if let Err(e) = start_int(s, int_pin) {
        release_lines(s);
        return Err(e);
    }
    s.xfer = Xfer::new();
    s.kbd = Kbd::new(int_pin.is_some());
    // Events from before a stop (a stale Esc press) are not the new run's.
    s.q.clear();
    s.int_masked = false;
    s.i2c_wakes = 0;
    s.int_kicks = 0;
    s.running = true;
    Ok(())
}

/// The interrupt lines of `start`: I2C0's, then the pad's when wired.
fn start_int(s: &mut Input, int_pin: Option<u32>) -> Result<(), StartError> {
    hw::i2c::irq_enable(true);
    let _ = irq::ack(s.i2c_line, INPUT);
    if let Some(pin) = int_pin {
        let pad = Pad { input: true, pull: Pull::Up, drive: gpio::Drive::Cap2 };
        gpio::configure_pad(pin, pad).map_err(|_| StartError::Pin)?;
        let id = irq::claim(src::GPIO_INTR0, INPUT, Trigger::Level, PRIO).map_err(StartError::Irq)?;
        s.int = Some((id, pin));
        gpio::set_irq(pin, IntType::Low).map_err(|_| StartError::Pin)?;
        let _ = irq::ack(id, INPUT);
    }
    Ok(())
}

/// Give the lines back and quiet the controller.
pub fn stop() {
    let s = st();
    s.running = false;
    release_lines(s);
}

fn release_lines(s: &mut Input) {
    hw::i2c::irq_enable(false);
    hw::i2c::abort();
    let _ = irq::release(s.i2c_line, INPUT);
    if let Some((id, pin)) = s.int.take() {
        let _ = gpio::set_irq(pin, IntType::Off);
        let _ = irq::release(id, INPUT);
    }
}

/// One pass: end the transfer that finished or ran out of time, hand its result to the driver, start what it asks for.
pub fn poll() {
    let s = st();
    if !s.running {
        return;
    }
    let got = irq::take(INPUT);
    let now = now_us();
    let mut done = None;
    if s.xfer.busy() {
        let end = s.xfer.events(hw::i2c::events()).or_else(|| s.xfer.tick(now));
        done = end.map(|r| finish(s, r));
    }
    if got & (1 << (s.i2c_line - lichen_kcore::irq::EXT_BASE)) != 0 {
        s.i2c_wakes += 1;
        if !s.xfer.busy() {
            // The cause must be down before the ack, or the line fires again at once.
            let _ = hw::i2c::events();
        }
        let _ = irq::ack(s.i2c_line, INPUT);
    }
    pad_irq(s, got);
    if !s.xfer.busy() {
        if s.kbd.take_bus_suspect() {
            hw::i2c::clear_bus();
        }
        let ms = (now / 1000) as u32;
        if let Some(t) = s.kbd.next(ms, done, &mut s.q) {
            begin(s, &t, now);
        }
    }
}

/// The transfer ended with `r`: the first read byte, or the error (and the controller back to idle).
fn finish(s: &mut Input, r: Result<(), Error>) -> Result<u8, Error> {
    match r {
        Ok(()) => {
            let mut b = [0u8; 1];
            hw::i2c::read(&mut b[..s.rx_len.min(1)]);
            Ok(b[0])
        }
        Err(e) => {
            hw::i2c::abort();
            // A cut transfer can leave a slave holding SDA: free it like IDF does after a timeout.
            if matches!(e, Error::Timeout | Error::ArbLost) {
                hw::i2c::clear_bus();
            }
            Err(e)
        }
    }
}

fn begin(s: &mut Input, t: &Txn, now: u64) {
    s.rx_len = t.read_len();
    // `next` is only asked while the bus is free, so `start` cannot be refused.
    let _ = s.xfer.start(t, now, BUS_HZ);
    hw::i2c::start(t);
}

/// ~INT low: look at the FIFO. The line stays masked until the driver is idle again (INT_STAT cleared), so the level
/// that stands while a key is held in the FIFO costs no deliveries.
fn pad_irq(s: &mut Input, got: u32) {
    let Some((id, pin)) = s.int else { return };
    if got & (1 << (id - lichen_kcore::irq::EXT_BASE)) != 0 {
        s.int_kicks += 1;
        s.kbd.kick();
        s.int_masked = true;
    } else if s.int_masked && s.kbd.idle() {
        // The chip's INT_STAT was cleared by the driver; the pad's own latch is cleared here.
        gpio::irq_clear(pin);
        s.int_masked = false;
        let _ = irq::ack(id, INPUT);
    }
}

/// The oldest raw event not yet taken.
pub fn pop() -> Option<Raw> {
    st().q.pop()
}

/// True once after the queue dropped events: the consumer releases every key it believes held.
pub fn take_overflow() -> bool {
    st().q.take_overflow()
}

#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub online: bool,
    pub resets: u32,
    pub failures: u32,
    pub dropped: u32,
    pub other_events: u32,
    pub int_kicks: u32,
    pub i2c_wakes: u32,
    pub readbacks: u32,
}

pub fn status() -> Status {
    let s = st();
    Status {
        online: s.kbd.online(),
        resets: s.kbd.resets(),
        failures: s.kbd.failures(),
        dropped: s.q.dropped(),
        other_events: s.kbd.other_events(),
        int_kicks: s.int_kicks,
        i2c_wakes: s.i2c_wakes,
        readbacks: s.kbd.readbacks(),
    }
}

/// One blocking transaction, bounded by its own deadline, for bring-up and the check rows. Not while the service runs
/// (it owns the bus). `rx` receives the read bytes.
pub fn transact(t: &Txn, rx: &mut [u8]) -> Result<(), Error> {
    if st().running {
        return Err(Error::Busy);
    }
    blocking(t, rx)
}

/// Whether another user of the bus (the thermal watch's BME690, #631) may take it now: not while a transfer of the
/// keyboard's is on the wire. It brings the controller up when the keyboard service has not.
#[cfg(feature = "kcold")]
pub fn share_bus() -> bool {
    let s = st();
    !s.xfer.busy() && (s.running || hw::i2c::init(BUS_HZ).is_ok())
}

/// A short blocking transaction after `share_bus` said yes, in the same serve pass: the keyboard cannot start one in
/// between. Its completion interrupt is acked by `poll` like any that finds the keyboard's state idle.
#[cfg(feature = "kcold")]
pub fn shared_transact(t: &Txn, rx: &mut [u8]) -> Result<(), Error> {
    let r = blocking(t, rx);
    // A cut transfer can leave a slave holding SDA (as `finish`).
    if matches!(r, Err(Error::Timeout | Error::ArbLost)) {
        hw::i2c::clear_bus();
    }
    r
}

fn blocking(t: &Txn, rx: &mut [u8]) -> Result<(), Error> {
    let mut x = Xfer::new();
    x.start(t, now_us(), BUS_HZ)?;
    hw::i2c::start(t);
    let r = loop {
        if let Some(r) = x.events(hw::i2c::events()).or_else(|| x.tick(now_us())) {
            break r;
        }
    };
    match r {
        Ok(()) => {
            let n = rx.len().min(t.read_len());
            hw::i2c::read(&mut rx[..n]);
            Ok(())
        }
        Err(e) => {
            hw::i2c::abort();
            Err(e)
        }
    }
}

/// `addr` acknowledges its address.
pub fn probe(addr: u8) -> bool {
    Txn::new(addr, &[], 0).is_some_and(|t| transact(&t, &mut []).is_ok())
}

pub const KBD_ADDR: u8 = tca8418::ADDR;
