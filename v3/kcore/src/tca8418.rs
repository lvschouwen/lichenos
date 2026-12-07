//! The TCA8418 keyboard chip's driver logic (#629), pure: which transactions to run, in which order, and what the
//! answers mean. The I2C master is `i2c.rs`; the kernel glue feeds each finished transaction back into `Kbd::next`.
//! Register numbers and the key-event format are from the TI TCA8418 datasheet (SCPS224); nothing here is ported code.
//!
//! The chip scans the 8 x 10 matrix and debounces in hardware, so there is no debounce logic here: a key edge arrives as
//! one FIFO byte (bit 7 press, bits 6..0 the key number 1..=80).
//!
//! RESET LINE. The chip's reset is the same net as the C6's EN (P4 GPIO12). This driver never drives it: the C6
//! manager (#734) owns that line and may pulse it at any time, which wipes the chip's configuration. `Kbd` finds
//! out the way v2 did, by reading KP_GPIO1 back once a second (a reset chip reads 0, the configured one 0xFF), and
//! then configures it again and releases every key it believed held. A chip held in reset NACKs: the driver retries the
//! configuration every `RETRY_MS` without ever touching the line.
//!
//! INT. The chip's ~INT (net ~INT_KEYBOARD) is wired to carrier header J7 pin 9 only, to no P4 pin on a stock badge.
//! `Kbd::new(false)` therefore polls every `POLL_MS`; `new(true)` waits for `kick` (the interrupt service calls it).
use crate::i2c::{Error, Txn};
use crate::input::{KeyEvent, Origin, Queue};

pub const ADDR: u8 = 0x34;

pub mod reg {
    pub const CFG: u8 = 0x01;
    pub const INT_STAT: u8 = 0x02;
    pub const KEY_LCK_EC: u8 = 0x03;
    pub const KEY_EVENT_A: u8 = 0x04;
    pub const KP_GPIO1: u8 = 0x1D;
    pub const KP_GPIO2: u8 = 0x1E;
    pub const KP_GPIO3: u8 = 0x1F;
}

/// All 8 rows, all 10 columns (KP_GPIO3 holds columns 8 and 9).
pub const ROWS_MASK: u8 = 0xFF;
pub const COLS_LOW: u8 = 0xFF;
pub const COLS_HIGH: u8 = 0x03;
/// CFG: KE_IEN (key events raise ~INT) and OVR_FLOW_IEN. INT_CFG stays 0: ~INT stays low until INT_STAT is cleared.
const CFG_VALUE: u8 = 0x01 | 0x08;
/// INT_STAT is write-1-to-clear: K_INT, GPI_INT, K_LCK_INT, OVR_FLOW_INT.
const INT_CLEAR: u8 = 0x0F;
/// The configuration, in this order: KP_GPIO1 last, so a reset that lands halfway leaves a chip that fails the readback.
const INIT: [(u8, u8); 4] =
    [(reg::KP_GPIO2, COLS_LOW), (reg::KP_GPIO3, COLS_HIGH), (reg::CFG, CFG_VALUE), (reg::KP_GPIO1, ROWS_MASK)];

/// The self-heal readback period (v2 #14).
pub const CHECK_MS: u32 = 1000;
/// Between attempts while the chip does not answer.
pub const RETRY_MS: u32 = 100;
/// The poll period without an INT wire.
pub const POLL_MS: u32 = 10;
/// Highest matrix key number.
pub const KEYS: u8 = 80;
/// Consecutive failed transactions before held keys are released.
const FAIL_RELEASE: u8 = 3;
/// INT_STAT bit 3: OVR_FLOW_INT.
const INT_OVERFLOW: u8 = 0x08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The chip did not answer: configure it again at this time.
    Down(u32),
    /// Write INIT[i].
    Init(u8),
    Idle,
    /// Read the FIFO's event count.
    Count,
    /// Read one FIFO entry; this many are left.
    Drain(u8),
    /// Clear INT_STAT.
    Clear,
    /// Read KP_GPIO1 back.
    Check,
    /// Read INT_STAT (after a drain): the overflow flag says the chip dropped events.
    Status,
}

pub struct Kbd {
    phase: Phase,
    flying: bool,
    kick: bool,
    int_wired: bool,
    online: bool,
    last_check: u32,
    last_poll: u32,
    /// Bit n: key n + 1 is down (as far as the driver has seen).
    held: u128,
    resets: u32,
    failures: u32,
    other: u32,
    /// The chip has been configured at least once: after a failure the readback decides whether it was reset.
    configured: bool,
    /// Failed transactions in a row, and chip resets in a row with no key traffic or good readback between.
    fail_run: u8,
    resets_run: u8,
    readbacks: u32,
    /// After a Clear in INT mode: read the count again, an event may have landed between the count and the clear.
    recheck: bool,
}

/// What the transaction that just finished returned: its first read byte (0 for a write), or why it failed.
pub type Done = Result<u8, Error>;

impl Kbd {
    pub const fn new(int_wired: bool) -> Kbd {
        Kbd {
            // Not Down(0): a Down compare against 0 stalls a service started after 2^31 ms of uptime.
            phase: Phase::Init(0),
            flying: false,
            kick: false,
            int_wired,
            online: false,
            last_check: 0,
            last_poll: 0,
            held: 0,
            resets: 0,
            failures: 0,
            other: 0,
            configured: false,
            fail_run: 0,
            resets_run: 0,
            readbacks: 0,
            recheck: false,
        }
    }
    /// The chip is configured and answering.
    pub const fn online(&self) -> bool {
        self.online
    }
    /// Times the readback found the chip reset (not the first configuration).
    pub const fn resets(&self) -> u32 {
        self.resets
    }
    /// Transactions that failed (NACK, timeout).
    pub const fn failures(&self) -> u32 {
        self.failures
    }
    /// Good once-a-second readbacks (proof the self-heal ran).
    pub const fn readbacks(&self) -> u32 {
        self.readbacks
    }
    /// Two chip resets in a row with no key traffic and no good readback between: the readback may be reading a stuck
    /// SDA as data. True once; the owner clears the bus (`i2c::clear_bus`).
    pub fn take_bus_suspect(&mut self) -> bool {
        let s = self.resets_run >= 2;
        if s {
            self.resets_run = 0;
        }
        s
    }
    /// FIFO entries that were not matrix keys (GPI events: none are wired).
    pub const fn other_events(&self) -> u32 {
        self.other
    }
    /// Nothing in flight, nothing queued to read: the chip's INT_STAT is clear, so a level ~INT line may be re-armed.
    pub const fn idle(&self) -> bool {
        matches!(self.phase, Phase::Idle) && !self.flying && !self.kick
    }
    /// ~INT went low: look at the FIFO.
    pub fn kick(&mut self) {
        self.kick = true;
    }

    /// The next transaction to run, or `None` when there is nothing to do yet. `done` is the result of the transaction
    /// this driver issued last (`None` when it issued none or the bus was never started). Call it whenever the bus is
    /// free; never while a transaction is in flight. `now_ms` is the monotonic millisecond clock.
    pub fn next<const N: usize>(&mut self, now_ms: u32, done: Option<Done>, q: &mut Queue<N>) -> Option<Txn> {
        if let Some(d) = done {
            self.flying = false;
            self.complete(d, now_ms, q);
        }
        if self.flying {
            return None;
        }
        let (bytes, read): (&[u8], usize) = match self.phase {
            Phase::Down(until) if now_ms.wrapping_sub(until) < u32::MAX / 2 => {
                // A chip that was configured: read it back first, it may only have been a glitch.
                self.phase = if self.configured { Phase::Check } else { Phase::Init(0) };
                return self.next(now_ms, None, q);
            }
            Phase::Down(_) => return None,
            Phase::Init(i) => {
                let (r, v) = INIT[i as usize];
                return self.issue(&[r, v], 0);
            }
            Phase::Idle => {
                if !self.int_wired && now_ms.wrapping_sub(self.last_poll) >= POLL_MS {
                    self.kick = true;
                }
                // The readback first when it is due: a serve pass longer than the poll period would otherwise
                // always find the poll due and never run it.
                if now_ms.wrapping_sub(self.last_check) >= CHECK_MS {
                    self.phase = Phase::Check;
                    (&[reg::KP_GPIO1], 1)
                } else if self.kick {
                    self.kick = false;
                    self.last_poll = now_ms;
                    self.phase = Phase::Count;
                    (&[reg::KEY_LCK_EC], 1)
                } else {
                    return None;
                }
            }
            Phase::Status => (&[reg::INT_STAT], 1),
            Phase::Count => (&[reg::KEY_LCK_EC], 1),
            Phase::Drain(_) => (&[reg::KEY_EVENT_A], 1),
            Phase::Clear => return self.issue(&[reg::INT_STAT, INT_CLEAR], 0),
            Phase::Check => (&[reg::KP_GPIO1], 1),
        };
        self.issue(bytes, read)
    }

    fn issue(&mut self, write: &[u8], read: usize) -> Option<Txn> {
        self.flying = true;
        Txn::new(ADDR, write, read)
    }

    fn complete<const N: usize>(&mut self, d: Done, now: u32, q: &mut Queue<N>) {
        let Ok(b) = d else {
            self.failures = self.failures.saturating_add(1);
            self.fail_run = self.fail_run.saturating_add(1);
            // A failed FIFO read may have popped the entry before the bus gave out: that event is gone, possibly a
            // release. Resync the consumer now rather than leave a key held.
            if matches!(self.phase, Phase::Drain(_)) {
                self.release_all(now, q);
                q.flag_overflow();
            }
            // One failure proves nothing (the chip keeps a held key); a run of them means nobody will see its release.
            if self.fail_run >= FAIL_RELEASE {
                self.release_all(now, q);
            }
            self.online = false;
            self.kick = false;
            self.recheck = false;
            self.phase = Phase::Down(now.wrapping_add(RETRY_MS));
            return;
        };
        self.fail_run = 0;
        self.phase = match self.phase {
            Phase::Init(i) if (i as usize) + 1 < INIT.len() => Phase::Init(i + 1),
            Phase::Init(_) => {
                self.online = true;
                self.configured = true;
                self.last_check = now;
                // Anything pressed before the configuration is in the FIFO by now.
                self.kick = true;
                Phase::Idle
            }
            Phase::Count if b & 0x0F > 0 => Phase::Drain(b & 0x0F),
            // Nothing in the FIFO: only a wired ~INT has a flag to look at, and not twice. A poll that finds nothing is
            // one transaction.
            Phase::Count if self.int_wired && !self.recheck => Phase::Status,
            Phase::Count => {
                self.recheck = false;
                Phase::Idle
            }
            Phase::Drain(left) => {
                let more = self.take(b, now, q) && left > 1;
                if more {
                    Phase::Drain(left - 1)
                } else {
                    Phase::Status
                }
            }
            Phase::Status => {
                // OVR_FLOW_INT: the chip's 10-entry FIFO was full and dropped events, releases included.
                if b & INT_OVERFLOW != 0 {
                    self.release_all(now, q);
                    q.flag_overflow();
                }
                Phase::Clear
            }
            // Cleared before the next look, so an event landing after the last count raises ~INT again; in INT mode
            // the count is read once more to catch one that landed in between.
            Phase::Clear if self.int_wired => {
                self.recheck = true;
                Phase::Count
            }
            Phase::Clear => Phase::Idle,
            Phase::Check if b == ROWS_MASK => {
                self.last_check = now;
                self.online = true;
                self.resets_run = 0;
                self.readbacks = self.readbacks.saturating_add(1);
                Phase::Idle
            }
            Phase::Check => {
                // Reads 0, not the row mask: the chip was reset (C6 EN) and forgot its configuration.
                self.resets = self.resets.saturating_add(1);
                self.resets_run = self.resets_run.saturating_add(1);
                self.online = false;
                self.release_all(now, q);
                Phase::Init(0)
            }
            p => p,
        };
    }

    /// One FIFO byte. False when the FIFO turned out empty (the count was stale).
    fn take<const N: usize>(&mut self, b: u8, now: u32, q: &mut Queue<N>) -> bool {
        let (pressed, code) = (b & 0x80 != 0, b & 0x7F);
        if b == 0 {
            return false;
        }
        // Code 0 is not a key (0x80: a press bit with no number, a misread): never index with it.
        if code == 0 || code > KEYS {
            self.other = self.other.saturating_add(1);
            return true;
        }
        self.resets_run = 0;
        let bit = 1u128 << (code - 1);
        self.held = if pressed { self.held | bit } else { self.held & !bit };
        q.push(KeyEvent { code, pressed, origin: Origin::Hand, t_ms: now });
        true
    }

    /// A release for every key believed down, so no consumer keeps one held across a chip reset.
    fn release_all<const N: usize>(&mut self, now: u32, q: &mut Queue<N>) {
        for code in 1..=KEYS {
            if self.held & (1u128 << (code - 1)) != 0 {
                q.push(KeyEvent { code, pressed: false, origin: Origin::Hand, t_ms: now });
            }
        }
        self.held = 0;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::input::Raw;
    use std::collections::VecDeque;
    use std::vec::Vec;

    /// A TCA8418 on a bus: registers, the key FIFO, and "held in reset" (NACKs everything).
    struct Chip {
        regs: [u8; 0x40],
        fifo: VecDeque<u8>,
        in_reset: bool,
        txns: u32,
        /// The count register reports this many more entries than the FIFO holds (a stale count).
        extra: u8,
        /// Reads fail this many times, then work again.
        fail_next: u8,
        /// Every read returns 0 and every write succeeds: SDA stuck low reads as ACK and zeros.
        stuck: bool,
        /// The next FIFO read pops its entry and then fails on the wire.
        lose_event: bool,
        /// An event that lands when INT_STAT is cleared (between the driver's count and its clear).
        late: Option<u8>,
    }
    impl Chip {
        fn new() -> Chip {
            Chip {
                regs: [0; 0x40],
                fifo: VecDeque::new(),
                in_reset: false,
                txns: 0,
                extra: 0,
                fail_next: 0,
                stuck: false,
                lose_event: false,
                late: None,
            }
        }
        /// C6 EN pulsed: the configuration and the FIFO are gone.
        fn reset(&mut self) {
            self.regs = [0; 0x40];
            self.fifo.clear();
        }
        /// A key edge; the chip's FIFO holds 10 entries and flags OVR_FLOW_INT when it drops one.
        fn press(&mut self, b: u8) {
            if self.fifo.len() >= 10 {
                self.regs[reg::INT_STAT as usize] |= 0x08;
            } else {
                self.fifo.push_back(b);
            }
        }
        fn run(&mut self, t: &Txn) -> Done {
            self.txns += 1;
            assert_eq!(t.addr(), ADDR);
            if self.in_reset {
                return Err(Error::Nack);
            }
            if self.fail_next > 0 {
                self.fail_next -= 1;
                return Err(Error::Timeout);
            }
            if self.stuck {
                return Ok(0);
            }
            let w = t.write();
            match (w, t.read_len()) {
                ([r, v], 0) => {
                    self.regs[*r as usize] = *v;
                    if *r == reg::INT_STAT {
                        self.regs[reg::INT_STAT as usize] = 0;
                        if let Some(b) = self.late.take() {
                            self.fifo.push_back(b);
                        }
                    }
                    Ok(0)
                }
                ([r], 1) => Ok(match *r {
                    reg::KEY_LCK_EC => (self.fifo.len() as u8 + self.extra) & 0x0F,
                    reg::KEY_EVENT_A if self.lose_event => {
                        self.lose_event = false;
                        self.fifo.pop_front();
                        return Err(Error::Timeout);
                    }
                    reg::KEY_EVENT_A => self.fifo.pop_front().unwrap_or(0),
                    r => self.regs[r as usize],
                }),
                _ => panic!("unexpected transaction {t:?}"),
            }
        }
    }

    /// Run the driver against the chip from `from` to `to` ms, one transaction per millisecond at most.
    fn drive(k: &mut Kbd, c: &mut Chip, q: &mut Queue<16>, from: u32, to: u32) {
        drive_step(k, c, q, from, to, 1);
    }

    /// As `drive`, but the driver is only called every `step` ms: a serve pass that long.
    fn drive_step(k: &mut Kbd, c: &mut Chip, q: &mut Queue<16>, from: u32, to: u32, step: usize) {
        let mut done = None;
        for ms in (from..to).step_by(step) {
            if let Some(t) = k.next(ms, done.take(), q) {
                done = Some(c.run(&t));
            }
        }
        // hand the last result back so the state settles
        if let Some(d) = done {
            let _ = k.next(to, Some(d), q);
        }
    }

    fn drain(q: &mut Queue<16>) -> Vec<(u8, bool)> {
        core::iter::from_fn(|| q.pop())
            .filter_map(|r| match r {
                Raw::Key(e) => Some((e.code, e.pressed)),
                Raw::Touch(_) => None,
            })
            .collect()
    }

    #[test]
    fn configures_the_chip_with_the_row_mask_last() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        assert!(k.online());
        assert_eq!((c.regs[0x1E], c.regs[0x1F], c.regs[0x01], c.regs[0x1D]), (0xFF, 0x03, 0x09, 0xFF));
    }

    #[test]
    fn a_press_and_a_release_arrive_in_order_with_origin_and_time() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.extend([0x80 | 12, 12]);
        drive(&mut k, &mut c, &mut q, 20, 60);
        assert_eq!(drain(&mut q), [(12, true), (12, false)]);
        assert_eq!(k.other_events(), 0);
    }

    #[test]
    fn the_irq_variant_reads_nothing_until_kicked() {
        let (mut k, mut c, mut q) = (Kbd::new(true), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 30);
        let before = c.txns;
        c.fifo.push_back(0x80 | 5);
        drive(&mut k, &mut c, &mut q, 30, 60);
        assert_eq!((c.txns, q.len()), (before, 0), "no wire, no kick, no reads");
        k.kick();
        drive(&mut k, &mut c, &mut q, 60, 90);
        assert_eq!(drain(&mut q), [(5, true)]);
    }

    #[test]
    fn a_chip_reset_is_found_reconfigured_and_releases_held_keys() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.extend([0x80 | 7, 0x80 | 33]);
        drive(&mut k, &mut c, &mut q, 20, 60);
        assert_eq!(drain(&mut q), [(7, true), (33, true)]);
        c.reset(); // C6 EN pulsed (#734)
        drive(&mut k, &mut c, &mut q, 60, 60 + CHECK_MS + 100);
        assert_eq!(k.resets(), 1);
        assert_eq!(drain(&mut q), [(7, false), (33, false)], "no key stays down across the reset");
        assert_eq!(c.regs[0x1D], 0xFF, "configured again");
        assert!(k.online());
    }

    #[test]
    fn a_chip_held_in_reset_is_retried_slowly_and_never_wins_online() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        c.in_reset = true;
        drive(&mut k, &mut c, &mut q, 0, 1000);
        assert!(!k.online());
        // one attempt per RETRY_MS, not one per call
        assert!(c.txns <= 1000 / RETRY_MS + 1, "{} attempts", c.txns);
        assert!(k.failures() >= 9);
        c.in_reset = false;
        drive(&mut k, &mut c, &mut q, 1000, 1300);
        assert!(k.online());
    }

    #[test]
    fn one_failed_transaction_keeps_the_held_key_a_run_of_them_releases_it() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.push_back(0x80 | 40);
        drive(&mut k, &mut c, &mut q, 20, 40);
        assert_eq!(drain(&mut q), [(40, true)]);
        c.fail_next = 1;
        drive(&mut k, &mut c, &mut q, 40, 400);
        assert_eq!(drain(&mut q), [], "a glitch is not a release");
        assert!(k.online());
        c.in_reset = true;
        drive(&mut k, &mut c, &mut q, 400, 1200);
        assert_eq!(drain(&mut q), [(40, false)]);
    }

    #[test]
    fn a_fifo_read_that_fails_after_the_pop_resyncs_at_once() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.press(0x80 | 7);
        drive(&mut k, &mut c, &mut q, 20, 40);
        assert_eq!(drain(&mut q), [(7, true)]);
        c.fifo.push_back(7); // the release, which the failing read will swallow
        c.lose_event = true;
        drive(&mut k, &mut c, &mut q, 40, 60);
        assert_eq!(drain(&mut q), [(7, false)], "released by the resync, not left held");
        assert!(q.take_overflow());
    }

    #[test]
    fn a_chip_dropping_events_resyncs_the_consumer() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.press(0x80 | 7);
        drive(&mut k, &mut c, &mut q, 20, 40);
        assert_eq!(drain(&mut q), [(7, true)]);
        // a serve stall: twelve edges arrive, the chip keeps ten and flags the overflow
        (1..=12).for_each(|i| c.press(0x80 | (20 + i)));
        drive(&mut k, &mut c, &mut q, 40, 100);
        let got = drain(&mut q);
        assert!(got.contains(&(7, false)), "the key held before the loss is released: {got:?}");
        assert!(q.take_overflow(), "the consumer is told to resync");
    }

    #[test]
    fn the_readback_runs_even_when_a_serve_pass_is_longer_than_the_poll_period() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive_step(&mut k, &mut c, &mut q, 0, 60, 6);
        c.reset();
        drive_step(&mut k, &mut c, &mut q, 60, 60 + CHECK_MS + 100, 6);
        assert_eq!(k.resets(), 1, "the starved readback never found the reset");
        assert_eq!(c.regs[0x1D], 0xFF);
    }

    #[test]
    fn a_stuck_bus_reading_zeros_is_flagged_as_suspect() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        assert!(!k.take_bus_suspect());
        c.stuck = true;
        drive(&mut k, &mut c, &mut q, 20, 20 + 3 * CHECK_MS);
        assert!(k.resets() >= 2);
        assert!(k.take_bus_suspect());
        assert!(!k.take_bus_suspect(), "once per suspicion");
    }

    #[test]
    fn a_good_readback_is_counted() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, CHECK_MS + 50);
        assert_eq!((k.readbacks(), k.resets()), (1, 0));
    }

    #[test]
    fn an_event_landing_before_the_clear_is_still_read_in_int_mode() {
        let (mut k, mut c, mut q) = (Kbd::new(true), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.push_back(0x80 | 5);
        c.late = Some(5); // the release lands as INT_STAT is cleared
        k.kick();
        drive(&mut k, &mut c, &mut q, 20, 80);
        assert_eq!(drain(&mut q), [(5, true), (5, false)], "no second kick was needed");
    }

    #[test]
    fn a_service_started_after_two_to_the_31_ms_still_configures_at_once() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        let t0 = u32::MAX / 2 + 5;
        let mut done = None;
        for i in 0..40u32 {
            if let Some(t) = k.next(t0 + i, done.take(), &mut q) {
                done = Some(c.run(&t));
            }
        }
        assert!(k.online());
    }

    #[test]
    fn an_idle_poll_is_one_read_and_nothing_else() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        let before = c.txns;
        drive(&mut k, &mut c, &mut q, 20, 120);
        // 100 ms at one poll per POLL_MS, one read each, no INT_STAT writes
        assert!(c.txns - before <= 100 / POLL_MS + 1, "{} transactions", c.txns - before);
    }

    #[test]
    fn non_matrix_entries_are_counted_and_not_queued() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.extend([0x80 | 97, 0x80 | 81]);
        drive(&mut k, &mut c, &mut q, 20, 60);
        assert_eq!((k.other_events(), q.len()), (2, 0));
    }

    #[test]
    fn a_stale_count_stops_the_drain_at_an_empty_fifo() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.push_back(0x80 | 9);
        c.extra = 3; // the count says four, the FIFO holds one
        drive(&mut k, &mut c, &mut q, 20, 60);
        assert_eq!(drain(&mut q), [(9, true)]);
        assert_eq!(k.other_events(), 0, "the empty bytes ended the drain, they were not counted as entries");
        assert!(k.online());
    }

    #[test]
    fn a_press_bit_with_no_key_number_is_not_a_key() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        drive(&mut k, &mut c, &mut q, 0, 20);
        c.fifo.extend([0x80, 0x80 | 4]);
        drive(&mut k, &mut c, &mut q, 20, 60);
        assert_eq!(drain(&mut q), [(4, true)]);
        assert_eq!(k.other_events(), 1);
        // and nothing is held under a phantom bit: a reset releases exactly the real key
        c.reset();
        drive(&mut k, &mut c, &mut q, 60, 60 + CHECK_MS + 100);
        assert_eq!(drain(&mut q), [(4, false)]);
    }

    #[test]
    fn the_clock_wrapping_does_not_stall_the_retry() {
        let (mut k, mut c, mut q) = (Kbd::new(false), Chip::new(), Queue::<16>::new());
        c.in_reset = true;
        let t0 = u32::MAX - 150;
        let mut done = None;
        for i in 0..400u32 {
            let now = t0.wrapping_add(i);
            if let Some(t) = k.next(now, done.take(), &mut q) {
                done = Some(c.run(&t));
            }
            if i == 200 {
                c.in_reset = false;
            }
        }
        assert!(k.online());
    }
}
