//! The driver against a fake chip that keeps registers, a buffer and the IRQ flags, and records every command and every
//! edge of TXEN. Like the real one it raises BUSY a moment after NSS: what is clocked in before the driver waited that out is
//! ignored. Nothing here touches a radio.
use super::*;
use std::vec;
use std::vec::Vec;

/// What a frame left with.
struct AtTx {
    modulation: Vec<u8>,
    packet: Vec<u8>,
    /// Bit 2 of the sensitivity and of the IQ register.
    corrected: (bool, bool),
}

#[derive(Default)]
struct Chip {
    regs: std::collections::BTreeMap<u16, u8>,
    /// (opcode, the whole bytes written), in order.
    log: Vec<Vec<u8>>,
    txen: bool,
    /// Whether TXEN was high when each SetTx was issued.
    txen_at_set_tx: Vec<bool>,
    flags: u16,
    rx: Vec<u8>,
    tx_buf: Vec<u8>,
    resets: u32,
    dead: bool,
    /// A command was taken and BUSY has not risen yet: polling it now reads ready.
    busy_unseen: bool,
    /// Commands clocked in while the chip was busy, which it ignored.
    ignored: u32,
    /// What TXEN, NRST and SetStandby did, in order.
    order: Vec<&'static str>,
    /// What GetStatus and GetDeviceErrors answer.
    status: u8,
    errors: u16,
    /// The DIO1 wire is open: the driver never sees the pin high.
    dio1_open: bool,
    /// The carrier word last set, and whether the chip receives: a level is read only while it does.
    word: u32,
    receiving: bool,
    /// The level at a carrier word (`-v / 2` dBm); anything else reads 220.
    levels: std::collections::BTreeMap<u32, u8>,
    /// The time: what the driver waited, and what a test moved it to. SetRx was last issued at `rx_at`; until two symbols of
    /// the set LoRa modulation have passed (`settles_us`) the chip has no level and reads 255, as measured (#954).
    us: u64,
    rx_at: u64,
    settles_us: u64,
    /// This many level reads after that still give 255, and with `late_each_rx` this many after every SetRx.
    late_reads: u32,
    late_each_rx: u32,
    /// The last SetModulationParams and SetPacketParams, and both as they stood with the two corrections' bits at each SetTx.
    modulation: Vec<u8>,
    packet: Vec<u8>,
    at_tx: Vec<AtTx>,
    /// In the bench trace, when each level was read after SetRx.
    #[cfg(feature = "sweep-trace")]
    read_at: Vec<u64>,
}

impl Chip {
    fn count(&self, op: u8) -> usize {
        self.log.iter().filter(|c| c[0] == op).count()
    }
    fn hear(&mut self, frame: &[u8], crc_header: bool) {
        self.rx = frame.to_vec();
        self.regs.insert(REG_RX_HEADER_CRC, if crc_header { 0x10 } else { 0 });
        self.flags |= IRQ_RX_DONE;
    }
}

impl Bus for Chip {
    fn reset(&mut self) {
        self.order.push("reset");
        self.busy_unseen = false;
        self.resets += 1;
        self.flags = 0;
    }
    fn wait_ready(&mut self) -> bool {
        !self.dead
    }
    fn transfer(&mut self, head: &[u8], data: &[u8], out: &mut [u8]) {
        if std::mem::replace(&mut self.busy_unseen, true) {
            self.ignored += 1;
            out.fill(0);
            return;
        }
        if head[0] == SET_STANDBY {
            self.order.push("standby");
        }
        match head[0] {
            SET_STANDBY | SET_SLEEP | SET_TX => self.receiving = false,
            SET_RX => self.receiving = true,
            // LoRa's parameters are 4 bytes (GFSK's are longer, and the chip measured no settling there)
            SET_MODULATION => {
                self.settles_us = match *head {
                    [_, sf, bw, _, _] => 2 * (1_000_000 << sf) / u64::from(bandwidth_hz(bw)),
                    _ => 0,
                }
            }
            SET_RF_FREQUENCY => self.word = u32::from_be_bytes([head[1], head[2], head[3], head[4]]),
            _ => {}
        }
        // the worst case of the two limitations: each of these commands undoes its bit
        if head[0] == SET_MODULATION {
            self.modulation = head.to_vec();
            *self.regs.entry(REG_SENSITIVITY).or_default() &= !0x04;
        }
        if head[0] == SET_PACKET {
            self.packet = head.to_vec();
            *self.regs.entry(REG_IQ).or_default() &= !0x04;
        }
        if head[0] == SET_RX {
            self.late_reads = self.late_reads.max(self.late_each_rx);
            self.rx_at = self.us;
        }
        let mut all = head.to_vec();
        all.extend_from_slice(data);
        let addr = || u16::from_be_bytes([head[1], head[2]]);
        match head[0] {
            WRITE_REGISTER => {
                for (i, v) in head[3..].iter().enumerate() {
                    self.regs.insert(addr() + i as u16, *v);
                }
            }
            READ_REGISTER => {
                for (i, o) in out.iter_mut().enumerate() {
                    *o = self.regs.get(&(addr() + i as u16)).copied().unwrap_or(0);
                }
            }
            SET_TX => {
                self.txen_at_set_tx.push(self.txen);
                let bit = |at| self.regs.get(&at).is_some_and(|v| v & 0x04 != 0);
                self.at_tx.push(AtTx {
                    modulation: self.modulation.clone(),
                    packet: self.packet.clone(),
                    corrected: (bit(REG_SENSITIVITY), bit(REG_IQ)),
                });
            }
            WRITE_BUFFER => self.tx_buf = data.to_vec(),
            GET_IRQ => out.copy_from_slice(&self.flags.to_be_bytes()),
            CLEAR_IRQ => self.flags = 0,
            GET_RX_BUFFER => out.copy_from_slice(&[self.rx.len() as u8, 0]),
            READ_BUFFER => out.copy_from_slice(&self.rx[..out.len()]),
            // -97 dBm, SNR -3 dB
            GET_PACKET_STATUS => out.copy_from_slice(&[194, (-12i8) as u8, 0]),
            GET_RSSI_INST => {
                assert!(self.receiving, "a level read while the chip does not receive");
                #[cfg(feature = "sweep-trace")]
                self.read_at.push(self.us - self.rx_at);
                let settled = self.us - self.rx_at >= self.settles_us;
                let level = self.levels.get(&self.word).copied().unwrap_or(220);
                let late = settled && self.late_reads > 0;
                self.late_reads -= u32::from(late);
                out.fill(if settled && !late { level } else { SWEEP_NO_LEVEL });
            }
            GET_STATUS => out.fill(self.status),
            GET_DEVICE_ERRORS => out.copy_from_slice(&self.errors.to_be_bytes()),
            _ => {}
        }
        self.log.push(all);
    }
    fn txen(&mut self, on: bool) {
        if on != self.txen {
            self.order.push(if on { "txen+" } else { "txen-" });
        }
        self.txen = on;
    }
    fn dio1(&mut self) -> bool {
        self.flags != 0 && !self.dio1_open
    }
    fn now_us(&mut self) -> u64 {
        self.us
    }
    fn delay_us(&mut self, us: u64) {
        self.us += us;
        if us >= 1 {
            self.busy_unseen = false;
        }
    }
}

fn bandwidth_hz(code: u8) -> u32 {
    match code {
        0x01 => 15_625,
        0x03 => 62_500,
        0x04 => 125_000,
        _ => 250_000,
    }
}

/// The PA was stopped (NRST or SetStandby) before TXEN moved the switch off it.
fn stopped_before_txen_low(c: &Chip) -> bool {
    let Some(on) = c.order.iter().rposition(|e| *e == "txen+") else { return false };
    let after = &c.order[on..];
    let first = |want: &[&str]| after.iter().position(|e| want.contains(e));
    matches!((first(&["reset", "standby"]), first(&["txen-"])), (Some(stop), Some(low)) if stop < low)
}

struct Direct(LoraPath);
impl Port for Direct {
    fn path<R>(&mut self, f: impl FnOnce(&mut LoraPath) -> R) -> R {
        f(&mut self.0)
    }
}

fn mode(p: &mut Direct, m: RadioMode) {
    p.0.from_host(&[lichen_link::lora::L_RADIO, m as u8]);
}

/// A path an hour after boot, and a radio that has been told to receive.
fn listening() -> (Chip, Direct, Service) {
    let (mut c, mut p, mut s) = (Chip::default(), Direct(LoraPath::new()), Service::new());
    p.0.tick(0);
    p.0.tick(3_600_000);
    mode(&mut p, RadioMode::Rx);
    s.step(&mut c, &mut p, 0);
    assert_eq!(p.0.state(), RadioState::Ready);
    (c, p, s)
}

fn queue(p: &mut Direct, seq: u16, frame: &[u8]) {
    let mut b = [0u8; lichen_link::lora::BODY_MAX];
    let r = lichen_link::lora::Request::Tx {
        seq,
        class: lichen_link::lora::Class::Mesh,
        prio: lichen_link::lora::Prio::Message,
        frame,
    };
    let n = r.encode(&mut b).unwrap();
    p.0.from_host(&b[..n]);
}

#[test]
fn nothing_touches_the_radio_until_the_host_asks_and_bring_up_sends_nothing() {
    let (mut c, mut p, mut s) = (Chip::default(), Direct(LoraPath::new()), Service::new());
    for t in 0..10 {
        s.step(&mut c, &mut p, t);
    }
    assert!(c.log.is_empty() && c.resets == 0, "mode off: not one command");
    let (c, ..) = listening();
    assert_eq!((c.count(SET_TX), c.txen), (0, false), "no transmission at bring-up");
    assert!(c.txen_at_set_tx.is_empty());
}

#[test]
fn bring_up_writes_the_mesh_settings() {
    let (c, ..) = listening();
    let sent = |want: &[u8]| c.log.iter().any(|l| l == want);
    // 869.618 MHz in steps of 32 MHz / 2^25, computed in integers
    assert_eq!(u64::from(FRF), (869_618_000u64 << 25) / 32_000_000);
    assert!(sent(&[SET_RF_FREQUENCY, 0x36, 0x59, 0xE3, 0x53]));
    assert!(sent(&[SET_MODULATION, 7, 0x03, 0x01, 0]), "SF7, 62.5 kHz, CR 4/5");
    assert!(sent(&[SET_PACKET, 0, 16, 0, 255, 1, 0]), "preamble 16, explicit header, CRC, standard IQ");
    assert_eq!((c.regs[&REG_SYNC_WORD], c.regs[&(REG_SYNC_WORD + 1)]), (0x14, 0x24));
    assert!(sent(&[SET_TX_PARAMS, 22, 0x04]));
    assert_eq!(c.regs[&REG_OCP], 0x38);
    assert!(sent(&[SET_DIO2_RF_SWITCH, 0]), "TXEN is the RF switch");
    assert_eq!(c.log.last().unwrap(), &[SET_RX, 0xFF, 0xFF, 0xFF]);
}

#[test]
fn an_accepted_frame_is_sent_once_with_txen_only_while_it_is_on_air() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 1, b"hello");
    s.step(&mut c, &mut p, 1_000);
    assert_eq!((c.count(SET_TX), c.tx_buf.as_slice()), (1, &b"hello"[..]));
    assert_eq!(c.txen_at_set_tx, [true]);
    assert!(c.txen, "on air");
    s.step(&mut c, &mut p, 2_000);
    assert!(c.txen && c.count(SET_TX) == 1, "still on air, nothing more sent");
    c.flags = IRQ_TX_DONE;
    s.step(&mut c, &mut p, 50_000);
    assert!(!c.txen);
    assert_eq!(c.log.last().unwrap()[0], SET_RX, "receiving again");
    s.step(&mut c, &mut p, 60_000);
    assert_eq!(c.count(SET_TX), 1);
}

#[test]
fn a_transmission_the_chip_never_finishes_is_given_up_and_reported() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 2, &[1; 200]);
    s.step(&mut c, &mut p, 0);
    s.step(&mut c, &mut p, 10_000_000);
    assert!(!c.txen);
    assert!(stopped_before_txen_low(&c), "{:?}", c.order);
    let mut out = [0u8; lichen_link::lora::BODY_MAX];
    let mut seen = Vec::new();
    while let Some((pick, n)) = p.0.peek(&mut out) {
        p.0.sent(pick);
        seen.push(out[..n].to_vec());
    }
    let failed = lichen_link::lora::Event::TxAck { seq: 2, status: Err(lichen_link::lora::TxRefusal::Failed) };
    assert!(seen.iter().any(|b| lichen_link::lora::Event::decode(b) == Ok(failed)));
}

#[test]
fn switching_off_mid_frame_stops_the_radio_and_nothing_more_is_sent() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 1, &[1; 100]);
    s.step(&mut c, &mut p, 0);
    mode(&mut p, RadioMode::Off);
    queue(&mut p, 2, &[2; 100]);
    s.step(&mut c, &mut p, 1_000);
    assert!(!c.txen);
    assert!(stopped_before_txen_low(&c), "{:?}", c.order);
    assert_eq!(c.log.last().unwrap()[0], SET_SLEEP);
    for t in 0..5 {
        s.step(&mut c, &mut p, 2_000 + t);
    }
    assert_eq!(c.count(SET_TX), 1, "the frame asked for while off never goes");
    assert_eq!(p.0.state(), RadioState::Off);
}

#[test]
fn a_heard_frame_reaches_the_host_and_a_bad_or_unchecked_one_does_not() {
    let (mut c, mut p, mut s) = listening();
    c.hear(&[9, 8, 7], true);
    s.step(&mut c, &mut p, 0);
    let mut out = [0u8; lichen_link::lora::BODY_MAX];
    let mut heard = Vec::new();
    let mut drain = |p: &mut Direct| {
        while let Some((pick, n)) = p.0.peek(&mut out) {
            p.0.sent(pick);
            if pick == crate::lora::Pick::Heard {
                heard.push(out[..n].to_vec());
            }
        }
    };
    drain(&mut p);
    c.hear(&[1], false);
    s.step(&mut c, &mut p, 1);
    c.hear(&[2], true);
    c.flags |= IRQ_CRC_ERR;
    s.step(&mut c, &mut p, 2);
    drain(&mut p);
    assert_eq!(heard.len(), 1);
    assert_eq!(
        lichen_link::lora::Event::decode(&heard[0]),
        Ok(lichen_link::lora::Event::Rx { rssi_dbm: -97, snr_q4: -12, frame: &[9, 8, 7] })
    );
    assert_eq!(s.bad_rx, 2);
}

#[test]
fn a_chip_that_does_not_answer_is_a_fault_retried_later_and_sends_nothing() {
    let (mut c, mut p, mut s) = (Chip::default(), Direct(LoraPath::new()), Service::new());
    c.dead = true;
    mode(&mut p, RadioMode::Rx);
    s.step(&mut c, &mut p, 0);
    assert_eq!((p.0.state(), s.faults, c.txen), (RadioState::Fault, 1, false));
    let resets = c.resets;
    s.step(&mut c, &mut p, RETRY_US - 1);
    assert_eq!(c.resets, resets, "not hammered");
    c.dead = false;
    s.step(&mut c, &mut p, RETRY_US);
    assert_eq!(p.0.state(), RadioState::Ready);
}

#[test]
fn a_chip_that_reads_back_wrong_is_a_fault() {
    struct Deaf;
    impl Bus for Deaf {
        fn reset(&mut self) {}
        fn wait_ready(&mut self) -> bool {
            true
        }
        fn transfer(&mut self, _: &[u8], _: &[u8], rx: &mut [u8]) {
            rx.fill(0xFF);
        }
        fn txen(&mut self, _: bool) {}
        fn now_us(&mut self) -> u64 {
            0
        }
        fn dio1(&mut self) -> bool {
            false
        }
        fn delay_us(&mut self, _: u64) {}
    }
    assert_eq!(bring_up(&mut Deaf, &RadioParams::DEFAULT), Err(Fault));
}

#[test]
fn at_boot_the_chip_is_reset_into_sleep_with_txen_low() {
    let mut c = Chip { txen: true, ..Chip::default() };
    assert_eq!(quiet(&mut c), Ok(()));
    assert_eq!((c.resets, c.txen, c.count(SET_TX), c.count(SET_RX)), (1, false, 0, 0));
    assert_eq!(c.log.last().unwrap()[0], SET_SLEEP);
}

/// Every body the path owes the host, decoded as text, and consumed.
fn owed(p: &mut Direct) -> Vec<std::string::String> {
    let mut out = [0u8; lichen_link::lora::BODY_MAX];
    let mut seen = Vec::new();
    while let Some((pick, n)) = p.0.peek(&mut out) {
        p.0.sent(pick);
        seen.push(std::format!("{:?}", lichen_link::lora::Event::decode(&out[..n]).unwrap()));
    }
    seen
}

#[test]
fn a_chip_that_dies_mid_frame_leaves_txen_low_and_reports_the_frame_failed() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 6, &[1; 100]);
    s.step(&mut c, &mut p, 0);
    let _ = owed(&mut p);
    c.dead = true;
    c.flags = IRQ_TX_DONE;
    s.step(&mut c, &mut p, 1_000);
    assert!(!c.txen);
    assert!(stopped_before_txen_low(&c), "{:?}", c.order);
    assert_eq!(p.0.state(), RadioState::Fault);
    let seen = owed(&mut p);
    assert!(seen.iter().any(|m| m == "TxAck { seq: 6, status: Err(Failed) }"), "{seen:?}");
    // part of it may have been on air: the charge stays
    assert!(seen.iter().any(|m| m.contains("Airtime") && !m.contains("mesh: ClassAirtime { used_ms: 0,")), "{seen:?}");
    for t in 0..5 {
        s.step(&mut c, &mut p, 2_000 + t);
    }
    assert_eq!(c.count(SET_TX), 1);
}

#[test]
fn a_new_link_session_mid_frame_puts_the_chip_to_sleep() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 1, &[1; 100]);
    s.step(&mut c, &mut p, 0);
    assert!(c.txen);
    p.0.session_reset();
    s.step(&mut c, &mut p, 1_000);
    assert!(!c.txen);
    assert!(stopped_before_txen_low(&c), "{:?}", c.order);
    assert_eq!(c.log.last().unwrap()[0], SET_SLEEP);
    assert_eq!(c.count(SET_TX), 1);
}

#[test]
fn no_command_is_clocked_in_before_the_chip_could_raise_busy() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 1, b"hello");
    s.step(&mut c, &mut p, 1_000);
    c.flags = IRQ_TX_DONE;
    s.step(&mut c, &mut p, 2_000);
    c.hear(&[1, 2], true);
    s.step(&mut c, &mut p, 3_000);
    assert_eq!(c.ignored, 0, "every setting and the frame reached the chip");
    assert_eq!(c.tx_buf, b"hello");
}

#[test]
fn a_command_error_or_a_device_error_after_bring_up_is_a_fault_and_nothing_is_sent() {
    // command status 3 (timeout), 4 (processing error), 5 (failed to execute); PLL lock and image calibration errors
    for (status, errors) in [(3u8 << 1, 0u16), (4 << 1, 0), (5 << 1, 0), (0, 0x0040), (0, 0x0010)] {
        let mut c = Chip { status, errors, ..Chip::default() };
        assert_eq!(bring_up(&mut c, &RadioParams::DEFAULT), Err(Fault), "status {status:#x} errors {errors:#x}");
        assert_eq!(c.count(SET_TX), 0);
    }
    assert_eq!(bring_up(&mut Chip { status: 0x22, ..Chip::default() }, &RadioParams::DEFAULT), Ok(()));
}

#[test]
fn a_frame_that_went_on_air_with_dio1_unseen_is_not_reported_failed_at_the_deadline() {
    let (mut c, mut p, mut s) = listening();
    c.dio1_open = true;
    queue(&mut p, 7, &[1; 100]);
    s.step(&mut c, &mut p, 0);
    let _ = owed(&mut p);
    c.flags = IRQ_TX_DONE;
    s.step(&mut c, &mut p, 10_000_000);
    let seen = owed(&mut p);
    assert!(!seen.iter().any(|m| m.contains("Failed")), "{seen:?}");
}

// ---- the radio parameters (#936) ----

fn ask_params(p: &mut Direct, params: RadioParams) {
    let mut b = [0u8; lichen_link::lora::BODY_MAX];
    let n = lichen_link::lora::Request::Params(params).encode(&mut b).unwrap();
    p.0.from_host(&b[..n]);
}

fn preset(freq_khz: u32, bw_hz: u32, sf: u8, cr: u8) -> RadioParams {
    RadioParams { freq_khz, bw_hz, sf, cr, tx_dbm: 22 }
}

#[test]
fn the_frequency_word_is_exact_integers_and_the_default_is_the_constant() {
    assert_eq!(frf(869_618), FRF);
    assert_eq!(frf(869_525), ((869_525_000u64 << 25) / 32_000_000) as u32);
    assert_eq!(frf(869_432), ((869_432_000u64 << 25) / 32_000_000) as u32);
}

#[test]
fn a_chosen_preset_reconfigures_the_chip_in_standby_sending_nothing_and_a_frame_goes_only_after() {
    for (params, word) in [
        // (carrier, bandwidth, SF, CR) -> the SetModulation bytes: SF, bandwidth code, CR - 4, low data rate optimisation
        (preset(869_618, 62_500, 8, 8), [8, 0x03, 4, 0]),
        (preset(869_432, 62_500, 7, 5), [7, 0x03, 1, 0]),
        (preset(869_618, 62_500, 10, 5), [10, 0x03, 1, 1]),
        (preset(869_525, 250_000, 11, 5), [11, 0x05, 1, 0]),
        (preset(869_525, 250_000, 12, 6), [12, 0x05, 2, 1]),
    ] {
        let (mut c, mut p, mut s) = listening();
        let before = c.log.len();
        ask_params(&mut p, params);
        s.step(&mut c, &mut p, 1_000);
        let new: Vec<_> = c.log[before..].to_vec();
        let [f3, f2, f1, f0] = frf(params.freq_khz).to_be_bytes();
        assert_eq!(new[0], [SET_STANDBY, 0], "{params:?}: standby first");
        assert!(new.contains(&vec![SET_RF_FREQUENCY, f3, f2, f1, f0]), "{params:?}");
        assert!(new.contains(&vec![SET_MODULATION, word[0], word[1], word[2], word[3]]), "{params:?}: {new:?}");
        assert!(new.contains(&vec![SET_TX_PARAMS, 22, 0x04]));
        assert_eq!(new.last().unwrap(), &[SET_RX, 0xFF, 0xFF, 0xFF], "receiving again");
        assert_eq!((c.count(SET_TX), c.txen), (0, false), "{params:?}: the reconfiguration sent nothing");
        assert!(p.0.params_change().is_none());
        // a frame asked for now is charged at the new parameters and goes after the chip runs them
        queue(&mut p, 1, b"hi");
        s.step(&mut c, &mut p, 2_000);
        assert_eq!((c.count(SET_TX), c.txen), (1, true));
    }
}

#[test]
fn a_frame_queued_with_the_change_goes_after_the_chip_follows_in_the_same_pass() {
    let (mut c, mut p, mut s) = listening();
    let before = c.log.len();
    ask_params(&mut p, preset(869_525, 250_000, 11, 5));
    queue(&mut p, 1, b"hi");
    // the radio thread's next pass: reconfigure first, then the job (which `next_job` held back until then)
    s.step(&mut c, &mut p, 1_000);
    let new = &c.log[before..];
    let at = |op: u8| new.iter().position(|l| l[0] == op).unwrap();
    assert!(at(SET_RF_FREQUENCY) < at(SET_MODULATION) && at(SET_MODULATION) < at(SET_TX), "{new:?}");
}

#[test]
fn the_power_of_a_preset_reaches_the_chip() {
    let (mut c, mut p, mut s) = listening();
    ask_params(&mut p, RadioParams { tx_dbm: 14, ..RadioParams::DEFAULT });
    s.step(&mut c, &mut p, 1_000);
    assert!(c.log.iter().rev().any(|l| l == &[SET_TX_PARAMS, 14, 0x04]));
}

#[test]
fn a_refused_preset_does_not_touch_the_chip() {
    let (mut c, mut p, mut s) = listening();
    let before = c.log.len();
    ask_params(&mut p, preset(910_525, 62_500, 7, 5));
    s.step(&mut c, &mut p, 1_000);
    assert_eq!(c.log.len(), before, "not one command for a channel outside the plan");
}

#[test]
fn a_change_asked_while_a_frame_is_on_air_is_refused_and_the_chip_is_left_alone() {
    let (mut c, mut p, mut s) = listening();
    queue(&mut p, 1, &[1; 50]);
    s.step(&mut c, &mut p, 1_000);
    assert!(c.txen);
    let before = c.log.len();
    ask_params(&mut p, preset(869_525, 250_000, 11, 5));
    s.step(&mut c, &mut p, 1_500);
    assert_eq!(c.log.len(), before);
    assert!(c.txen && p.0.params() == RadioParams::DEFAULT);
}

#[test]
fn a_chip_brought_up_again_runs_the_parameters_in_force_not_the_default() {
    let (mut c, mut p, mut s) = listening();
    ask_params(&mut p, preset(869_525, 250_000, 11, 5));
    s.step(&mut c, &mut p, 1_000);
    // a fault, a reset, and the retry brings the chip up with the chosen preset
    s.fault(&mut c, &mut p, 2_000);
    assert_eq!(p.0.state(), RadioState::Fault);
    let n = c.log.len();
    s.step(&mut c, &mut p, 2_000 + RETRY_US + 1);
    let new = &c.log[n..];
    assert!(new.contains(&vec![SET_MODULATION, 11, 0x05, 1, 0]), "{new:?}");
}

// ---- the band sweep (#954) ----

use lichen_link::lora::{Event, SWEEP_EVERY_MS, SweepEnd};

const BAND: SweepPlan = SweepPlan::BAND;

fn ask_sweep(p: &mut Direct) {
    let mut b = [0u8; lichen_link::lora::BODY_MAX];
    let n = lichen_link::lora::Request::Sweep(BAND).encode(&mut b).unwrap();
    p.0.from_host(&b[..n]);
}

/// How the last sweep ended, its time and levels, from the bodies owed; the others are dropped.
fn sweep_status(p: &mut Direct) -> Option<(SweepEnd, u16, Vec<u8>)> {
    let mut out = [0u8; lichen_link::lora::BODY_MAX];
    let mut last = None;
    while let Some((pick, n)) = p.0.peek(&mut out) {
        p.0.sent(pick);
        if let Ok(Event::Sweep { end, took_ms, levels, .. }) = Event::decode(&out[..n]) {
            last = Some((end, took_ms, levels.to_vec()));
        }
    }
    last
}

/// One pass at `t`, or later when the driver's own waits have taken the clock past it; the time it ended.
fn pass(c: &mut Chip, p: &mut Direct, s: &mut Service, t: u64) -> u64 {
    c.us = c.us.max(t);
    s.step(c, p, c.us);
    c.us
}

/// A radio in the middle of a sweep, `steps` levels in, at `t`: passes 3 ms apart as in the C6's thread.
fn sweeping(steps: usize) -> (Chip, Direct, Service, u64) {
    let (mut c, mut p, mut s) = listening();
    let _ = sweep_status(&mut p);
    ask_sweep(&mut p);
    let mut t = pass(&mut c, &mut p, &mut s, 10_000);
    while c.count(GET_RSSI_INST) < steps {
        assert!(matches!(s.st, St::Sweep { .. }), "the sweep ended before {steps} levels were read");
        t = pass(&mut c, &mut p, &mut s, t + 3_000);
    }
    assert!(matches!(s.st, St::Sweep { .. }));
    (c, p, s, t)
}

/// The chip receives at `want` as `bring_up` or `reconfigure` leaves it, and nothing was ever sent.
fn back_at(c: &Chip, want: &RadioParams) {
    let last = |op: u8| c.log.iter().rev().find(|l| l[0] == op).unwrap().clone();
    assert_eq!(c.word, frf(want.freq_khz));
    let bw = bandwidth_code(want.bw_hz).unwrap();
    assert_eq!(last(SET_MODULATION)[..4], [SET_MODULATION, want.sf, bw, want.cr - 4]);
    assert_eq!(c.log.last().unwrap(), &[SET_RX, 0xFF, 0xFF, 0xFF]);
    silent(c);
}

fn silent(c: &Chip) {
    assert_eq!((c.count(SET_TX), c.txen, c.ignored), (0, false, 0));
    assert!(!c.order.contains(&"txen+"), "TXEN never rose");
}

#[test]
fn a_sweep_measures_every_step_sends_nothing_and_returns_to_the_mesh() {
    let (mut c, mut p, mut s) = listening();
    for i in 0..BAND.count {
        c.levels.insert(frf(BAND.khz(i)), 180 + i);
    }
    let _ = sweep_status(&mut p);
    ask_sweep(&mut p);
    let mut t = pass(&mut c, &mut p, &mut s, 10_000);
    assert!(c.log.contains(&vec![SET_MODULATION, 5, 0x01, 1, 0]), "SF5 at the 15.6 kHz filter");
    while matches!(s.st, St::Sweep { .. }) {
        t = pass(&mut c, &mut p, &mut s, t + 3_000);
    }
    let (end, _, levels) = sweep_status(&mut p).unwrap();
    assert_eq!((end, levels), (SweepEnd::Done, (180..204).collect()));
    back_at(&c, &RadioParams::DEFAULT);
    // and it hears the mesh again
    c.hear(&[9, 8, 7], true);
    s.step(&mut c, &mut p, t + 3_000);
    assert!(owed(&mut p).iter().any(|m| m.contains("Rx")));
}

/// A whole sweep of `plan` on the fake chip, the C6's thread sleeping 3 ms (its longest) after every pass.
fn whole_sweep(c: &mut Chip, p: &mut Direct, s: &mut Service, plan: SweepPlan) -> (SweepEnd, u16, Vec<u8>) {
    let _ = sweep_status(p);
    let mut body = [0u8; lichen_link::lora::BODY_MAX];
    let n = lichen_link::lora::Request::Sweep(plan).encode(&mut body).unwrap();
    p.0.from_host(&body[..n]);
    let mut t = pass(c, p, s, 10_000);
    while matches!(s.st, St::Sweep { .. }) {
        t = pass(c, p, s, t + 3_000);
    }
    sweep_status(p).unwrap()
}

/// The most steps the wire allows, still inside the band.
const WIDEST: SweepPlan = SweepPlan { start_khz: 869_410, step_khz: 7, count: 32 };

/// The fake chip counts no SPI time: on the badge 32 slow steps would take about 235 ms. The kernel asks for 24.
#[test]
fn the_longest_sweep_stays_inside_its_bound_with_a_level_at_every_step() {
    // the longest a step can be: two late reads, then a level
    for (plan, late, most_ms) in [(BAND, 0, 150), (WIDEST, 0, 200), (BAND, 2, 175), (WIDEST, 2, 230)] {
        let (mut c, mut p, mut s) = listening();
        assert!(late <= u32::from(NO_LEVEL_RETRIES));
        c.late_each_rx = late;
        let (end, took_ms, levels) = whole_sweep(&mut c, &mut p, &mut s, plan);
        assert_eq!((end, levels), (SweepEnd::Done, vec![220; usize::from(plan.count)]));
        // and not faster than the wait the chip was measured to need
        assert!((u16::from(plan.count) * 6..=most_ms).contains(&took_ms), "{took_ms} ms");
        assert!(most_ms < SWEEP_LIMIT_MS);
    }
}

#[test]
fn a_level_that_comes_late_is_waited_for() {
    let (mut c, mut p, mut s) = listening();
    c.late_reads = u32::from(NO_LEVEL_RETRIES);
    let (_, _, levels) = whole_sweep(&mut c, &mut p, &mut s, BAND);
    assert_eq!(levels, vec![220; 24]);
}

#[test]
fn a_step_the_chip_gives_no_level_for_says_so_and_the_longest_sweep_of_those_still_ends() {
    let (mut c, mut p, mut s) = listening();
    c.levels.insert(frf(BAND.khz(3)), SWEEP_NO_LEVEL);
    let (end, _, levels) = whole_sweep(&mut c, &mut p, &mut s, BAND);
    assert_eq!((end, levels[2], levels[3], levels[4]), (SweepEnd::Done, 220, SWEEP_NO_LEVEL, 220));
    let (mut c, mut p, mut s) = listening();
    c.late_reads = u32::MAX;
    let (end, took_ms, levels) = whole_sweep(&mut c, &mut p, &mut s, WIDEST);
    assert_eq!((end, levels), (SweepEnd::Done, vec![SWEEP_NO_LEVEL; 32]));
    assert!(took_ms < SWEEP_LIMIT_MS, "{took_ms} ms");
}

#[test]
fn a_sweep_that_takes_too_long_is_given_up_and_the_mesh_is_back() {
    let (mut c, mut p, mut s, _) = sweeping(5);
    let n = c.count(GET_RSSI_INST);
    s.step(&mut c, &mut p, 10_000 + u64::from(SWEEP_LIMIT_MS) * 1000);
    assert_eq!(c.count(GET_RSSI_INST), n, "no further step");
    assert_eq!(sweep_status(&mut p), Some((SweepEnd::Refused(SweepRefusal::Timeout), SWEEP_LIMIT_MS, vec![])));
    back_at(&c, &RadioParams::DEFAULT);
}

#[test]
fn the_mode_off_or_a_lost_session_during_a_sweep_puts_the_chip_to_sleep() {
    for lost in [false, true] {
        let (mut c, mut p, mut s, t) = sweeping(5);
        if lost {
            p.0.session_reset();
        } else {
            mode(&mut p, RadioMode::Off);
        }
        pass(&mut c, &mut p, &mut s, t + 3_000);
        assert_eq!(c.log.last().unwrap()[0], SET_SLEEP);
        assert_eq!(p.0.state(), RadioState::Off);
        silent(&c);
        let want = if lost { SweepEnd::Idle } else { SweepEnd::Refused(SweepRefusal::Off) };
        assert_eq!(sweep_status(&mut p).unwrap().0, want);
        // switched on again it listens to the mesh
        mode(&mut p, RadioMode::Rx);
        pass(&mut c, &mut p, &mut s, t + 6_000);
        back_at(&c, &RadioParams::DEFAULT);
    }
}

#[test]
fn a_mode_or_session_that_ends_and_returns_between_two_passes_still_ends_the_sweep() {
    for lost in [false, true] {
        let (mut c, mut p, mut s, t) = sweeping(5);
        if lost {
            p.0.session_reset();
        } else {
            mode(&mut p, RadioMode::Off);
        }
        mode(&mut p, RadioMode::Rx);
        pass(&mut c, &mut p, &mut s, t + 3_000);
        assert_eq!(s.st, St::Rx);
        back_at(&c, &RadioParams::DEFAULT);
    }
}

#[test]
fn a_chip_that_fails_during_a_sweep_or_on_the_way_back_is_a_fault_and_comes_back_at_the_mesh() {
    for on_the_way_back in [false, true] {
        let (mut c, mut p, mut s, mut t) = sweeping(if on_the_way_back { 23 } else { 5 });
        if on_the_way_back {
            c.errors = 0x0040; // the PLL did not lock: the restore's check sees it
        } else {
            c.dead = true;
        }
        t += 3_000;
        t = pass(&mut c, &mut p, &mut s, t);
        assert_eq!(p.0.state(), RadioState::Fault);
        assert_eq!(sweep_status(&mut p).unwrap(), (SweepEnd::Refused(SweepRefusal::Fault), 0, vec![]));
        silent(&c);
        (c.errors, c.dead) = (0, false);
        pass(&mut c, &mut p, &mut s, t + RETRY_US);
        assert_eq!(p.0.state(), RadioState::Ready);
        back_at(&c, &RadioParams::DEFAULT);
    }
}

#[test]
fn a_refused_sweep_does_not_touch_the_chip() {
    let (mut c, mut p, mut s, mut t) = sweeping(23);
    t += 3_000;
    t = pass(&mut c, &mut p, &mut s, t);
    let _ = sweep_status(&mut p);
    let n = c.log.len();
    ask_sweep(&mut p);
    pass(&mut c, &mut p, &mut s, t + 3_000);
    assert_eq!(sweep_status(&mut p).unwrap().0, SweepEnd::Refused(SweepRefusal::TooSoon));
    assert_eq!(c.log.len(), n);
    // and a radio kept busy asking is deaf once per interval
    let mut sweeps = 0;
    for ms in (0..60_000u64).step_by(3) {
        p.0.tick(3_600_000 + ms);
        ask_sweep(&mut p);
        let was = matches!(s.st, St::Sweep { .. });
        pass(&mut c, &mut p, &mut s, t + ms * 1000);
        sweeps += u32::from(!was && matches!(s.st, St::Sweep { .. }));
        let _ = sweep_status(&mut p);
    }
    assert_eq!(sweeps, 60_000 / u32::from(SWEEP_EVERY_MS) - 1);
}

#[test]
fn a_preset_and_a_frame_that_come_during_a_sweep_follow_it_in_that_order() {
    let (mut c, mut p, mut s, mut t) = sweeping(5);
    let sf11 = preset(869_525, 250_000, 11, 5);
    ask_params(&mut p, sf11);
    queue(&mut p, 1, b"hi");
    while c.count(SET_TX) == 0 {
        assert!(!c.txen && t < 1_000_000);
        t += 3_000;
        t = pass(&mut c, &mut p, &mut s, t);
    }
    assert_eq!(c.count(GET_RSSI_INST), 24, "the sweep was finished first");
    assert_eq!((c.word, c.txen), (frf(sf11.freq_khz), true), "sent at the parameters it was charged for");
    assert!(c.log.contains(&vec![SET_MODULATION, 11, 0x05, 1, 0]));
}

// ---- the bench trace (#954, feature `sweep-trace`) ----

/// The one sweep of a `sweep-trace` build, asked `k` sweep intervals in: its set-up number, time and levels.
#[cfg(feature = "sweep-trace")]
fn traced(c: &mut Chip, p: &mut Direct, s: &mut Service, k: u64) -> (u16, u16, Vec<u8>) {
    p.0.tick(3_600_000 + k * u64::from(SWEEP_EVERY_MS));
    let _ = sweep_status(p);
    ask_sweep(p);
    s.step(c, p, c.us);
    assert_eq!(s.st, St::Rx, "the whole trace in one pass");
    let mut out = [0u8; lichen_link::lora::BODY_MAX];
    while let Some((pick, n)) = p.0.peek(&mut out) {
        p.0.sent(pick);
        if let Ok(Event::Sweep { end, took_ms, plan, levels, .. }) = Event::decode(&out[..n]) {
            assert_eq!((end, plan.start_khz, plan.count), (SweepEnd::Done, BAND.start_khz, BAND.count));
            return (plan.step_khz, took_ms, levels.to_vec());
        }
    }
    panic!("no sweep status");
}

#[cfg(feature = "sweep-trace")]
#[test]
fn sweep_trace_reads_the_level_at_each_time_after_set_rx_and_returns_to_the_mesh() {
    let (mut c, mut p, mut s) = listening();
    c.status = 0x50; // in receive
    c.levels.insert(frf(BAND.start_khz), 251);
    let (set_up, took_ms, levels) = traced(&mut c, &mut p, &mut s, 1);
    let none = trace::TIMES_US.iter().filter(|&&at| at < 16_384).count();
    assert_eq!(set_up, 1);
    assert_eq!(levels, [vec![SWEEP_NO_LEVEL; none], vec![251; 24 - none]].concat());
    assert!((32..i32::from(SWEEP_LIMIT_MS)).contains(&i32::from(took_ms)), "{took_ms} ms");
    assert_eq!(c.read_at.len(), trace::TIMES_US.len());
    for (read, want) in c.read_at.iter().zip(trace::TIMES_US) {
        // the few us the commands before the level take
        assert!((u64::from(want)..u64::from(want) + 10).contains(read), "read at {read} us, not {want}");
    }
    back_at(&c, &RadioParams::DEFAULT);
}

#[cfg(feature = "sweep-trace")]
#[test]
fn sweep_trace_takes_the_next_set_up_each_time_and_counts_a_chip_not_receiving_as_0() {
    let (mut c, mut p, mut s) = listening();
    c.status = 0x20; // standby
    let want: [&[u8]; 7] = [
        &[SET_MODULATION, 7, 0x01, 1, 0],
        &[SET_MODULATION, 5, 0x01, 1, 0],
        &[SET_MODULATION, 7, 0x03, 1, 0],
        &[SET_MODULATION, 5, 0x03, 1, 0],
        &[SET_MODULATION, 5, 0x04, 1, 0],
        &[SET_MODULATION, 0x03, 0x41, 0x55, 0x09, 0x0E, 0x00, 0x13, 0xA9],
        &[SET_MODULATION, 7, 0x01, 1, 0],
    ];
    for (k, modulation) in (1u64..).zip(want) {
        let n = c.log.len();
        let (set_up, _, levels) = traced(&mut c, &mut p, &mut s, k);
        assert_eq!((u64::from(set_up), levels), ((k - 1) % 6 + 1, vec![0; 24]));
        let new = &c.log[n..];
        assert_eq!(new.iter().find(|l| l[0] == SET_MODULATION).unwrap(), modulation);
        let kind = new.iter().rev().find(|l| l[0] == SET_PACKET_TYPE).unwrap();
        assert_eq!(kind[1], 1, "back to LoRa");
        back_at(&c, &RadioParams::DEFAULT);
    }
}

#[test]
fn every_frame_leaves_with_both_corrections_set_and_one_that_waited_out_a_sweep_with_the_mesh_parameters() {
    let (mut c, mut p, mut s) = listening();
    let send = |c: &mut Chip, p: &mut Direct, s: &mut Service, seq, mut t| {
        let sent = c.at_tx.len();
        queue(p, seq, b"hi");
        while c.at_tx.len() == sent {
            assert!(t < 2_000_000);
            t = pass(c, p, s, t + 3_000);
        }
        c.flags = IRQ_TX_DONE;
        pass(c, p, s, t + 3_000)
    };
    let t = send(&mut c, &mut p, &mut s, 1, 0);
    // a frame that arrives during a sweep, with no change of preset
    ask_sweep(&mut p);
    let t = pass(&mut c, &mut p, &mut s, t + 3_000);
    assert!(matches!(s.st, St::Sweep { .. }));
    let t = send(&mut c, &mut p, &mut s, 2, t);
    assert_eq!(c.count(GET_RSSI_INST), 24, "after the sweep");
    // and after a preset change
    ask_params(&mut p, preset(869_525, 250_000, 11, 5));
    send(&mut c, &mut p, &mut s, 3, t);
    let [first, after_sweep, preset] = &c.at_tx[..] else { panic!("three frames") };
    assert_eq!(first.modulation, [SET_MODULATION, 7, 0x03, 1, 0]);
    assert_eq!((&after_sweep.modulation, &after_sweep.packet), (&first.modulation, &first.packet));
    assert_eq!(preset.modulation[..3], [SET_MODULATION, 11, 0x05]);
    assert!(c.at_tx.iter().all(|f| f.corrected == (true, true)));
}
