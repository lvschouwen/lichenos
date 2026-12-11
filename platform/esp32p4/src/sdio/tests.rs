extern crate std;

use super::essl::*;
use super::*;
use crate::sdmmc::fake::{host, kbuf, Card as FakeCard, DataReply, FakeBus, Reply, BUF};
use std::collections::HashMap;
use std::vec;
use std::vec::Vec;

/// A scripted ESP SDIO slave: CCCR, FBR and CIS bytes, the SLCHOST counters, and faults to inject.
struct C6 {
    f0: HashMap<u32, u8>,
    ocr: u32,
    /// CMD5 replies that are not ready yet.
    busy: u32,
    /// FN_READY reads before function 1 is ready (u32::MAX: never).
    ready_after: u32,
    hs: bool,
    /// Keep this block size whatever is written.
    stuck_block: Option<u16>,
    /// Command index -> what it gets instead of the normal answer.
    faults: HashMap<u8, Reply>,
    data_fault: Option<DataReply>,
    token: u32,
    pkt_len: u32,
    regs_written: Vec<(u32, u32)>,
    tx: Vec<(u32, Vec<u8>)>,
    rx: Vec<u8>,
}

const R5_OK: u32 = 0x10 << 8; // IO_CURRENT_STATE = CMD

impl C6 {
    fn new() -> C6 {
        let mut f0 = HashMap::new();
        f0.insert(CCCR_REV, 0x32);
        f0.insert(CCCR_SD_REV, 0x02);
        f0.insert(CCCR_CARD_CAP, 0x00); // not low speed: 4-bit is mandatory
        for (i, b) in [0x00u8, 0x10, 0x00].iter().enumerate() {
            f0.insert(CCCR_CISPTR + i as u32, *b); // CIS at 0x1000
        }
        // CIS: a NULL, a FUNCID tuple, then MANFID 0x0092 / 0x6666, END.
        let cis = [0x00, 0x21, 0x02, 0x0C, 0x00, 0x20, 0x04, 0x92, 0x00, 0x66, 0x66, 0xFF];
        for (i, b) in cis.iter().enumerate() {
            f0.insert(0x1000 + i as u32, *b);
        }
        C6 {
            f0,
            ocr: 1 << 28 | 0x00FF_8000,
            busy: 2,
            ready_after: 3,
            hs: true,
            stuck_block: None,
            faults: HashMap::new(),
            data_fault: None,
            token: 0,
            pkt_len: 0,
            regs_written: Vec::new(),
            tx: Vec::new(),
            rx: Vec::new(),
        }
    }

    fn cmd52(&mut self, arg: u32) -> u32 {
        let write = arg >> 31 != 0;
        let func = (arg >> 28) & 7;
        let raw = arg & 1 << 27 != 0;
        let reg = (arg >> 9) & 0x1_FFFF;
        let mut data = arg as u8;
        if func != 0 {
            return R5_OK | if write { data as u32 } else { 0 };
        }
        if write {
            if reg == CCCR_HIGHSPEED {
                data = if self.hs { HS_SUPPORT | (data & HS_ENABLE) } else { 0 };
            }
            if let Some(b) = self.stuck_block {
                if reg == FBR1 + CCCR_BLKSIZEL || reg == FBR1 + CCCR_BLKSIZEL + 1 {
                    data = b.to_le_bytes()[(reg & 1) as usize];
                }
            }
            self.f0.insert(reg, data);
            return R5_OK | if raw { data as u32 } else { arg & 0xFF };
        }
        let mut v = self.f0.get(&reg).copied().unwrap_or(0);
        if reg == CCCR_FN_READY {
            if self.ready_after == 0 {
                v = self.f0.get(&CCCR_FN_ENABLE).copied().unwrap_or(0);
            } else if self.ready_after != u32::MAX {
                self.ready_after -= 1;
            }
        }
        R5_OK | v as u32
    }
}

impl FakeCard for C6 {
    fn cmd(&mut self, _slot: u32, index: u8, arg: u32) -> Reply {
        if let Some(r) = self.faults.get(&index) {
            return *r;
        }
        match index {
            GO_IDLE => Reply::Short(0),
            IO_SEND_OP_COND if arg == 0 => Reply::Short(self.ocr),
            IO_SEND_OP_COND => {
                if self.busy > 0 {
                    self.busy -= 1;
                    return Reply::Short(self.ocr);
                }
                Reply::Short(1 << 31 | self.ocr)
            }
            SEND_RELATIVE_ADDR => Reply::Short(0x0001_0000 | 0x1E00),
            SELECT_CARD => Reply::Short(0x0700),
            IO_RW_DIRECT => Reply::Short(self.cmd52(arg)),
            IO_RW_EXTENDED => Reply::Short(R5_OK),
            _ => Reply::Timeout,
        }
    }
    fn data(&mut self, _: u32, _: u8, arg: u32, write: bool, bytes: &mut [u8]) -> DataReply {
        if let Some(f) = self.data_fault {
            return f;
        }
        let reg = (arg >> 9) & 0x1_FFFF;
        match (write, reg) {
            (false, TOKEN_RDATA) => bytes.copy_from_slice(&(self.token << 16).to_le_bytes()),
            (false, PKT_LEN) => bytes.copy_from_slice(&self.pkt_len.to_le_bytes()),
            (false, INT_RAW) => bytes.copy_from_slice(&NEW_PACKET_INTR.to_le_bytes()),
            (false, INT_ST) => bytes.copy_from_slice(&0u32.to_le_bytes()),
            (true, r) if r < 0x400 => self.regs_written.push((r, u32::from_le_bytes(bytes[..4].try_into().unwrap()))),
            (true, r) => self.tx.push((r, bytes.to_vec())),
            (false, _) => {
                let n = bytes.len().min(self.rx.len());
                bytes[..n].copy_from_slice(&self.rx[..n]);
                self.rx.drain(..n);
            }
        }
        DataReply::Ok
    }
}

#[test]
fn cmd52_arguments() {
    // IDF: SD_ARG_CMD52_WRITE | func << 28 | EXCHANGE | reg << 9 | data.
    assert_eq!(cmd52_arg(false, 0, CCCR_REV, 0, false), 0);
    assert_eq!(cmd52_arg(true, 0, CCCR_HIGHSPEED, 2, true), 1 << 31 | 1 << 27 | 0x13 << 9 | 2);
    assert_eq!(cmd52_arg(true, 1, 0x1_FFFF, 0xAB, false), 1 << 31 | 1 << 28 | 0x1_FFFF << 9 | 0xAB);
    assert_eq!(cmd52_arg(false, 9, 0x2_0000, 0, false), 1 << 28, "function and register masked");
}

#[test]
fn cmd53_arguments() {
    assert_eq!(cmd53_arg(false, 1, false, true, 0x44, 4), Some(1 << 28 | 1 << 26 | 0x44 << 9 | 4));
    assert_eq!(
        cmd53_arg(true, 1, true, true, END - 1024, 2),
        Some(1 << 31 | 1 << 28 | 1 << 27 | 1 << 26 | (END - 1024) << 9 | 2)
    );
    assert_eq!(cmd53_arg(false, 1, false, true, 0, 512), Some(1 << 28 | 1 << 26), "512 bytes is count 0");
    assert_eq!(cmd53_arg(false, 1, true, true, 0, 511).map(|a| a & 0x1FF), Some(511));
    assert_eq!(cmd53_arg(false, 1, true, true, 0, 512), None);
    assert_eq!(cmd53_arg(false, 1, false, true, 0, 513), None);
    assert_eq!(cmd53_arg(false, 1, false, true, 0, 0), None);
    assert_eq!(cmd53_arg(false, 1, false, true, 0x2_0000, 4), None);
    assert_eq!(cmd53_arg(false, 8, false, true, 0, 4), None);
}

#[test]
fn response_parsing() {
    assert_eq!(r5(R5_OK | 0x5A), Ok(0x5A));
    assert_eq!(r5(0xC0 << 8 | 1), Ok(1), "CRC and illegal flags report on the previous command");
    assert_eq!(r5(0x08 << 8), Err(Error::R5(0x08)));
    assert_eq!(r5(0x01 << 8), Err(Error::R5(0x01)));
    assert_eq!(r5(0x02 << 8), Err(Error::R5(0x02)));
    let o = Ocr(1 << 31 | 2 << 28 | 1 << 27 | 0x30_0000);
    assert!(o.ready() && o.memory());
    assert_eq!((o.functions(), o.voltages()), (2, 0x30_0000));
}

fn init_with(c6: C6, cfg: &Config) -> (Result<Card, Error>, Host<FakeBus<C6>>, Vec<Width>) {
    let mut h = host(c6);
    let mut widths = Vec::new();
    let r = init(&mut h, cfg, &mut |w| widths.push(w));
    (r, h, widths)
}

#[test]
fn init_brings_the_c6_up() {
    let (r, mut h, widths) = init_with(C6::new(), &DEFAULT);
    let card = r.unwrap();
    assert_eq!((card.rca, card.cccr_rev, card.sd_rev, card.cis), (1, 0x32, 0x02, 0x1000));
    assert_eq!(card.manfid, Some((0x0092, 0x6666)));
    assert_eq!((card.block, card.width, card.high_speed, card.hz), (512, Width::Four, true, 50_000_000));
    assert_eq!(widths, [Width::One, Width::Four]);
    let b = h.bus();
    let order: Vec<u8> = b.cmds.iter().map(|c| c.1).take(7).collect();
    assert_eq!(order, [52, 0, 5, 5, 5, 5, 3]); // reset, idle, probe, two busy, ready, RCA
    assert!(b.cmds.contains(&(1, SELECT_CARD, 1 << 16)));
    assert!(b.cmds.iter().all(|c| c.0 == 1), "slot 1 only");
    let f0 = &b.card.f0;
    assert_eq!((f0[&CCCR_FN_ENABLE], f0[&CCCR_INT_ENABLE], f0[&CCCR_BUS_WIDTH]), (FN1, 1 | FN1, BUS_WIDTH_4));
    assert_eq!((f0[&(FBR1 + 0x10)], f0[&(FBR1 + 0x11)]), (0x00, 0x02));
    assert_eq!(b.card.cmd52(cmd52_arg(false, 0, CCCR_HIGHSPEED, 0, false)) as u8, HS_SUPPORT | HS_ENABLE);
    // The ladder ended on the 200 MHz SDIO PLL / 4.
    assert_eq!(b.host_clocks.last(), Some(&(sdmmc::Source::Sdio200, 4)));
    // The CMD5 with arguments offered only what both sides take.
    assert!(b.cmds.contains(&(1, IO_SEND_OP_COND, 0x0030_0000)));
}

#[test]
fn rungs_follow_speed_mode() {
    assert_eq!(rungs(50_000_000, true), [20_000_000, 40_000_000, 50_000_000]);
    assert_eq!(rungs(50_000_000, false), [20_000_000, 0, 0]);
    assert_eq!(rungs(40_000_000, true), [20_000_000, 40_000_000, 0]);
    assert_eq!(rungs(10_000_000, true), [0; 3]);
}

#[test]
fn without_high_speed_the_ladder_stops_at_20() {
    let mut c6 = C6::new();
    c6.hs = false;
    let card = init_with(c6, &DEFAULT).0.unwrap();
    assert_eq!((card.high_speed, card.hz), (false, 20_000_000));
}

#[test]
fn without_the_sdio_pll_the_ladder_drops_back_to_40() {
    let mut h = host(C6::new());
    h.bus().pll200 = false;
    let card = init(&mut h, &DEFAULT, &mut |_| {}).unwrap();
    assert_eq!(card.hz, 40_000_000);
    assert_eq!(h.bus().host_clocks.last(), Some(&(sdmmc::Source::Pll160, 4)));
    assert_eq!(read_byte(&mut h, 0, CCCR_REV), Ok(0x32), "the slot still works");
}

#[test]
fn a_one_bit_card_stays_one_bit() {
    let mut c6 = C6::new();
    c6.f0.insert(CCCR_CARD_CAP, CAP_LSC); // low speed without 4BLS
    let (r, _, widths) = init_with(c6, &DEFAULT);
    assert_eq!(r.unwrap().width, Width::One);
    assert_eq!(widths, [Width::One]);
}

#[test]
fn a_crc_error_fails_init() {
    let mut c6 = C6::new();
    c6.faults.insert(SEND_RELATIVE_ADDR, Reply::Crc(0x0001_0000));
    assert_eq!(init_with(c6, &DEFAULT).0, Err(Error::Host(sdmmc::Error::CmdCrc)));
}

#[test]
fn a_silent_card_times_out() {
    let mut c6 = C6::new();
    c6.faults.insert(IO_SEND_OP_COND, Reply::Timeout);
    let (r, h, _) = init_with(c6, &DEFAULT);
    assert_eq!(r, Err(Error::Host(sdmmc::Error::CmdTimeout)));
    assert!(!h.is_dead());
}

#[test]
fn a_card_that_stays_busy_is_not_ready() {
    let mut c6 = C6::new();
    c6.busy = u32::MAX;
    let (r, mut h, _) = init_with(c6, &DEFAULT);
    assert_eq!(r, Err(Error::NotReady));
    assert!(h.bus().delays >= (OP_COND_TRIES * OP_COND_PAUSE_US) as u64);
    assert!(h.bus().delays < 2 * (OP_COND_TRIES * OP_COND_PAUSE_US) as u64, "bounded");
}

#[test]
fn function_1_that_never_readies_fails_bounded() {
    let mut c6 = C6::new();
    c6.ready_after = u32::MAX;
    let (r, mut h, _) = init_with(c6, &DEFAULT);
    assert_eq!(r, Err(Error::NotReady));
    let reads = h.bus().cmds.iter().filter(|c| c.1 == 52 && (c.2 >> 9) & 0x1_FFFF == CCCR_FN_READY).count();
    assert_eq!(reads, READY_TRIES as usize);
}

#[test]
fn an_io_less_card_is_refused() {
    let mut c6 = C6::new();
    c6.ocr = 0x00FF_8000; // no functions
    assert_eq!(init_with(c6, &DEFAULT).0, Err(Error::NotIo));
    let mut c6 = C6::new();
    c6.ocr = 1 << 28 | 0x0000_8000; // no voltage in our window
    assert_eq!(init_with(c6, &DEFAULT).0, Err(Error::NotIo));
}

#[test]
fn a_block_size_not_kept_is_reported() {
    let mut c6 = C6::new();
    c6.stuck_block = Some(256);
    assert_eq!(init_with(c6, &DEFAULT).0, Err(Error::BlockSize(256)));
    assert_eq!(init_with(C6::new(), &Config { block: 0, ..DEFAULT }).0, Err(Error::Arg));
}

#[test]
fn the_cis_walk_is_bounded() {
    let mut c6 = C6::new();
    for i in 0..0x400 {
        c6.f0.insert(0x1000 + i, 0x00); // NULL tuples, no END
    }
    let (r, mut h, _) = init_with(c6, &DEFAULT);
    assert_eq!(r.unwrap().manfid, None);
    let cis_reads = h.bus().cmds.iter().filter(|c| (c.2 >> 9) & 0x1_FFFF >= 0x1000 && c.1 == 52).count();
    assert_eq!(cis_reads, CIS_WALK as usize);
}

#[test]
fn shared_register_addresses_follow_essl() {
    let idf = |pos: u32| 0x6C + pos + if pos > 23 { 4 } else { 0 } + if pos > 31 { 12 } else { 0 };
    for pos in 0..60 {
        let p = if pos >= 28 { pos + 4 } else { pos };
        assert_eq!(conf_w(pos), Some(idf(p)), "{pos}");
    }
    assert_eq!((conf_w(0), conf_w(23), conf_w(24), conf_w(28)), (Some(0x6C), Some(0x83), Some(0x88), Some(0x9C)));
    assert_eq!(conf_w(60), None);
}

#[test]
fn counters_wrap() {
    assert_eq!(token(0x0ABC_1234), 0xABC);
    assert_eq!(pkt_len(0xFFF1_2345), 0x1_2345);
    assert_eq!(tx_free(5, 3), 2);
    assert_eq!(tx_free(2, 0xFFE), 4); // the slave's 12-bit counter wrapped
    assert_eq!(rx_pending(0x10, 0xF_FFF0), 0x20);
    assert_eq!(rx_pending(100, 100), 0);
}

#[test]
fn packet_plans() {
    let p = |n| plan(n).unwrap();
    assert_eq!(
        p(1030),
        [
            Some(Part { off: 0, addr: END - 1030, len: 1024, blocks: true }),
            Some(Part { off: 1024, addr: END - 6, len: 8, blocks: false })
        ]
    );
    assert_eq!(p(512), [Some(Part { off: 0, addr: END - 512, len: 512, blocks: true }), None]);
    assert_eq!(p(3), [None, Some(Part { off: 0, addr: END - 3, len: 4, blocks: false })]);
    assert_eq!(plan(0), None);
    assert_eq!(plan(END), None);
}

fn up() -> Host<FakeBus<C6>> {
    let mut h = host(C6::new());
    init(&mut h, &DEFAULT, &mut |_| {}).unwrap();
    h
}

#[test]
fn a_packet_goes_out_when_the_slave_has_buffers() {
    let mut h = up();
    let scratch = kbuf(BUF, 64).unwrap();
    let buf = kbuf(BUF + 0x1000, 2048).unwrap();
    let mut link = Link::new(512);
    assert_eq!(link.send(&mut h, &scratch, &buf, 1030), Err(Error::NoRoom)); // token 0: no buffers
    h.bus().card.token = 3;
    assert_eq!(link.send(&mut h, &scratch, &buf, 1030), Ok(()));
    assert_eq!(link.tx_sent, 3);
    let tx = &h.bus().card.tx;
    assert_eq!((tx[0].0, tx[0].1.len()), (END - 1030, 1024));
    assert_eq!((tx[1].0, tx[1].1.len()), (END - 6, 8));
    assert_eq!(link.send(&mut h, &scratch, &buf, 1), Err(Error::NoRoom), "all three used");
}

#[test]
fn a_packet_comes_in_when_the_slave_has_bytes() {
    let mut h = up();
    let scratch = kbuf(BUF, 64).unwrap();
    let buf = kbuf(BUF + 0x1000, 1024).unwrap();
    let mut link = Link::new(512);
    h.bus().card.pkt_len = 600;
    h.bus().card.rx = (0..600u32).map(|i| i as u8).collect();
    assert_eq!(link.recv(&mut h, &scratch, &buf, 600), Ok(()));
    assert_eq!(link.rx_got, 600);
    assert_eq!(h.bus().byte(BUF + 0x1000 + 599), (599 % 256) as u8);
    assert_eq!(link.recv(&mut h, &scratch, &buf, 4), Err(Error::NoRoom));
}

#[test]
fn interrupt_registers() {
    let mut h = up();
    let s = kbuf(BUF, 64).unwrap();
    assert_eq!(Link::intr(&mut h, &s), Ok((NEW_PACKET_INTR, 0)));
    Link::clear_intr(&mut h, &s, NEW_PACKET_INTR).unwrap();
    Link::set_intr_ena(&mut h, &s, NEW_PACKET_INTR).unwrap();
    assert_eq!(h.bus().card.regs_written, vec![(INT_CLR, NEW_PACKET_INTR), (FUNC1_INT_ENA, NEW_PACKET_INTR)]);
    Link::send_slave_intr(&mut h, 0x5).unwrap();
    assert_eq!(h.bus().cmds.last().map(|c| c.2), Some(cmd52_arg(true, 1, CONF_W7, 5, false)));
    assert_eq!(Link::write_conf(&mut h, 60, 0), Err(Error::Arg));
}

#[test]
fn a_failed_cmd53_aborts_the_function() {
    let mut h = up();
    let s = kbuf(BUF, 64).unwrap();
    h.bus().card.data_fault = Some(DataReply::Crc);
    assert_eq!(Link::read_reg(&mut h, &s, PKT_LEN), Err(Error::Host(sdmmc::Error::DataCrc)));
    assert_eq!(h.bus().cmds.last().map(|c| c.2), Some(cmd52_arg(true, 0, CCCR_CTL, 1, false)));
    assert!(!h.is_dead());
}

#[test]
fn a_psram_buffer_never_reaches_the_link() {
    // The link takes `KernelBuf`s only, and PSRAM never becomes one.
    assert!(kbuf(0x4800_0000, 2048).is_err());
}

/// review-722 M1: the SDIO PLL is selected but gives no clock. The ladder falls back to 40 MHz and slot 0 still works.
#[test]
fn a_clockless_sdio_pll_falls_back_to_40_and_slot_0_works() {
    let mut h = host(C6::new());
    h.bus().pll200_dead = true;
    let card = init(&mut h, &DEFAULT, &mut |_| {}).unwrap();
    assert_eq!(card.hz, 40_000_000);
    assert!(!h.is_dead());
    assert_eq!(read_byte(&mut h, 0, CCCR_REV), Ok(0x32));
    // Slot 0 reaches its bus again (nothing sits there in this fake, so the card stays silent: a timeout, not Stuck).
    let r = h.transact(Slot::Card, &Cmd::new(13, 0, Resp::Short), None);
    assert_eq!(r, Err(sdmmc::Error::CmdTimeout));
    assert_eq!(h.bus().cmds.last().map(|c| (c.0, c.1)), Some((0, 13)));
}

#[test]
fn the_stepped_probe_waits_between_steps_and_never_in_place() {
    let mut h = host(C6 { busy: 3, ready_after: 0, ..C6::new() });
    let mut p = Probe::new();
    let mut waits = Vec::new();
    let card = loop {
        let before = h.bus().delays;
        let s = p.step(&mut h, &DEFAULT, &mut |_| {});
        // the clock settling of a divider change is the only wait inside a step
        assert!(h.bus().delays - before < 1_000, "{s:?}");
        match s {
            Step::Wait(us) => waits.push(us),
            Step::Ready(c) => break c,
            Step::Failed(e) => panic!("{e:?}"),
        }
    };
    assert_eq!(card.width, Width::Four);
    assert_eq!(waits, [GO_IDLE_PAUSE_US, OP_COND_PAUSE_US, OP_COND_PAUSE_US, OP_COND_PAUSE_US]);
}
