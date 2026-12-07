extern crate std;

use super::*;
use crate::sdmmc::fake::{host, kbuf, Card as FakeCard, DataReply, FakeBus, Reply, BUF};
use std::collections::HashMap;
use std::vec::Vec;

/// A scripted SD memory card: v1 or v2, standard or high capacity, a power-up of `busy` ACMD41 rounds, blocks in a map.
struct Sd {
    present: bool,
    v2: bool,
    hc: bool,
    busy: u32,
    csd: [u32; 4],
    blocks: HashMap<u32, [u8; 512]>,
    /// Command index -> the R1 it answers instead (error injection).
    r1_faults: HashMap<u8, u32>,
    data_fault: Option<DataReply>,
    app: bool,
}

const RCA: u32 = 0x1234;
const TRAN: u32 = R1_STATE_TRAN << 9 | 1 << 8; // transfer state, READY_FOR_DATA

fn set_bits(r: &mut [u32; 4], start: u32, len: u32, v: u32) {
    for i in 0..len {
        let b = start + i;
        if v >> i & 1 != 0 {
            r[(b / 32) as usize] |= 1 << (b % 32);
        }
    }
}

/// SDHC CSD (structure 1) for `sectors` (a multiple of 1024).
fn csd_v2(sectors: u64) -> [u32; 4] {
    let mut r = [0; 4];
    set_bits(&mut r, 126, 2, 1);
    set_bits(&mut r, 48, 22, (sectors / 1024 - 1) as u32);
    r
}

/// SDSC CSD (structure 0): (c_size + 1) << (mult + 2) blocks of 2^bl_len bytes.
fn csd_v1(c_size: u32, mult: u32, bl_len: u32) -> [u32; 4] {
    let mut r = [0; 4];
    set_bits(&mut r, 80, 4, bl_len);
    set_bits(&mut r, 62, 12, c_size);
    set_bits(&mut r, 47, 3, mult);
    r
}

impl Sd {
    fn sdhc() -> Sd {
        Sd {
            present: true,
            v2: true,
            hc: true,
            busy: 3,
            csd: csd_v2(1 << 21), // 1 GiB
            blocks: HashMap::new(),
            r1_faults: HashMap::new(),
            data_fault: None,
            app: false,
        }
    }
    fn sdsc() -> Sd {
        Sd { v2: false, hc: false, csd: csd_v1(4095, 7, 10), ..Sd::sdhc() } // 4096 << 9 blocks of 1 KiB: 2 GiB
    }
}

impl FakeCard for Sd {
    fn cmd(&mut self, slot: u32, index: u8, arg: u32) -> Reply {
        assert_eq!(slot, 0, "the SD card is slot 0");
        // CMD0 expects no response, so the controller raises no timeout for it even with no card.
        if !self.present {
            return if index == GO_IDLE { Reply::Short(0) } else { Reply::Timeout };
        }
        let app = core::mem::replace(&mut self.app, false);
        if let Some(r) = self.r1_faults.get(&index) {
            return Reply::Short(*r);
        }
        match (app, index) {
            (_, GO_IDLE) => Reply::Short(0),
            (_, SEND_IF_COND) if self.v2 => Reply::Short(arg & 0xFFF),
            (_, SEND_IF_COND) => Reply::Timeout,
            (_, APP_CMD) => {
                self.app = true;
                Reply::Short(1 << 5)
            }
            (true, ACMD_SEND_OP_COND) => {
                let hcs = if self.hc && arg & OCR_HCS != 0 { OCR_HCS } else { 0 };
                if self.busy > 0 {
                    self.busy -= 1;
                    Reply::Short(OCR_VOLTAGES)
                } else {
                    Reply::Short(OCR_READY | OCR_VOLTAGES | hcs)
                }
            }
            (true, ACMD_SET_BUS_WIDTH) => Reply::Short(TRAN),
            (_, ALL_SEND_CID) => Reply::Long([1, 2, 3, 4]),
            (_, SEND_RELATIVE_ADDR) => Reply::Short(RCA << 16 | 0x0500),
            (_, SEND_CSD) => Reply::Long(self.csd),
            (_, SELECT_CARD | SET_BLOCKLEN | SEND_STATUS | READ_SINGLE | WRITE_SINGLE) => Reply::Short(TRAN),
            _ => Reply::Timeout,
        }
    }
    fn data(&mut self, _slot: u32, index: u8, arg: u32, write: bool, bytes: &mut [u8]) -> DataReply {
        if let Some(f) = self.data_fault {
            return f;
        }
        assert_eq!(bytes.len(), 512);
        match (index, write) {
            (WRITE_SINGLE, true) => {
                let mut b = [0; 512];
                b.copy_from_slice(bytes);
                self.blocks.insert(arg, b);
            }
            (READ_SINGLE, false) => bytes.copy_from_slice(&self.blocks.get(&arg).copied().unwrap_or([0xEE; 512])),
            _ => panic!("data on CMD{index}"),
        }
        DataReply::Ok
    }
}

fn bring_up(h: &mut Host<FakeBus<Sd>>) -> (Result<Card, Error>, u32) {
    let mut p = Probe::new();
    let mut waits = 0;
    loop {
        match p.step(h) {
            Step::Wait(us) => {
                assert_eq!(us, OP_COND_PAUSE_US);
                waits += 1;
                assert!(waits <= OP_COND_TRIES, "the probe ends by itself");
            }
            Step::Ready(c) => return (Ok(c), waits),
            Step::Failed(e) => return (Err(e), waits),
        }
    }
}

fn indices(h: &mut Host<FakeBus<Sd>>) -> Vec<u8> {
    h.bus().cmds.iter().map(|c| c.1).collect()
}

#[test]
fn an_sdhc_card_comes_up_four_bits_wide_at_20_mhz_in_steps() {
    let mut h = host(Sd::sdhc());
    let (card, waits) = bring_up(&mut h);
    let card = card.unwrap();
    assert_eq!(waits, 3, "one Wait per busy ACMD41 round, never a spin");
    assert_eq!((card.rca, card.high_capacity, card.sectors), (RCA as u16, true, 1 << 21));
    assert_eq!((card.width, card.hz, card.cid, card.write_protected), (Width::Four, 20_000_000, [1, 2, 3, 4], false));
    let c = indices(&mut h);
    assert_eq!(&c[..2], &[GO_IDLE, SEND_IF_COND]);
    assert!(!c.contains(&SET_BLOCKLEN), "an SDHC block is 512 bytes already");
    let acmd41: Vec<u32> = h.bus().cmds.iter().filter(|c| c.1 == ACMD_SEND_OP_COND).map(|c| c.2).collect();
    assert_eq!(acmd41.len(), 4);
    assert!(acmd41.iter().all(|a| *a == OCR_VOLTAGES | OCR_HCS));
    assert!(h.bus().cmds.contains(&(0, ACMD_SET_BUS_WIDTH, BUS_WIDTH_4)));
    assert!(h.bus().cmds.contains(&(0, SELECT_CARD, RCA << 16)));
    assert_eq!(*c.last().unwrap(), SEND_STATUS, "the new clock is proven by a status read");
    // 20 MHz from PLL_F160M (no SDIO PLL), CTYPE bit 0 = four lines on slot 0
    assert_eq!(h.bus().host_clocks.last(), Some(&(crate::clock::sdmmc::Source::Pll160, 8)));
    assert_eq!(h.bus().reg(sdmmc::CTYPE) & 1, 1);
}

#[test]
fn a_v1_card_gets_byte_addresses_and_a_block_length() {
    let mut h = host(Sd::sdsc());
    let card = bring_up(&mut h).0.unwrap();
    assert!(!card.high_capacity);
    assert_eq!(card.sectors, 4096 << 9 << 1, "1 KiB blocks count twice");
    assert!(h.bus().cmds.contains(&(0, SET_BLOCKLEN, 512)));
    assert!(h.bus().cmds.iter().filter(|c| c.1 == ACMD_SEND_OP_COND).all(|c| c.2 == OCR_VOLTAGES), "no HCS for v1");
    assert_eq!(block_arg(&card, 3), Ok(3 * 512));
}

#[test]
fn an_empty_slot_is_absent_after_three_commands_and_never_waits() {
    let mut h = host(Sd { present: false, ..Sd::sdhc() });
    assert_eq!(bring_up(&mut h), (Err(Error::Absent), 0));
    assert_eq!(indices(&mut h), [GO_IDLE, SEND_IF_COND, APP_CMD]);
    assert!(!h.is_dead(), "a missing card leaves the host usable");
}

#[test]
fn a_card_that_never_powers_up_is_not_ready_after_a_second_of_rounds() {
    let mut h = host(Sd { busy: u32::MAX, ..Sd::sdhc() });
    assert_eq!(bring_up(&mut h), (Err(Error::NotReady), OP_COND_TRIES - 1));
    let mut p = Probe::new();
    p.state = State::Done;
    assert_eq!(p.step(&mut h), Step::Failed(Error::NotReady), "a finished probe stays finished");
}

#[test]
fn a_wrong_if_cond_echo_is_unusable() {
    struct Odd(Sd);
    impl FakeCard for Odd {
        fn cmd(&mut self, s: u32, i: u8, a: u32) -> Reply {
            if i == SEND_IF_COND {
                return Reply::Short(0x155);
            }
            self.0.cmd(s, i, a)
        }
    }
    let mut h = host(Odd(Sd::sdhc()));
    let mut p = Probe::new();
    assert_eq!(p.step(&mut h), Step::Failed(Error::Unusable));
}

#[test]
fn a_block_written_reads_back_through_the_bounce_buffer() {
    let mut h = host(Sd::sdhc());
    let card = bring_up(&mut h).0.unwrap();
    let bounce = kbuf(BUF, 512).unwrap();
    let mut data = [0u8; 512];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i * 7 + 3) as u8;
    }
    write_block(&mut h, &card, 9, &bounce, &data).unwrap();
    assert_eq!(h.bus().card.blocks.get(&9), Some(&data), "block addressing: the argument is the block");
    let mut out = [0u8; 512];
    read_block(&mut h, &card, 9, &bounce, &mut out).unwrap();
    assert_eq!(out, data);
    // the bounce buffer was written back before the write and invalidated after the read
    assert!(h.bus().syncs.iter().filter(|s| **s == (BUF, 512)).count() >= 3);
}

#[test]
fn transfers_outside_the_card_or_flagged_by_it_fail() {
    let mut h = host(Sd::sdhc());
    let card = bring_up(&mut h).0.unwrap();
    let bounce = kbuf(BUF, 512).unwrap();
    let mut out = [0u8; 512];
    let n = h.bus().cmds.len();
    assert_eq!(read_block(&mut h, &card, card.sectors, &bounce, &mut out), Err(Error::Range));
    assert_eq!(h.bus().cmds.len(), n, "refused before the bus");
    h.bus().card.r1_faults.insert(WRITE_SINGLE, 1 << 26 | TRAN);
    assert_eq!(write_block(&mut h, &card, 1, &bounce, &[0; 512]), Err(Error::Status(1 << 26 | TRAN)));
    h.bus().card.data_fault = Some(DataReply::Crc);
    assert_eq!(read_block(&mut h, &card, 1, &bounce, &mut out), Err(Error::Host(sdmmc::Error::DataCrc)));
    assert!(!h.is_dead());
    let small = kbuf(BUF, 64).unwrap();
    h.bus().card.data_fault = None;
    assert!(write_block(&mut h, &card, 1, &small, &[0; 512]).is_err(), "a bounce smaller than a block");
    assert!(read_block(&mut h, &card, 1, &small, &mut out).is_err());
}

#[test]
fn a_status_outside_the_transfer_state_fails() {
    let mut h = host(Sd::sdhc());
    let card = bring_up(&mut h).0.unwrap();
    h.bus().card.r1_faults.insert(SEND_STATUS, 7 << 9); // programming
    assert_eq!(status(&mut h, card.rca), Err(Error::Status(7 << 9)));
}

#[test]
fn csd_fields_cross_words_and_unknown_structures_are_refused() {
    let r = csd_v1(0xABC, 5, 9);
    assert_eq!(csd_bits(&r, 62, 12), 0xABC, "C_SIZE straddles words 1 and 2");
    assert_eq!(csd_sectors(&r), Some((0xABC + 1) << 7));
    assert_eq!(csd_sectors(&csd_v2(64 << 21)), Some(64 << 21), "64 GiB SDXC");
    let mut sduc = [0; 4];
    set_bits(&mut sduc, 126, 2, 2);
    assert_eq!(csd_sectors(&sduc), None);
    assert_eq!(csd_sectors(&csd_v1(1, 1, 12)), None, "READ_BL_LEN 4096 is not a v1 value");
    let mut wp = csd_v2(1024);
    set_bits(&mut wp, 12, 1, 1);
    assert_eq!(csd_bits(&wp, 12, 1), 1);
    assert_eq!(csd_bits(&[u32::MAX; 4], 96, 32), u32::MAX);
}

#[test]
fn block_addresses_beyond_32_bits_are_refused() {
    let card = Card {
        rca: 1,
        high_capacity: false,
        sectors: 1 << 24,
        width: Width::Four,
        hz: DATA_HZ,
        cid: [0; 4],
        write_protected: false,
    };
    assert_eq!(block_arg(&card, (1 << 23) - 1), Ok(((1u64 << 23) - 1) as u32 * 512));
    assert_eq!(block_arg(&card, 1 << 23), Err(Error::Range), "byte address past 4 GiB");
    let hc = Card { high_capacity: true, sectors: u64::MAX, ..card };
    assert_eq!(block_arg(&hc, u32::MAX as u64 + 1), Err(Error::Range));
}

#[test]
fn vo4_reads_as_the_rail_only_bypassed_owned_and_on() {
    let rail = 1 << 7 | 1 << 8 | 1 << 14;
    assert!(vo4::is_rail(rail));
    assert!(vo4::is_rail(rail | 0xFF << 16), "the delay targets do not matter");
    assert!(!vo4::is_rail(rail & !(1 << 8)), "off");
    assert!(!vo4::is_rail(rail & !(1 << 14)), "regulated, not the rail");
    assert!(!vo4::is_rail(rail & !(1 << 7)), "owned by the eFuse");
    assert!(!vo4::is_rail(rail | 1 << 9), "tieh_sel names another source");
}

#[test]
fn slot_0_pads_take_iomux_function_0() {
    use crate::gpio::{iomux_word, Drive, Pad, Pull};
    let old = 0x1 << 12 | 1 << 7 | 0x3F; // GPIO function, pull-down, unrelated low bits
    let w = iomux_word(old, IOMUX_FUNC, Pad { input: true, pull: Pull::Up, drive: Drive::Cap3 });
    assert_eq!(w >> 12 & 7, 0, "MCU_SEL = function 0");
    assert_eq!(w & (1 << 7 | 1 << 8 | 1 << 9 | 3 << 10), 1 << 8 | 1 << 9 | 3 << 10, "pull-up, input, drive 3");
    assert_eq!(w & 0x3F, 0x3F);
    assert_eq!(iomux_word(0, 9, Pad { input: false, pull: Pull::None, drive: Drive::Cap0 }) >> 12 & 7, 1);
}
