//! The I2C bus and the keyboard (#629, check-a, after the interrupt rows): the real controller, the real chip.
//! - `i2c.scan`: every 7-bit address probed on the main bus: the TCA8418 (0x34), BMI270 (0x69) and BME690 (0x76) answer,
//!   and the unfitted charger sheet's 0x6B and 0x75 do not;
//! - `kbd.probe`: the service configures the chip, its readback holds for a second, the chip's registers read back as
//!   configured and its INT_STAT and FIFO are empty at idle; also the poll's cost;
//! - `kbd.key` (needs the owner, only in a build with `LICHEN_KBD_KEY` set): one key press seen through the poll path.
//!
//! The ~INT IRQ path is not a row: on a stock badge the chip's ~INT reaches only header J7 pin 9 (carrier netlist,
//! net ~INT_KEYBOARD), no P4 pin. It is host-tested in kcore::tca8418 and wired in `input::start(Some(pin))`.
//! There is no touch row: the carrier has no touch controller.
//!
//! The service runs spun (`irq::poll` + `input::poll`, no `wfi`): the wake path itself is the `irq.*` rows'.
use crate::bringup::{begin, record};
use crate::input::{self, KBD_ADDR};
use crate::irq;
use crate::timebase::now_us;
use lichen_kcore::check::Tally;
use lichen_kcore::i2c::Txn;
use lichen_kcore::input::Raw;
use lichen_kcore::tca8418::{reg, CHECK_MS, COLS_HIGH, COLS_LOW, ROWS_MASK};

/// Addresses that must answer, and two that must not (the BQ2579x charger sheet is not fitted).
const PRESENT: [u8; 3] = [KBD_ADDR, 0x69, 0x76];
const ABSENT: [u8; 2] = [0x6B, 0x75];
/// How long `kbd.probe` lets the service run: the configuration, then one readback.
const PROBE_MS: u64 = CHECK_MS as u64 + 200;
/// How long `kbd.key` waits for the owner's key press.
const PRESS_MS: u64 = 15_000;

pub fn run(t: &mut Tally) {
    begin("input");
    scan(t);
    probe(t);
    key(t);
}

/// Spin the service for `ms`, or until `until` says so; the slowest `input::poll` in cycles. Returns (stopped early, worst).
fn spin(ms: u64, mut until: impl FnMut() -> bool) -> (bool, u32) {
    let (t0, mut worst) = (now_us(), 0u32);
    while now_us() - t0 < ms * 1000 {
        irq::poll();
        let c0 = crate::csr::mcycle() as u32;
        input::poll();
        worst = worst.max((crate::csr::mcycle() as u32).wrapping_sub(c0));
        if until() {
            return (true, worst);
        }
    }
    (false, worst)
}

fn scan(t: &mut Tally) {
    if let Err(e) = crate::platform::hw::i2c::init(input::BUS_HZ) {
        return record(t, "i2c.scan", Some(false), format_args!("bus init failed: {e:?}"));
    }
    let mut found = 0u128;
    for a in 0x08u8..=0x77 {
        found |= (input::probe(a) as u128) << a;
    }
    let has = |a: u8| found >> a & 1 != 0;
    let ok = PRESENT.iter().all(|&a| has(a)) && !ABSENT.iter().any(|&a| has(a));
    record(
        t,
        "i2c.scan",
        Some(ok),
        format_args!("answering: {}; expected 0x34 0x69 0x76, none of 0x6b 0x75", Addrs(found)),
    );
}

struct Addrs(u128);
impl core::fmt::Display for Addrs {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        for a in (0..128u32).filter(|a| self.0 >> a & 1 != 0) {
            write!(f, "{a:#04x} ")?;
        }
        Ok(())
    }
}

/// One register of the chip, with the service stopped.
fn read_reg(r: u8) -> Option<u8> {
    let mut b = [0u8];
    input::transact(&Txn::new(KBD_ADDR, &[r], 1)?, &mut b).ok()?;
    Some(b[0])
}

fn probe(t: &mut Tally) {
    if let Err(e) = input::start(None) {
        return record(t, "kbd.probe", Some(false), format_args!("start refused: {e:?}"));
    }
    let (_, worst) = spin(PROBE_MS, || false);
    let s = input::status();
    input::stop();
    // Matrix configured as written; INT_STAT (low 5 flags) and the FIFO empty at idle (no key held, or the owner is
    // holding one: the row then reads a non-empty count and says so).
    let regs = [reg::KP_GPIO1, reg::KP_GPIO2, reg::KP_GPIO3, reg::INT_STAT, reg::KEY_LCK_EC].map(read_reg);
    let cfg_ok = regs[..3] == [Some(ROWS_MASK), Some(COLS_LOW), Some(COLS_HIGH)];
    let idle_ok = regs[3].is_some_and(|v| v & 0x1F == 0) && regs[4].is_some_and(|v| v & 0x0F == 0);
    record(
        t,
        "kbd.probe",
        Some(
            s.online
                && s.resets == 0
                && s.failures == 0
                && s.dropped == 0
                && s.i2c_wakes > 0
                && s.readbacks >= 1
                && cfg_ok
                && idle_ok,
        ),
        format_args!(
            "online {} after {PROBE_MS} ms; resets {}, failed transactions {}, dropped {}, non-matrix {}, readbacks {}; I2C0 line \
             deliveries {} (the #628 path); KP_GPIO1..3 / INT_STAT / KEY_LCK_EC {:02x?}; slowest poll pass {worst} cycles",
            s.online, s.resets, s.failures, s.dropped, s.other_events, s.readbacks, s.i2c_wakes, regs
        ),
    );
}

fn key(t: &mut Tally) {
    if option_env!("LICHEN_KBD_KEY").is_none() {
        return record(t, "kbd.key", None, format_args!("skipped: needs the owner (build with LICHEN_KBD_KEY=1)"));
    }
    if let Err(e) = input::start(None) {
        return record(t, "kbd.key", Some(false), format_args!("start refused: {e:?}"));
    }
    crate::kprintln!("PROMPT press any key on the badge keyboard within {} s", PRESS_MS / 1000);
    let mut got = None;
    spin(PRESS_MS, || {
        got = input::pop();
        got.is_some()
    });
    let s = input::status();
    input::stop();
    let k = got.and_then(|r| if let Raw::Key(k) = r { Some((k.code, k.pressed, k.origin)) } else { None });
    record(
        t,
        "kbd.key",
        Some(k.is_some()),
        format_args!("polled: {k:?}, chip resets {}, dropped {}", s.resets, s.dropped),
    );
}
