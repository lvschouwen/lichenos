//! The SX1262 (Ra-01SH) driver (#637): the chip's command sequences over a [`Bus`] (the kernel's pins, or a fake chip in the
//! tests), and [`Service`], which runs the radio for [`LoraPath`]. Pure of registers; nothing here knows the time but what
//! it is given.
//!
//! **What it sends.** Only a frame `LoraPath::next_job` handed out, which the host's mode, the hardware state and the airtime
//! meter allowed. Bring-up and receiving never issue SetTx and never raise TXEN; TXEN is high only between SetTx and the end
//! of that frame, and every end (done, timeout, fault, mode off) lowers it.
//!
//! **On-air settings.** The mesh's are shared with every peer, so most are fixed: sync word 0x12, preamble 16, explicit header,
//! CRC. The carrier, bandwidth, spreading factor, coding rate and power are the [`RadioParams`] in force (#936): 869.618 MHz,
//! 62.5 kHz, SF7, CR 4/5, 22 dBm until the host asks for a preset the band plan allows; a change reconfigures the chip in
//! standby from the receiving state only, never while a frame is queued or on air. Board: crystal (no TCXO), DC-DC, over-current 140 mA, boosted
//! receive gain, TXEN on a GPIO (DIO2 is not the RF switch), BUSY and DIO1 wired. Register and command numbers: the SX1261/2
//! datasheet (chapters 9, 13 and the known limitations of chapter 15).
//!
//! **Band sweep (#954).** From the receiving state only: for each step standby, carrier, receive, and [`SETTLE_US`] after
//! SetRx the mean of a few instantaneous levels (SF5 at 15.625 kHz: the spreading factor sets how soon the chip has a level).
//! One step per pass, so a mode switched off or a session that ended stops it between two
//! steps, and no step starts after [`SWEEP_LIMIT_MS`] (the radio is back a few ms after that at the latest). It issues no SetTx and leaves TXEN low, and every end goes through
//! [`reconfigure`] (the parameters in force), the sleep of a mode that is off, or a fault's reset.
//! Datasheet rev. 1.2: GetRssiInst is 0x15, answers status then level (-v / 2 dBm) and is valid in receive only (13.5.4,
//! table 13-81); the 15.63 kHz bandwidth is code 0x01 (table 13-48); the bring-up's image calibration 0xD7, 0xDB covers 863 to
//! 870 MHz (table 9-2), so a sweep inside the band plan needs none of its own. It states no settling time for the level:
//! measured on the badge (#954), GetRssiInst answers 255 until about two symbols after SetRx (first level at 5 ms for SF5
//! and 18 ms for SF7 at 15.625 kHz, the same every run).
use crate::lora::{Job, LoraPath};
use lichen_link::airtime::{PREAMBLE, frame_airtime_us, low_data_rate};
use lichen_link::lora::{
    FRAME_MAX, RadioMode, RadioParams, RadioState, SWEEP_LIMIT_MS, SWEEP_NO_LEVEL, SweepPlan, SweepRefusal,
};

/// The synthesizer word for a carrier in kHz (32 MHz / 2^25 per step), computed exactly in integers (#637, the rule carried
/// over from #370: floats drift). The band plan keeps the carrier under 1 GHz, so the word fits 32 bits.
pub const fn frf(freq_khz: u32) -> u32 {
    (((freq_khz as u64 * 1000) << 25) / 32_000_000) as u32
}
/// The word of the default carrier, 869.618 MHz.
pub const FRF: u32 = (((869_618_000u64) << 25) / 32_000_000) as u32;

/// The chip's bandwidth code, `None` for a bandwidth this driver does not set.
fn bandwidth_code(bw_hz: u32) -> Option<u8> {
    match bw_hz {
        62_500 => Some(0x03),
        125_000 => Some(0x04),
        250_000 => Some(0x05),
        _ => None,
    }
}
const SYNC_WORD: [u8; 2] = [0x14, 0x24];

const SET_SLEEP: u8 = 0x84;
const SET_STANDBY: u8 = 0x80;
const SET_TX: u8 = 0x83;
const SET_RX: u8 = 0x82;
const SET_REGULATOR: u8 = 0x96;
const CALIBRATE: u8 = 0x89;
const CALIBRATE_IMAGE: u8 = 0x98;
const SET_PACKET_TYPE: u8 = 0x8A;
const SET_RF_FREQUENCY: u8 = 0x86;
const SET_PA_CONFIG: u8 = 0x95;
const SET_TX_PARAMS: u8 = 0x8E;
const SET_BUFFER_BASE: u8 = 0x8F;
const SET_MODULATION: u8 = 0x8B;
const SET_PACKET: u8 = 0x8C;
const SET_DIO_IRQ: u8 = 0x08;
const GET_IRQ: u8 = 0x12;
const CLEAR_IRQ: u8 = 0x02;
const SET_DIO2_RF_SWITCH: u8 = 0x9D;
const WRITE_REGISTER: u8 = 0x0D;
const READ_REGISTER: u8 = 0x1D;
const WRITE_BUFFER: u8 = 0x0E;
const READ_BUFFER: u8 = 0x1E;
const GET_RX_BUFFER: u8 = 0x13;
const GET_PACKET_STATUS: u8 = 0x14;
const GET_RSSI_INST: u8 = 0x15;
const GET_STATUS: u8 = 0xC0;
const GET_DEVICE_ERRORS: u8 = 0x17;
const CLEAR_DEVICE_ERRORS: u8 = 0x07;

const REG_SYNC_WORD: u16 = 0x0740;
const REG_IQ: u16 = 0x0736;
/// Bit 4: the received header said the packet carries a CRC.
const REG_RX_HEADER_CRC: u16 = 0x076B;
const REG_SENSITIVITY: u16 = 0x0889;
const REG_RX_GAIN: u16 = 0x08AC;
const REG_TX_CLAMP: u16 = 0x08D8;
const REG_OCP: u16 = 0x08E7;

const IRQ_TX_DONE: u16 = 1 << 0;
const IRQ_RX_DONE: u16 = 1 << 1;
const IRQ_HEADER_ERR: u16 = 1 << 5;
const IRQ_CRC_ERR: u16 = 1 << 6;
const IRQ_TIMEOUT: u16 = 1 << 9;
const IRQ_MASK: u16 = IRQ_TX_DONE | IRQ_RX_DONE | IRQ_HEADER_ERR | IRQ_CRC_ERR | IRQ_TIMEOUT;

/// The chip raises BUSY up to 600 ns after NSS does (datasheet 8.3.1): polled sooner, a chip still busy reads ready and the
/// next command is silently ignored. Waited after every transfer (2, so that a whole microsecond passes).
const BUSY_SETTLE_US: u64 = 2;
/// GetDeviceErrors bits that mean the chip cannot be trusted on air: the calibrations, the crystal, the PLL and the PA ramp.
const DEVICE_ERRORS: u16 = 0x017F;

/// How long after a failed bring-up or a fault the radio is tried again.
pub const RETRY_US: u64 = 5_000_000;

/// From a step's SetRx to reading its level: three symbols of SF5 at 15.625 kHz (2.048 ms each), one more than the chip was
/// seen to need (#954).
const SETTLE_US: u64 = 6_000;
/// The most of that wait one pass busy-waits. No less than the thread's sleep between passes (up to 3 ms), so the level is
/// read on time and not a pass late.
const WAIT_IN_PASS_US: u64 = 3_000;
/// Levels averaged per step, and the time between them.
const SAMPLES: u16 = 8;
const SAMPLE_GAP_US: u64 = 64;
/// A step whose chip has no level yet is asked this often again, this far apart, then reported without one.
const NO_LEVEL_RETRIES: u8 = 2;
const NO_LEVEL_GAP_US: u64 = 500;

/// The chip's pins. Every call is bounded: a chip that does not answer is `wait_ready` false, never a hang.
pub trait Bus {
    /// Pulse NRST.
    fn reset(&mut self);
    /// BUSY went low in time.
    fn wait_ready(&mut self) -> bool;
    /// One NSS window: `head` and then `data` out, then `rx.len()` bytes in.
    fn transfer(&mut self, head: &[u8], data: &[u8], rx: &mut [u8]);
    fn txen(&mut self, on: bool);
    /// DIO1's level: an interrupt is pending.
    fn dio1(&mut self) -> bool;
    /// Wait at least `us - 1` whole microseconds.
    fn delay_us(&mut self, us: u64);
    /// The clock [`Service::step`] is given: a sweep times its levels from SetRx.
    fn now_us(&mut self) -> u64;
}

/// One transfer, then long enough for BUSY to show it: the only way this driver talks to the chip.
fn xfer<B: Bus>(b: &mut B, head: &[u8], data: &[u8], rx: &mut [u8]) {
    b.transfer(head, data, rx);
    b.delay_us(BUSY_SETTLE_US);
}

/// The chip did not answer, or did not read back what was written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fault;

fn cmd<B: Bus>(b: &mut B, head: &[u8]) -> Result<(), Fault> {
    if !b.wait_ready() {
        return Err(Fault);
    }
    xfer(b, head, &[], &mut []);
    Ok(())
}

/// A read command: its opcode and address, one status byte skipped, then `rx`.
fn read<B: Bus>(b: &mut B, head: &[u8], rx: &mut [u8]) -> Result<(), Fault> {
    if !b.wait_ready() {
        return Err(Fault);
    }
    xfer(b, head, &[], rx);
    Ok(())
}

fn write_reg<B: Bus>(b: &mut B, at: u16, v: u8) -> Result<(), Fault> {
    let [h, l] = at.to_be_bytes();
    cmd(b, &[WRITE_REGISTER, h, l, v])
}

fn read_reg<B: Bus>(b: &mut B, at: u16) -> Result<u8, Fault> {
    let [h, l] = at.to_be_bytes();
    let mut v = [0u8; 1];
    read(b, &[READ_REGISTER, h, l, 0], &mut v)?;
    Ok(v[0])
}

fn set_bits<B: Bus>(b: &mut B, at: u16, bits: u8) -> Result<(), Fault> {
    let v = read_reg(b, at)?;
    write_reg(b, at, v | bits)
}

fn irq<B: Bus>(b: &mut B) -> Result<u16, Fault> {
    let mut v = [0u8; 2];
    read(b, &[GET_IRQ, 0], &mut v)?;
    Ok(u16::from_be_bytes(v))
}

fn clear_irq<B: Bus>(b: &mut B) -> Result<(), Fault> {
    cmd(b, &[CLEAR_IRQ, 0xFF, 0xFF])
}

/// Preamble 16, explicit header, `len` bytes, CRC on, standard IQ.
fn packet_params<B: Bus>(b: &mut B, len: u8) -> Result<(), Fault> {
    cmd(b, &[SET_PACKET, 0, PREAMBLE, 0, len, 1, 0])?;
    // known limitation 15.4, standard IQ: again after every SetPacketParams
    set_bits(b, REG_IQ, 0x04)
}

/// The carrier, the modulation and the power of `p`: the three things a preset changes. The chip must be in standby.
fn apply_params<B: Bus>(b: &mut B, p: &RadioParams) -> Result<(), Fault> {
    let bw = bandwidth_code(p.bw_hz).ok_or(Fault)?;
    let [f3, f2, f1, f0] = frf(p.freq_khz).to_be_bytes();
    cmd(b, &[SET_RF_FREQUENCY, f3, f2, f1, f0])?;
    // the spreading factor, the bandwidth code, the coding rate (denominator minus 4) and the low data rate optimisation
    // (the same rule the airtime meter charges by)
    cmd(b, &[SET_MODULATION, p.sf, bw, p.cr.saturating_sub(4), u8::from(low_data_rate(p.sf, p.bw_hz))])?;
    // known limitation 15.1, modulation quality: the bit is set for every bandwidth below 500 kHz, which is all of ours,
    // and again after every SetModulationParams (a sweep sends its own)
    set_bits(b, REG_SENSITIVITY, 0x04)?;
    // the power of the high power PA (set up in `bring_up` for its +22 dBm maximum), ramp 200 us
    cmd(b, &[SET_TX_PARAMS, p.tx_dbm.to_le_bytes()[0], 0x04])
}

/// Moves a chip that is up to new parameters: standby, the three settings, and back to continuous receive. Sends nothing.
pub fn reconfigure<B: Bus>(b: &mut B, p: &RadioParams) -> Result<(), Fault> {
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    apply_params(b, p)?;
    check_errors(b)?;
    listen(b)
}

/// Prepares the chip for a sweep: standby, the narrow filter (`SWEEP_BW_HZ`) and SF5, whose short symbol gives a level
/// soonest. Sends nothing.
fn sweep_filter<B: Bus>(b: &mut B) -> Result<(), Fault> {
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    cmd(b, &[SET_MODULATION, 5, 0x01, 1, 0])
}

/// Receives at `khz`, for the level only; the time SetRx went out.
fn sweep_tune<B: Bus>(b: &mut B, khz: u32) -> Result<u64, Fault> {
    cmd(b, &[SET_STANDBY, 0])?;
    let [f3, f2, f1, f0] = frf(khz).to_be_bytes();
    cmd(b, &[SET_RF_FREQUENCY, f3, f2, f1, f0])?;
    cmd(b, &[SET_RX, 0xFF, 0xFF, 0xFF])?;
    Ok(b.now_us())
}

fn rssi_inst<B: Bus>(b: &mut B) -> Result<u8, Fault> {
    let mut v = [0u8; 1];
    read(b, &[GET_RSSI_INST, 0], &mut v)?;
    Ok(v[0])
}

/// The mean instantaneous level now, in the chip's unit (`-v / 2` dBm), or [`SWEEP_NO_LEVEL`] when the chip stays without
/// one. Its "no level" answers never count toward the mean.
fn level<B: Bus>(b: &mut B) -> Result<u8, Fault> {
    let mut v = rssi_inst(b)?;
    for _ in 0..NO_LEVEL_RETRIES {
        if v != SWEEP_NO_LEVEL {
            break;
        }
        b.delay_us(NO_LEVEL_GAP_US);
        v = rssi_inst(b)?;
    }
    if v == SWEEP_NO_LEVEL {
        return Ok(SWEEP_NO_LEVEL);
    }
    let (mut sum, mut n) = (u16::from(v), 1u16);
    for _ in 1..SAMPLES {
        b.delay_us(SAMPLE_GAP_US);
        let v = rssi_inst(b)?;
        if v != SWEEP_NO_LEVEL {
            sum = sum.saturating_add(u16::from(v));
            n = n.saturating_add(1);
        }
    }
    Ok(sum.checked_div(n).and_then(|m| u8::try_from(m).ok()).unwrap_or(SWEEP_NO_LEVEL))
}

/// Reset and put to sleep: at boot, for a chip a reset C6 left receiving or sending. Sends nothing.
pub fn quiet<B: Bus>(b: &mut B) -> Result<(), Fault> {
    b.reset();
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    cmd(b, &[SET_SLEEP, 0])
}

/// Reset and configure for `p`, leaving the chip in standby. Sends nothing.
pub fn bring_up<B: Bus>(b: &mut B, p: &RadioParams) -> Result<(), Fault> {
    b.reset();
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    cmd(b, &[SET_REGULATOR, 1])?;
    cmd(b, &[CLEAR_DEVICE_ERRORS, 0, 0])?;
    cmd(b, &[CALIBRATE, 0x7F])?;
    cmd(b, &[CALIBRATE_IMAGE, 0xD7, 0xDB])?;
    cmd(b, &[SET_PACKET_TYPE, 1])?;
    cmd(b, &[SET_BUFFER_BASE, 0, 0])?;
    packet_params(b, u8::MAX)?;
    let [h, l] = REG_SYNC_WORD.to_be_bytes();
    cmd(b, &[WRITE_REGISTER, h, l, SYNC_WORD[0], SYNC_WORD[1]])?;
    // the SX1262's high power PA, built for +22 dBm (the power itself is `apply_params`), ramp 200 us, over-current 140 mA
    cmd(b, &[SET_PA_CONFIG, 0x04, 0x07, 0x00, 0x01])?;
    apply_params(b, p)?;
    write_reg(b, REG_OCP, 0x38)?;
    // known limitation 15.2, PA clamping (15.1 and 15.4 are with the parameters they belong to)
    set_bits(b, REG_TX_CLAMP, 0x1E)?;
    write_reg(b, REG_RX_GAIN, 0x96)?;
    cmd(b, &[SET_DIO2_RF_SWITCH, 0])?;
    let [mh, ml] = IRQ_MASK.to_be_bytes();
    cmd(b, &[SET_DIO_IRQ, mh, ml, mh, ml, 0, 0, 0, 0])?;
    check_errors(b)?;
    // no chip, or a stuck line, reads back something else
    let mut sync = [0u8; 2];
    read(b, &[READ_REGISTER, h, l, 0], &mut sync)?;
    if sync != SYNC_WORD {
        return Err(Fault);
    }
    clear_irq(b)
}

/// The chip reports no failed command (timeout, processing error, failure to execute) and no calibration, crystal, PLL or
/// PA ramp error.
fn check_errors<B: Bus>(b: &mut B) -> Result<(), Fault> {
    let mut status = [0u8; 1];
    read(b, &[GET_STATUS], &mut status)?;
    let mut errors = [0u8; 2];
    read(b, &[GET_DEVICE_ERRORS, 0], &mut errors)?;
    if matches!((status[0] >> 1) & 7, 3..=5) || u16::from_be_bytes(errors) & DEVICE_ERRORS != 0 {
        return Err(Fault);
    }
    Ok(())
}

/// Continuous receive.
fn listen<B: Bus>(b: &mut B) -> Result<(), Fault> {
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    packet_params(b, u8::MAX)?;
    clear_irq(b)?;
    cmd(b, &[SET_RX, 0xFF, 0xFF, 0xFF])
}

/// Put `frame` on air. `timeout_us` is the chip's own limit (its timer counts 15.625 us).
fn transmit<B: Bus>(b: &mut B, frame: &[u8], timeout_us: u64) -> Result<(), Fault> {
    let len = u8::try_from(frame.len()).map_err(|_| Fault)?;
    cmd(b, &[SET_STANDBY, 0])?;
    packet_params(b, len)?;
    if !b.wait_ready() {
        return Err(Fault);
    }
    xfer(b, &[WRITE_BUFFER, 0], frame, &mut []);
    clear_irq(b)?;
    let steps = u32::try_from(timeout_us.saturating_mul(64) / 1000).unwrap_or(u32::MAX).min(0x00FF_FFFF);
    let [_, t2, t1, t0] = steps.to_be_bytes();
    if !b.wait_ready() {
        return Err(Fault);
    }
    b.txen(true);
    xfer(b, &[SET_TX, t2, t1, t0], &[], &mut []);
    Ok(())
}

/// A frame heard: its length in `buf`, packet RSSI and SNR (quarter dB). `None`: a CRC error, a header error, or a packet
/// whose header carries no CRC (the radio checked nothing, #592).
fn take_frame<B: Bus>(b: &mut B, flags: u16, buf: &mut [u8; FRAME_MAX]) -> Result<Option<(usize, i16, i8)>, Fault> {
    if flags & (IRQ_CRC_ERR | IRQ_HEADER_ERR) != 0 || read_reg(b, REG_RX_HEADER_CRC)? & 0x10 == 0 {
        return Ok(None);
    }
    let mut st = [0u8; 2];
    read(b, &[GET_RX_BUFFER, 0], &mut st)?;
    let [len, at] = st;
    let Some(dst) = buf.get_mut(..usize::from(len)).filter(|d| !d.is_empty()) else { return Ok(None) };
    read(b, &[READ_BUFFER, at, 0], dst)?;
    let mut ps = [0u8; 3];
    read(b, &[GET_PACKET_STATUS, 0], &mut ps)?;
    let rssi = 0i16.saturating_sub(i16::from(ps[0] / 2));
    Ok(Some((usize::from(len), rssi, i8::from_le_bytes([ps[1]]))))
}

/// The path the service works for. The kernel's runs `f` with interrupts off (the SDIO thread owns the engine), so `f` is
/// short and never touches the bus.
pub trait Port {
    fn path<R>(&mut self, f: impl FnOnce(&mut LoraPath) -> R) -> R;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    /// Not configured (boot, asleep, or after a fault).
    Down,
    Rx,
    /// A frame is on air; give up at `deadline_us`.
    Tx {
        deadline_us: u64,
    },
    /// The band is being measured (#954): step `at` receives since `tuned_us`. The mesh is not heard.
    Sweep {
        plan: SweepPlan,
        at: u8,
        since_us: u64,
        tuned_us: u64,
    },
}

pub struct Service {
    st: St,
    /// What the chip runs: the airtime of a frame (the limit of its transmission) follows it.
    cur: RadioParams,
    retry_at_us: u64,
    /// Frames heard and dropped (CRC, header, no CRC), and faults seen, for the console.
    pub bad_rx: u32,
    pub faults: u32,
    buf: [u8; FRAME_MAX],
    #[cfg(feature = "sweep-trace")]
    next_set_up: usize,
}

impl Default for Service {
    fn default() -> Self {
        Service::new()
    }
}

impl Service {
    pub const fn new() -> Service {
        Service {
            st: St::Down,
            cur: RadioParams::DEFAULT,
            retry_at_us: 0,
            bad_rx: 0,
            faults: 0,
            buf: [0; FRAME_MAX],
            #[cfg(feature = "sweep-trace")]
            next_set_up: 0,
        }
    }

    /// Put the chip to sleep and leave it there: at boot (a chip a reset C6 left receiving) and whenever the mode is off.
    pub fn sleep<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P) {
        // the PA stops before TXEN moves the switch off it: NRST ends a frame at once
        if matches!(self.st, St::Tx { .. }) {
            b.reset();
        }
        b.txen(false);
        if matches!(self.st, St::Tx { .. }) {
            port.path(LoraPath::job_lost);
        }
        if self.st != St::Down {
            // best effort: a chip that does not answer is reset at the next bring-up
            let _ = cmd(b, &[SET_STANDBY, 0]);
            let _ = cmd(b, &[SET_SLEEP, 0]);
            self.st = St::Down;
        }
        port.path(|p| p.set_state(RadioState::Off));
    }

    fn fault<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P, now_us: u64) {
        b.reset();
        b.txen(false);
        if matches!(self.st, St::Tx { .. }) {
            port.path(LoraPath::job_lost);
        }
        self.st = St::Down;
        self.retry_at_us = now_us.saturating_add(RETRY_US);
        self.faults = self.faults.saturating_add(1);
        port.path(|p| p.set_state(RadioState::Fault));
    }

    /// One pass: follow the host's mode, finish or receive what the chip reports, start the next frame.
    pub fn step<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P, now_us: u64) {
        if port.path(|p| p.mode()) == RadioMode::Off {
            if self.st != St::Down {
                self.sleep(b, port);
            }
            return;
        }
        if self.run(b, port, now_us).is_err() {
            self.fault(b, port, now_us);
        }
    }

    fn run<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P, now_us: u64) -> Result<(), Fault> {
        match self.st {
            St::Down => {
                if now_us < self.retry_at_us {
                    return Ok(());
                }
                // the parameters in force now, which may have changed while the chip slept or faulted
                let p = port.path(|p| p.params());
                bring_up(b, &p)?;
                listen(b)?;
                self.cur = p;
                port.path(|path| path.params_applied(p));
                self.st = St::Rx;
                port.path(|p| p.set_state(RadioState::Ready));
                Ok(())
            }
            St::Tx { deadline_us } => self.finish(b, port, now_us, deadline_us),
            St::Sweep { plan, at, since_us, tuned_us } => {
                if !port.path(|p| p.sweep_wanted()) {
                    // the mode went off and on again, or the session ended: the path has said so already
                    return self.sweep_over(b, port, Ok(()), since_us, now_us);
                }
                let left = tuned_us.saturating_add(SETTLE_US).saturating_sub(b.now_us());
                if now_us.saturating_sub(since_us).saturating_add(left) >= u64::from(SWEEP_LIMIT_MS) * 1000 {
                    return self.sweep_over(b, port, Err(SweepRefusal::Timeout), since_us, now_us);
                }
                if left > WAIT_IN_PASS_US {
                    return Ok(());
                }
                b.delay_us(left);
                let v = level(b)?;
                port.path(|p| p.sweep_level(at, v));
                let at = at.saturating_add(1);
                if at >= plan.count {
                    let now_us = b.now_us();
                    return self.sweep_over(b, port, Ok(()), since_us, now_us);
                }
                let tuned_us = sweep_tune(b, plan.khz(at))?;
                self.st = St::Sweep { plan, at, since_us, tuned_us };
                Ok(())
            }
            St::Rx => {
                if b.dio1() {
                    self.receive(b, port)?;
                }
                // a preset the host chose: the chip follows before any frame is handed out (`next_job` waits for it)
                if let Some(p) = port.path(|p| p.params_change()) {
                    reconfigure(b, &p)?;
                    self.cur = p;
                    port.path(|path| path.params_applied(p));
                }
                #[cfg(feature = "sweep-trace")]
                if let Some(plan) = port.path(LoraPath::sweep_start) {
                    return self.trace(b, port, plan, now_us);
                }
                if let Some(plan) = port.path(LoraPath::sweep_start) {
                    sweep_filter(b)?;
                    let tuned_us = sweep_tune(b, plan.khz(0))?;
                    self.st = St::Sweep { plan, at: 0, since_us: now_us, tuned_us };
                    return Ok(());
                }
                match port.path(LoraPath::next_job) {
                    Some(job) => self.start(b, port, &job, now_us),
                    None => Ok(()),
                }
            }
        }
    }

    /// Ends a sweep: back to the parameters in force (which may have changed meanwhile) and receiving, then the report. A chip
    /// that does not follow is a fault, and the path reports the sweep as that.
    fn sweep_over<B: Bus, P: Port>(
        &mut self,
        b: &mut B,
        port: &mut P,
        end: Result<(), SweepRefusal>,
        since_us: u64,
        now_us: u64,
    ) -> Result<(), Fault> {
        let p = port.path(|p| p.params());
        reconfigure(b, &p)?;
        self.cur = p;
        self.st = St::Rx;
        let took_ms = u16::try_from(now_us.saturating_sub(since_us) / 1000).unwrap_or(u16::MAX);
        port.path(|path| {
            path.params_applied(p);
            path.sweep_end(end, took_ms);
        });
        Ok(())
    }

    fn start<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P, job: &Job, now_us: u64) -> Result<(), Fault> {
        let air = u64::from(frame_airtime_us(job.frame().len(), &self.cur.airtime()));
        let limit = air.saturating_mul(2).saturating_add(100_000);
        if let Err(f) = transmit(b, job.frame(), limit) {
            // SetTx never went out: nothing was on air
            port.path(|p| p.job_done(false));
            return Err(f);
        }
        self.st = St::Tx { deadline_us: now_us.saturating_add(limit).saturating_add(100_000) };
        Ok(())
    }

    fn finish<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P, now_us: u64, deadline_us: u64) -> Result<(), Fault> {
        // DIO1 may be unseen (an open wire): at the deadline the chip's own status decides, so a frame that went on air is
        // not reported failed
        let flags = if b.dio1() || now_us >= deadline_us { irq(b)? } else { 0 };
        if flags & IRQ_TX_DONE != 0 {
            b.txen(false);
            port.path(|p| p.job_done(true));
        } else if flags & IRQ_TIMEOUT != 0 || now_us >= deadline_us {
            // part of it may have been on air; the chip is stopped before TXEN goes low (a chip that does not take it is
            // reset by the fault that follows)
            cmd(b, &[SET_STANDBY, 0])?;
            b.txen(false);
            port.path(LoraPath::job_lost);
        } else {
            return Ok(());
        }
        self.st = St::Rx;
        listen(b)
    }

    fn receive<B: Bus, P: Port>(&mut self, b: &mut B, port: &mut P) -> Result<(), Fault> {
        let flags = irq(b)?;
        clear_irq(b)?;
        if flags & (IRQ_RX_DONE | IRQ_HEADER_ERR) == 0 {
            return Ok(());
        }
        match take_frame(b, flags, &mut self.buf)? {
            Some((n, rssi, snr)) => {
                let frame = self.buf.get(..n).unwrap_or(&[]);
                port.path(|p| p.put_rx(rssi, snr, frame));
            }
            None => self.bad_rx = self.bad_rx.saturating_add(1),
        }
        Ok(())
    }
}

#[cfg(feature = "sweep-trace")]
mod trace;

#[cfg(test)]
mod tests;
