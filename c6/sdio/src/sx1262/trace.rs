//! Bench build `sweep-trace` (#954), receive only: measures when the level becomes valid. A sweep does not step through the
//! carriers: it tunes to the first one and reads the level [`TIMES_US`] after SetRx, with the next of [`SET_UPS`] each time.
//! The answer echoes the plan with `step_khz` naming the set-up (1 to 6, the wire format stays). Never in a shipped image.
use super::*;

/// When level `i` is read, in us after SetRx. A thread that preempts this one makes a reading later, never earlier.
pub(super) const TIMES_US: [u32; 24] = [
    200, 500, 1_000, 1_500, 2_000, 3_000, 4_000, 5_000, 6_000, 7_000, 8_000, 9_000, 10_000, 12_000, 14_000, 16_000,
    18_000, 20_000, 22_000, 24_000, 26_000, 28_000, 30_000, 32_000,
];

#[derive(Clone, Copy)]
pub(super) enum SetUp {
    /// The spreading factor and the chip's bandwidth code.
    Lora(u8, u8),
    Gfsk,
}

/// In turn: SF7 and SF5 at 15.6 kHz, SF7 and SF5 at 62.5 kHz, SF5 at 125 kHz, GFSK at 14.6 kHz (its nearest to 15.6).
pub(super) const SET_UPS: [SetUp; 6] = [
    SetUp::Lora(7, 0x01),
    SetUp::Lora(5, 0x01),
    SetUp::Lora(7, 0x03),
    SetUp::Lora(5, 0x03),
    SetUp::Lora(5, 0x04),
    SetUp::Gfsk,
];

/// As `LORA_DRY_MARKER`: `c6/check.sh` tells the images apart by this text. It is here so that it is in every image that
/// has this code, whoever switched the feature on.
static MARKER: &str = "LICHEN-C6-SWEEP-TRACE-BUILD";

/// GetStatus bits 6:4 of a chip in receive.
const MODE_RX: u8 = 5;

fn set_up<B: Bus>(b: &mut B, how: SetUp) -> Result<(), Fault> {
    b.txen(false);
    cmd(b, &[SET_STANDBY, 0])?;
    match how {
        SetUp::Lora(sf, bw) => cmd(b, &[SET_MODULATION, sf, bw, 1, 0]),
        SetUp::Gfsk => {
            cmd(b, &[SET_PACKET_TYPE, 0])?;
            // 4800 bit/s, Gaussian BT 0.5, 14.6 kHz filter (code 0x0E), 4.8 kHz deviation
            cmd(b, &[SET_MODULATION, 0x03, 0x41, 0x55, 0x09, 0x0E, 0x00, 0x13, 0xA9])?;
            // preamble 32 bits, 8 to detect, a 64 bit sync word, no address, variable length, no CRC, no whitening
            cmd(b, &[SET_PACKET, 0x00, 0x20, 0x04, 0x40, 0x00, 0x01, 0xFF, 0x01, 0x00])
        }
    }
}

/// The instantaneous level, 0 when the chip is not in receive.
fn reading<B: Bus>(b: &mut B) -> Result<u8, Fault> {
    let mut status = [0u8; 1];
    read(b, &[GET_STATUS], &mut status)?;
    let mut v = [0u8; 1];
    read(b, &[GET_RSSI_INST, 0], &mut v)?;
    Ok(if (status[0] >> 4) & 7 == MODE_RX { v[0] } else { 0 })
}

impl Service {
    /// The whole trace in one pass (some 40 ms), then a fresh bring-up (GFSK leaves the chip in another packet type) and
    /// the way back every sweep takes.
    pub(super) fn trace<B: Bus, P: Port>(
        &mut self,
        b: &mut B,
        port: &mut P,
        plan: SweepPlan,
        since_us: u64,
    ) -> Result<(), Fault> {
        core::hint::black_box(MARKER);
        let n = self.next_set_up;
        // the set-up's number on the wire, from 1
        let number = n.saturating_add(1);
        self.next_set_up = if number < SET_UPS.len() { number } else { 0 };
        set_up(b, SET_UPS.get(n).copied().ok_or(Fault)?)?;
        let [f3, f2, f1, f0] = frf(plan.khz(0)).to_be_bytes();
        cmd(b, &[SET_RF_FREQUENCY, f3, f2, f1, f0])?;
        cmd(b, &[SET_RX, 0xFF, 0xFF, 0xFF])?;
        let t0 = b.now_us();
        port.path(|p| p.sweep_traced(u16::try_from(number).unwrap_or(0)));
        for (i, at) in (0..plan.count).zip(TIMES_US) {
            let left = t0.saturating_add(u64::from(at)).saturating_sub(b.now_us());
            b.delay_us(left);
            let v = reading(b)?;
            port.path(|p| p.sweep_level(i, v));
        }
        let p = port.path(|p| p.params());
        bring_up(b, &p)?;
        let now_us = b.now_us();
        self.sweep_over(b, port, Ok(()), since_us, now_us)
    }
}
