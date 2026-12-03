//! DCS command transport over the DSI host's generic interface, in LP (escape) mode: short and long writes, and
//! reads with a bus turn-around (BTA). Ported from ESP-IDF v6.1 `mipi_dsi_hal_host_gen_write_dcs_command` and
//! `mipi_dsi_hal_host_gen_read_short_packet` (Apache-2.0), with every FIFO and completion wait bounded (IDF spins).
use super::regs::*;
use super::{modify, wait_until, Hw};

/// DSI data types (MIPI DSI 1.3 table 16).
pub const DT_DCS_SHORT_WRITE_0: u8 = 0x05;
pub const DT_DCS_SHORT_WRITE_1: u8 = 0x15;
pub const DT_DCS_READ_0: u8 = 0x06;
pub const DT_DCS_LONG_WRITE: u8 = 0x39;
pub const DT_SET_MAX_RETURN: u8 = 0x37;

/// The largest payload (command byte + parameters) a long write carries here; the BONO table's longest entry is
/// well below it.
pub const MAX_PAYLOAD: usize = 128;
/// A read returns at most this many bytes here (RDDID: 3).
pub const MAX_READ: usize = 4;
/// The most words one drain of the read FIFO takes: far above anything a DCS answer holds, a bound only.
pub const MAX_DRAIN: usize = 64;

/// Bounds: a FIFO slot 5 ms, a command's completion 20 ms in command mode (a 64-byte LP packet at ~18 MHz escape
/// clock is under 1 ms), a read with its BTA 50 ms.
pub const FIFO_US: u64 = 5_000;
pub const DONE_CMD_MODE_US: u64 = 20_000;
pub const READ_US: u64 = 50_000;

/// One packet as the host takes it: the payload words for `gen_pld_data` (long writes only), then `gen_hdr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub hdr: u32,
    pub words: [u32; MAX_PAYLOAD / 4],
    pub n_words: usize,
}

/// `gen_hdr` for virtual channel 0.
pub const fn header(dt: u8, msb: u8, lsb: u8) -> u32 {
    ((msb as u32) << 16) | ((lsb as u32) << 8) | dt as u32
}

/// IDF's packing: no parameter is a short write 0 (cmd in the low header byte), one parameter a short write 1 (the
/// parameter in the high byte; the vendor commands B4/BC/CC too), more a long write with `[cmd, p0, p1, ...]` packed
/// little-endian into words and the byte count in the header. `None` above `MAX_PAYLOAD`.
pub fn encode(cmd: u8, params: &[u8]) -> Option<Packet> {
    let n = 1 + params.len();
    let mut p = Packet { hdr: 0, words: [0; MAX_PAYLOAD / 4], n_words: 0 };
    match params {
        [] => p.hdr = header(DT_DCS_SHORT_WRITE_0, 0, cmd),
        [a] => p.hdr = header(DT_DCS_SHORT_WRITE_1, *a, cmd),
        _ if n > MAX_PAYLOAD => return None,
        _ => {
            for (i, b) in core::iter::once(&cmd).chain(params).enumerate() {
                p.words[i / 4] |= (*b as u32) << (8 * (i % 4));
            }
            p.n_words = n.div_ceil(4);
            p.hdr = header(DT_DCS_LONG_WRITE, (n >> 8) as u8, n as u8);
        }
    }
    Some(p)
}

/// Bytes of the read FIFO words, little-endian, at most `want`.
pub fn unpack(words: &[u32], want: usize, out: &mut [u8; MAX_READ]) -> usize {
    let mut n = 0;
    for w in words {
        for i in 0..4 {
            if n < want.min(MAX_READ) {
                out[n] = (w >> (8 * i)) as u8;
                n += 1;
            }
        }
    }
    n
}

/// What one transfer left in the error words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Errs {
    pub st0: u32,
    pub st1: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DcsFail {
    /// A FIFO stayed full: the `cmd_pkt_status` word.
    Fifo(u32),
    /// The command did not leave the FIFOs in time.
    Done(u32),
    /// More than `MAX_PAYLOAD`.
    TooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sent {
    pub us: u64,
    pub errs: Errs,
}

fn not_full(hw: &mut impl Hw, bit: u32) -> Result<(), DcsFail> {
    wait_until(hw, CMD_PKT_STATUS, FIFO_US, |s| s & bit == 0).map(|_| ()).map_err(|(_, s)| DcsFail::Fifo(s))
}

fn errs(hw: &mut impl Hw) -> Errs {
    Errs { st0: hw.read(INT_ST0), st1: hw.read(INT_ST1) }
}

/// One DCS write, then wait until both the command and the write-payload FIFO are empty (`done_us`: 20 ms in
/// command mode, longer in video mode where LP commands only go out in blanking).
pub fn write(hw: &mut impl Hw, cmd: u8, params: &[u8], done_us: u64) -> Result<Sent, DcsFail> {
    let p = encode(cmd, params).ok_or(DcsFail::TooLong)?;
    let t0 = hw.now_us().unwrap_or(0);
    for w in &p.words[..p.n_words] {
        not_full(hw, GEN_PLD_W_FULL)?;
        hw.write(GEN_PLD_DATA, *w);
    }
    not_full(hw, GEN_CMD_FULL)?;
    hw.write(GEN_HDR, p.hdr);
    let empty = GEN_CMD_EMPTY | GEN_PLD_W_EMPTY;
    wait_until(hw, CMD_PKT_STATUS, done_us, |s| s & empty == empty).map_err(|(_, s)| DcsFail::Done(s))?;
    let us = hw.now_us().unwrap_or(t0).saturating_sub(t0);
    Ok(Sent { us, errs: errs(hw) })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    pub bytes: [u8; MAX_READ],
    pub n: usize,
    pub us: u64,
    pub errs: Errs,
    /// Words left in the read FIFO before this read started (a late answer to an earlier one), drained and dropped.
    pub stale: usize,
    /// Words of this answer after the first two (the read keeps two words, 8 bytes, of which the first `MAX_READ`
    /// are used), drained and dropped so the next read starts empty.
    pub extra: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadFail {
    /// `cmd_pkt_status` at the end.
    pub status: u32,
    /// The host's LP receive timeout fired (no answer after the BTA).
    pub lp_rx_timeout: bool,
    pub us: u64,
    pub errs: Errs,
    /// A FIFO stayed full before anything was sent.
    pub fifo: bool,
    /// As `Read::stale`.
    pub stale: usize,
}

/// A DCS read (DT 0x06) of `len` bytes: Set Maximum Return Packet Size first, command mode, BTA on, receive on VC 0;
/// then wait for the answer in the read FIFO, aborting on the host's LP receive timeout and after `READ_US` in any
/// case. `bta_en` goes back off afterwards, so the write path stays the one v2 ran (which never read).
/// The read FIFO is drained before (a late answer to an earlier read is counted as `stale`, never credited to this
/// command) and to empty after a successful read, as IDF does (an over-long answer is counted as `extra`).
pub fn read(hw: &mut impl Hw, cmd: u8, len: usize) -> Result<Read, ReadFail> {
    let t0 = hw.now_us().unwrap_or(0);
    let r = read_inner(hw, cmd, len.min(MAX_READ), t0);
    modify(hw, PCKHDL_CFG, BTA_EN, 0);
    r
}

/// Read and drop up to `MAX_DRAIN` words; how many there were.
fn drain(hw: &mut impl Hw) -> usize {
    let mut n = 0;
    while n < MAX_DRAIN && hw.read(CMD_PKT_STATUS) & GEN_PLD_R_EMPTY == 0 {
        hw.read(GEN_PLD_DATA);
        n += 1;
    }
    n
}

fn read_inner(hw: &mut impl Hw, cmd: u8, len: usize, t0: u64) -> Result<Read, ReadFail> {
    let stale = drain(hw);
    let fifo_fail = |s| ReadFail { status: s, lp_rx_timeout: false, us: 0, errs: Errs::default(), fifo: true, stale };
    not_full(hw, GEN_CMD_FULL).map_err(|e| fifo_fail(if let DcsFail::Fifo(s) = e { s } else { 0 }))?;
    hw.write(GEN_HDR, header(DT_SET_MAX_RETURN, 0, len as u8));
    hw.write(MODE_CFG, 1);
    modify(hw, PCKHDL_CFG, 0, BTA_EN);
    modify(hw, GEN_VCID, 3, 0);
    not_full(hw, GEN_CMD_FULL).map_err(|e| fifo_fail(if let DcsFail::Fifo(s) = e { s } else { 0 }))?;
    hw.write(GEN_HDR, header(DT_DCS_READ_0, 0, cmd));
    // Done when the answer is in the read FIFO, or the host's LP receive timeout fired (no answer after the BTA).
    let (mut e, mut status) = (Errs::default(), 0);
    let r = super::poll(hw, READ_US, |hw| {
        status = hw.read(CMD_PKT_STATUS);
        e.st1 |= hw.read(INT_ST1);
        status & (GEN_RD_CMD_BUSY | GEN_PLD_R_EMPTY) == 0 || e.st1 & TO_LP_RX != 0
    });
    e.st0 |= hw.read(INT_ST0);
    let us = hw.now_us().unwrap_or(t0).saturating_sub(t0);
    let lp_rx_timeout = e.st1 & TO_LP_RX != 0;
    if r.is_err() || lp_rx_timeout || status & GEN_PLD_R_EMPTY != 0 {
        return Err(ReadFail { status, lp_rx_timeout, us, errs: e, fifo: false, stale });
    }
    let mut words = [0u32; MAX_READ / 4 + 1];
    let mut k = 0;
    let mut s = status;
    // Keep what fits, then drain the rest of an over-long answer so the next read starts empty.
    while s & GEN_PLD_R_EMPTY == 0 && k < words.len() {
        words[k] = hw.read(GEN_PLD_DATA);
        k += 1;
        s = hw.read(CMD_PKT_STATUS);
    }
    let extra = drain(hw);
    let mut bytes = [0u8; MAX_READ];
    let n = unpack(&words[..k], len, &mut bytes);
    Ok(Read { bytes, n, us, errs: e, stale, extra })
}

/// Whether an RDDCOLMOD answer says RGB565 on the video interface: bits 6:4 (the DPI format) = 101. The ST7703
/// answers 0x50 to COLMOD 0x55 over DSI video (bench 2026-12-03: it keeps no DBI format), so only that field counts.
pub const fn colmod_is_rgb565(b: u8) -> bool {
    b & 0x70 == 0x50
}

#[cfg(test)]
mod colmod_tests {
    use super::colmod_is_rgb565;

    #[test]
    fn only_the_dpi_field_is_judged() {
        assert!(colmod_is_rgb565(0x50)); // what the panel answers
        assert!(colmod_is_rgb565(0x55)); // what was written
        assert!(!colmod_is_rgb565(0x77)); // 24 bpp
        assert!(!colmod_is_rgb565(0x66)); // 18 bpp
        assert!(!colmod_is_rgb565(0x05)); // DBI field only
    }
}
