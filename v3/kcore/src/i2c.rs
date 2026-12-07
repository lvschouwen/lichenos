//! I2C master, the pure half (#629): what a transaction becomes in the controller's command registers, the bus timing,
//! and the transfer state machine. The registers themselves are `platform/esp32p4/src/i2c.rs`; this file has no MMIO,
//! so the same plan runs against a simulated chip in the host tests.
//!
//! A transfer never blocks: `Xfer::start` hands the plan to the hardware, and the owner's pass asks `Xfer::events`
//! (what the controller raised) and `Xfer::tick` (the deadline) until one of them ends it. Every transfer has a
//! deadline of its own, so a held bus costs the transfer, not core 0's loop.

/// The controller's FIFO depth in either direction.
pub const FIFO_LEN: usize = 32;
/// Payload bytes after the address in one transaction's write phase (the register number and its value, mostly).
pub const MAX_WRITE: usize = 8;
/// Bytes read back in one transaction.
pub const MAX_READ: usize = 16;
/// The controller's command slots.
pub const CMDS: usize = 8;

/// COMD opcodes (`i2c_ll.h` I2C_LL_CMD_*).
const OP_WRITE: u32 = 1;
const OP_STOP: u32 = 2;
const OP_READ: u32 = 3;
const OP_RSTART: u32 = 6;

/// A COMD word: BYTE_NUM [7:0], ACK_CHECK_EN bit 8, ACK_EXP bit 9, ACK_VALUE bit 10, OPCODE [13:11].
const fn cmd(op: u32, bytes: u32, ack_check: bool, nack: bool) -> u32 {
    bytes | (ack_check as u32) << 8 | (nack as u32) << 10 | op << 11
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The address or a data byte was not acknowledged: nothing there, or the chip is held in reset.
    Nack,
    /// The controller's own SCL timeout, or this transfer's deadline: the bus is held or the clock is stretched.
    Timeout,
    /// Another master, or a stuck SDA, took the bus.
    ArbLost,
    /// A transfer is already running.
    Busy,
    /// The transaction does not fit the FIFOs or the command slots (`Txn::new` refuses these first).
    Size,
}

/// One bus transaction: an optional write phase, then an optional read phase after a repeated start. With neither it
/// is a probe: the address alone, acknowledged or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Txn {
    addr: u8,
    wr: [u8; MAX_WRITE],
    wr_len: u8,
    rd_len: u8,
}

impl Txn {
    /// `addr` is the 7-bit address. `None` when it is not 7 bits or a phase is over its limit.
    pub fn new(addr: u8, write: &[u8], read_len: usize) -> Option<Txn> {
        if addr > 0x7F || write.len() > MAX_WRITE || read_len > MAX_READ {
            return None;
        }
        let mut wr = [0u8; MAX_WRITE];
        wr[..write.len()].copy_from_slice(write);
        Some(Txn { addr, wr, wr_len: write.len() as u8, rd_len: read_len as u8 })
    }
    pub const fn addr(&self) -> u8 {
        self.addr
    }
    pub fn write(&self) -> &[u8] {
        &self.wr[..self.wr_len as usize]
    }
    pub const fn read_len(&self) -> usize {
        self.rd_len as usize
    }
    /// Bytes on the wire including addresses, for the deadline.
    const fn wire_bytes(&self) -> u32 {
        let w = if self.wr_len > 0 || self.rd_len == 0 { 1 + self.wr_len as u32 } else { 0 };
        let r = if self.rd_len > 0 { 1 + self.rd_len as u32 } else { 0 };
        w + r
    }
}

/// What the controller is loaded with for a `Txn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub cmds: [u32; CMDS],
    pub n_cmds: usize,
    /// TX FIFO bytes, address bytes included.
    pub tx: [u8; FIFO_LEN],
    pub n_tx: usize,
}

struct PlanBuilder(Plan);
impl PlanBuilder {
    fn cmd(&mut self, c: u32) {
        self.0.cmds[self.0.n_cmds] = c;
        self.0.n_cmds += 1;
    }
    fn byte(&mut self, b: u8) {
        self.0.tx[self.0.n_tx] = b;
        self.0.n_tx += 1;
    }
}

/// The command list and TX bytes of `t`: START, the write phase (address + payload, each byte's ACK checked), a
/// repeated START and the read address when both phases exist, the reads (every byte ACKed but the last, which gets a
/// NACK), STOP. The first RSTART command is the START: the controller has no other.
pub fn plan(t: &Txn) -> Plan {
    let mut b = PlanBuilder(Plan { cmds: [0; CMDS], n_cmds: 0, tx: [0; FIFO_LEN], n_tx: 0 });
    b.cmd(cmd(OP_RSTART, 0, false, false));
    if t.wr_len > 0 || t.rd_len == 0 {
        b.cmd(cmd(OP_WRITE, 1 + t.wr_len as u32, true, false));
        b.byte(t.addr << 1);
        t.write().iter().for_each(|&x| b.byte(x));
        if t.rd_len > 0 {
            b.cmd(cmd(OP_RSTART, 0, false, false));
        }
    }
    if t.rd_len > 0 {
        b.cmd(cmd(OP_WRITE, 1, true, false));
        b.byte(t.addr << 1 | 1);
        if t.rd_len > 1 {
            b.cmd(cmd(OP_READ, t.rd_len as u32 - 1, false, false));
        }
        b.cmd(cmd(OP_READ, 1, false, true));
    }
    b.cmd(cmd(OP_STOP, 0, false, false));
    b.0
}

/// The controller's bus timing in its own units (`i2c_ll_master_cal_bus_clk`, IDF 6.1): periods are counted in the
/// divided source clock, and the register for each is this value minus one where IDF subtracts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub clkm_div: u32,
    pub scl_low: u32,
    pub scl_high: u32,
    pub scl_wait_high: u32,
    pub sda_hold: u32,
    pub sda_sample: u32,
    pub setup: u32,
    pub hold: u32,
    /// The controller's SCL timeout, as a power of two of source clocks (about 20 ms).
    pub tout: u32,
}

/// `None` for a bus clock the controller cannot make from this source: a divider past 256, a half period under 8 source
/// clocks (the sample point would fall outside the high period), or one the 9-bit period registers cannot count.
pub fn timing(src_hz: u32, bus_hz: u32) -> Option<Timing> {
    if bus_hz == 0 || src_hz < bus_hz * 16 {
        return None;
    }
    let clkm_div = src_hz / (bus_hz * 1024) + 1;
    let half = src_hz / clkm_div / bus_hz / 2;
    let wait_high = if bus_hz >= 80_000 { (half / 2).checked_sub(2)? } else { half / 4 };
    let high = half - wait_high;
    let (hold, sample) = (half / 4, half / 2);
    // The hardware's own assumption (IDF asserts it): wait-high < sample < high.
    if clkm_div > 256 || half > 0x1FF || !(wait_high < sample && sample < high) || hold == 0 {
        return None;
    }
    // IDF's default SCL wait, 20 ms (`i2c_ll_calculate_timeout_us_to_reg_val`): a slave may stretch the clock that long.
    let tout = 32 - (src_hz / 1_000_000 * 20_000).leading_zeros();
    Some(Timing {
        clkm_div,
        scl_low: half,
        scl_high: high,
        scl_wait_high: wait_high,
        sda_hold: hold,
        sda_sample: sample,
        setup: half,
        hold: half,
        tout: tout.min(0x1F),
    })
}

/// What the controller raised, from its raw interrupt word (the platform maps the bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Events {
    pub nack: bool,
    pub timeout: bool,
    pub arb_lost: bool,
    pub complete: bool,
}

/// The transfer state machine: one transaction at a time, ended by the controller's events or by its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xfer {
    /// The deadline (microseconds) of the running transfer, `None` when idle.
    deadline_us: Option<u64>,
    read_len: u8,
}

impl Default for Xfer {
    fn default() -> Self {
        Self::new()
    }
}

/// The time a transfer may take: its wire time twice over (9 bit times a byte, start and stop 2 more) plus 1 ms
/// of slack. The controller's own SCL timeout (`Timing::tout`, about 26 ms) is a backstop only: this deadline, about
/// 1.2 ms for a 4-byte transaction at 400 kHz, always fires first.
pub const fn budget_us(t: &Txn, bus_hz: u32) -> u64 {
    (2 * (9 * t.wire_bytes() as u64 + 4) * 1_000_000) / bus_hz as u64 + 1_000
}

impl Xfer {
    pub const fn new() -> Self {
        Xfer { deadline_us: None, read_len: 0 }
    }
    pub const fn busy(&self) -> bool {
        self.deadline_us.is_some()
    }
    /// Bytes to read from the RX FIFO once the transfer completed.
    pub const fn read_len(&self) -> usize {
        self.read_len as usize
    }
    /// Take the bus for `t`. `Err(Busy)` while a transfer runs: the caller must wait for its end first.
    pub fn start(&mut self, t: &Txn, now_us: u64, bus_hz: u32) -> Result<(), Error> {
        if self.busy() {
            return Err(Error::Busy);
        }
        self.deadline_us = Some(now_us + budget_us(t, bus_hz));
        self.read_len = t.rd_len;
        Ok(())
    }
    /// The controller raised `ev`: the transfer's end if any of them ends it. Errors outrank completion (a NACK is
    /// followed by the controller's completion, and the transfer failed).
    pub fn events(&mut self, ev: Events) -> Option<Result<(), Error>> {
        if !self.busy() {
            return None;
        }
        let r = if ev.nack {
            Err(Error::Nack)
        } else if ev.arb_lost {
            Err(Error::ArbLost)
        } else if ev.timeout {
            Err(Error::Timeout)
        } else if ev.complete {
            Ok(())
        } else {
            return None;
        };
        self.deadline_us = None;
        Some(r)
    }
    /// The deadline passed with no event: the transfer ends as a timeout.
    pub fn tick(&mut self, now_us: u64) -> Option<Result<(), Error>> {
        match self.deadline_us {
            Some(d) if now_us >= d => {
                self.deadline_us = None;
                Some(Err(Error::Timeout))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn op(c: u32) -> u32 {
        c >> 11 & 7
    }
    fn n(c: u32) -> u32 {
        c & 0xFF
    }

    #[test]
    fn probe_is_the_address_alone() {
        let p = plan(&Txn::new(0x34, &[], 0).unwrap());
        assert_eq!(p.n_cmds, 3);
        assert_eq!([op(p.cmds[0]), op(p.cmds[1]), op(p.cmds[2])], [OP_RSTART, OP_WRITE, OP_STOP]);
        assert_eq!((n(p.cmds[1]), p.cmds[1] >> 8 & 1), (1, 1), "one byte, its ACK checked");
        assert_eq!(&p.tx[..p.n_tx], &[0x68]);
    }

    #[test]
    fn write_carries_the_payload_behind_the_address() {
        let p = plan(&Txn::new(0x34, &[0x1D, 0xFF], 0).unwrap());
        assert_eq!(p.n_cmds, 3);
        assert_eq!(n(p.cmds[1]), 3);
        assert_eq!(&p.tx[..p.n_tx], &[0x68, 0x1D, 0xFF]);
    }

    #[test]
    fn register_read_restarts_and_nacks_the_last_byte() {
        let p = plan(&Txn::new(0x34, &[0x04], 3).unwrap());
        let ops: Vec<u32> = p.cmds[..p.n_cmds].iter().map(|&c| op(c)).collect();
        assert_eq!(ops, [OP_RSTART, OP_WRITE, OP_RSTART, OP_WRITE, OP_READ, OP_READ, OP_STOP]);
        assert_eq!(&p.tx[..p.n_tx], &[0x68, 0x04, 0x69]);
        // two ACKed reads, then one NACKed (ACK_VALUE bit 10)
        assert_eq!((n(p.cmds[4]), p.cmds[4] >> 10 & 1), (2, 0));
        assert_eq!((n(p.cmds[5]), p.cmds[5] >> 10 & 1), (1, 1));
    }

    #[test]
    fn single_byte_read_is_one_nacked_read() {
        let p = plan(&Txn::new(0x34, &[0x03], 1).unwrap());
        assert_eq!(p.n_cmds, 6);
        assert_eq!((op(p.cmds[4]), n(p.cmds[4]), p.cmds[4] >> 10 & 1), (OP_READ, 1, 1));
    }

    #[test]
    fn read_only_has_no_write_phase() {
        let p = plan(&Txn::new(0x76, &[], 2).unwrap());
        assert_eq!(&p.tx[..p.n_tx], &[0xED]);
        assert_eq!(p.n_cmds, 5);
    }

    #[test]
    fn the_largest_transaction_fits_the_slots_and_the_fifo() {
        let p = plan(&Txn::new(0x7F, &[0; MAX_WRITE], MAX_READ).unwrap());
        assert!(p.n_cmds <= CMDS && p.n_tx <= FIFO_LEN);
    }

    #[test]
    fn oversized_or_wide_addresses_are_refused() {
        assert!(Txn::new(0x80, &[], 0).is_none());
        assert!(Txn::new(0x34, &[0; MAX_WRITE + 1], 0).is_none());
        assert!(Txn::new(0x34, &[], MAX_READ + 1).is_none());
    }

    #[test]
    fn timing_at_400k_from_the_crystal() {
        let t = timing(40_000_000, 400_000).unwrap();
        assert_eq!(
            (t.clkm_div, t.scl_low, t.scl_wait_high, t.scl_high, t.sda_hold, t.sda_sample),
            (1, 50, 23, 27, 12, 25)
        );
        assert!(t.scl_wait_high < t.sda_sample && t.sda_sample < t.scl_high);
    }

    #[test]
    fn timing_keeps_its_ordering_for_every_standard_clock() {
        for hz in [10_000, 50_000, 100_000, 200_000, 400_000, 1_000_000] {
            if let Some(t) = timing(40_000_000, hz) {
                assert!(t.scl_wait_high < t.sda_sample && t.sda_sample < t.scl_high, "{hz}");
                assert!(t.tout <= 0x1F && t.scl_low <= 0x1FF);
                // the bus clock lands within 15 % of the request
                let f = 40_000_000 / t.clkm_div / (t.scl_low + t.scl_high + t.scl_wait_high);
                assert!(f.abs_diff(hz) * 100 / hz < 15, "{hz}: {f}");
            }
        }
    }

    #[test]
    fn the_scl_timeout_is_about_20_ms_like_idf() {
        // 2^20 source clocks at 40 MHz = 26 ms; 2^19 would be 13 ms
        assert_eq!(timing(40_000_000, 400_000).unwrap().tout, 20);
        assert_eq!(timing(40_000_000, 100_000).unwrap().tout, 20);
    }

    #[test]
    fn impossible_clocks_are_refused() {
        assert!(timing(40_000_000, 0).is_none());
        assert!(timing(1_000_000, 400_000).is_none());
        assert!(timing(40_000_000, 3_000_000).is_none());
    }

    fn t() -> Txn {
        Txn::new(0x34, &[0x03], 1).unwrap()
    }

    #[test]
    fn a_completed_transfer_ends_once() {
        let mut x = Xfer::new();
        x.start(&t(), 0, 400_000).unwrap();
        assert_eq!(x.events(Events::default()), None);
        assert_eq!(x.events(Events { complete: true, ..Default::default() }), Some(Ok(())));
        assert!(!x.busy());
        assert_eq!(x.events(Events { complete: true, ..Default::default() }), None, "nothing to end");
    }

    #[test]
    fn a_nack_outranks_the_completion_that_follows_it() {
        let mut x = Xfer::new();
        x.start(&t(), 0, 400_000).unwrap();
        let ev = Events { nack: true, complete: true, ..Default::default() };
        assert_eq!(x.events(ev), Some(Err(Error::Nack)));
    }

    #[test]
    fn a_second_start_is_refused_while_busy() {
        let mut x = Xfer::new();
        x.start(&t(), 0, 400_000).unwrap();
        assert_eq!(x.start(&t(), 1, 400_000), Err(Error::Busy));
    }

    #[test]
    fn a_silent_controller_times_out_at_the_deadline() {
        let mut x = Xfer::new();
        x.start(&t(), 1_000, 400_000).unwrap();
        let end = 1_000 + budget_us(&t(), 400_000);
        assert_eq!(x.tick(end - 1), None);
        assert_eq!(x.tick(end), Some(Err(Error::Timeout)));
        assert!(!x.busy());
        assert!(x.start(&t(), end, 400_000).is_ok(), "the bus is free again");
    }

    #[test]
    fn the_budget_grows_with_the_wire_time_and_shrinks_with_the_clock() {
        let big = Txn::new(0x34, &[0; 8], 16).unwrap();
        assert!(budget_us(&big, 400_000) > budget_us(&t(), 400_000));
        assert!(budget_us(&t(), 100_000) > budget_us(&t(), 400_000));
    }
}
