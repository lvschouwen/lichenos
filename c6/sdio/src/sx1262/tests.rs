//! The driver against a fake chip that keeps registers, a buffer and the IRQ flags, and records every command and every
//! edge of TXEN. Nothing here touches a radio.
use super::*;
use std::vec::Vec;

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
        self.resets += 1;
        self.flags = 0;
    }
    fn wait_ready(&mut self) -> bool {
        !self.dead
    }
    fn transfer(&mut self, head: &[u8], data: &[u8], out: &mut [u8]) {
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
            SET_TX => self.txen_at_set_tx.push(self.txen),
            WRITE_BUFFER => self.tx_buf = data.to_vec(),
            GET_IRQ => out.copy_from_slice(&self.flags.to_be_bytes()),
            CLEAR_IRQ => self.flags = 0,
            GET_RX_BUFFER => out.copy_from_slice(&[self.rx.len() as u8, 0]),
            READ_BUFFER => out.copy_from_slice(&self.rx[..out.len()]),
            // -97 dBm, SNR -3 dB
            GET_PACKET_STATUS => out.copy_from_slice(&[194, (-12i8) as u8, 0]),
            _ => {}
        }
        self.log.push(all);
    }
    fn txen(&mut self, on: bool) {
        self.txen = on;
    }
    fn dio1(&mut self) -> bool {
        self.flags != 0
    }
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
    // 869.618 MHz as every peer programs it
    assert_eq!(FRF, ((869_618_000u32 as f32 / 1e6) * 33_554_432.0 / 32.0) as u32);
    assert!(sent(&[SET_RF_FREQUENCY, 0x36, 0x59, 0xE3, 0x40]));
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
        fn dio1(&mut self) -> bool {
            false
        }
    }
    assert_eq!(bring_up(&mut Deaf), Err(Fault));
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
    assert_eq!(c.log.last().unwrap()[0], SET_SLEEP);
    assert_eq!(c.count(SET_TX), 1);
}
