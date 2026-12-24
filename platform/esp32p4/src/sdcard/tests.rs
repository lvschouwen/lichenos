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
    /// The data fault comes after this many good blocks.
    fault_after: usize,
    /// The host's CMD12 at the end of a run does not reach the card.
    stop_lost: bool,
    /// R1 CURRENT_STATE, and how many looks a written card programs for.
    state: u32,
    programs: u32,
    /// Error bits of the next status, which takes them with it.
    flags: u32,
    app: bool,
}

const RCA: u32 = 0x1234;
const TRAN: u32 = R1_STATE_TRAN << 9 | R1_READY;
/// CURRENT_STATE while a run is open: the card sends, or takes.
const DATA: u32 = 5;
const RCV: u32 = 6;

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
            fault_after: 0,
            stop_lost: false,
            state: R1_STATE_TRAN,
            programs: 0,
            flags: 0,
            app: false,
        }
    }
    /// CMD12, the host's or a command: nothing to stop is an illegal command, which gets no answer.
    fn stop(&mut self) -> Reply {
        self.state = match self.state {
            DATA => R1_STATE_TRAN,
            RCV => R1_STATE_PRG,
            _ => return Reply::Timeout,
        };
        Reply::Short(TRAN)
    }
    /// CMD13: a card that programs is done after `programs` looks.
    fn status(&mut self) -> Reply {
        if self.state == R1_STATE_PRG {
            if self.programs > 0 {
                self.programs -= 1;
                return Reply::Short(R1_STATE_PRG << 9);
            }
            self.state = R1_STATE_TRAN;
        }
        Reply::Short(self.state << 9 | R1_READY | core::mem::take(&mut self.flags))
    }
    fn sdsc() -> Sd {
        Sd { v2: false, hc: false, csd: csd_v1(4095, 7, 10), ..Sd::sdhc() } // 4096 << 9 blocks of 1 KiB: 2 GiB
    }
}

impl FakeCard for Sd {
    fn cmd(&mut self, slot: u32, index: u8, arg: u32) -> Reply {
        if slot == 1 {
            return Reply::Short(0); // the C6, in the tests that drive both
        }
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
            (_, SEND_STATUS) => self.status(),
            (_, sdmmc::STOP) => self.stop(),
            // a card that is not in its transfer state takes no transfer
            (_, READ_SINGLE | WRITE_SINGLE | sdmmc::READ_MULTIPLE | sdmmc::WRITE_MULTIPLE)
                if self.state != R1_STATE_TRAN =>
            {
                Reply::Timeout
            }
            (_, sdmmc::READ_MULTIPLE | sdmmc::WRITE_MULTIPLE) => {
                self.state = if index == sdmmc::READ_MULTIPLE { DATA } else { RCV };
                Reply::Short(TRAN)
            }
            (_, SELECT_CARD | SET_BLOCKLEN | READ_SINGLE | WRITE_SINGLE) => Reply::Short(TRAN),
            _ => Reply::Timeout,
        }
    }
    fn data(&mut self, slot: u32, index: u8, arg: u32, write: bool, bytes: &mut [u8]) -> DataReply {
        assert_eq!(slot, 0);
        let (multi, writes) = match index {
            READ_SINGLE => (false, false),
            WRITE_SINGLE => (false, true),
            sdmmc::READ_MULTIPLE => (true, false),
            sdmmc::WRITE_MULTIPLE => (true, true),
            _ => panic!("data on CMD{index}"),
        };
        assert_eq!((write, multi), (writes, bytes.len() > 512), "CMD{index}");
        let unit = if self.hc { 1 } else { 512 };
        for (i, b) in bytes.as_chunks_mut::<512>().0.iter_mut().enumerate() {
            if let Some(f) = self.data_fault
                && i >= self.fault_after
            {
                if index == WRITE_SINGLE {
                    self.state = RCV;
                }
                return f;
            }
            let at = arg + i as u32 * unit;
            if write {
                self.blocks.insert(at, *b);
            } else {
                *b = self.blocks.get(&at).copied().unwrap_or([0xEE; 512]);
            }
        }
        if index == WRITE_SINGLE {
            self.state = R1_STATE_PRG;
        }
        DataReply::Ok
    }
    fn auto_stop(&mut self) -> Reply {
        if self.stop_lost {
            return Reply::Timeout;
        }
        self.stop()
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
    // 20 MHz from PLL_F160M (no SDIO PLL): the C6's host divider and the card's own, 2; CTYPE bit 0 = four lines on slot 0
    assert_eq!(h.bus().host_clocks.last(), Some(&(crate::clock::sdmmc::Source::Pll160, 4)));
    assert_eq!(h.bus().reg(sdmmc::CLKDIV) & 0xFF, 1);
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
    assert_eq!(run_arg(&card, 3, 1), Ok(3 * 512));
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

/// Block `n` of the test pattern.
fn block(n: u32) -> [u8; 512] {
    core::array::from_fn(|i| (i as u32 * 7 + n * 13 + 3) as u8)
}

fn fill(h: &mut Host<FakeBus<Sd>>, first: u32, count: u32) {
    for n in 0..count {
        for (i, b) in block(first + n).iter().enumerate() {
            h.bus().set_byte(BUF + n * BLOCK + i as u32, *b);
        }
    }
}

fn held(h: &mut Host<FakeBus<Sd>>, n: u32) -> [u8; 512] {
    core::array::from_fn(|i| h.bus().byte(BUF + n * BLOCK + i as u32))
}

fn up(sd: Sd) -> (Host<FakeBus<Sd>>, Card, KernelBuf) {
    let mut h = host(sd);
    let card = bring_up(&mut h).0.unwrap();
    h.bus().cmds.clear();
    h.bus().syncs.clear();
    (h, card, kbuf(BUF, RUN_MAX * BLOCK).unwrap())
}

#[test]
fn a_run_is_one_command_and_reads_back_whole() {
    for (count, w, rd) in [
        (1, WRITE_SINGLE, READ_SINGLE),
        (2, sdmmc::WRITE_MULTIPLE, sdmmc::READ_MULTIPLE),
        (RUN_MAX, sdmmc::WRITE_MULTIPLE, sdmmc::READ_MULTIPLE),
    ] {
        for (sd, unit) in [(Sd::sdhc(), 1), (Sd::sdsc(), 512)] {
            let (mut h, card, bounce) = up(sd);
            fill(&mut h, 100, count);
            write_run(&mut h, &card, 9, count, &bounce).unwrap();
            settle(&mut h, &card, 0).unwrap();
            assert_eq!(h.bus().cmds, [(0, w, 9 * unit), (0, SEND_STATUS, RCA << 16)], "{count} blocks, one command");
            for n in 0..count {
                assert_eq!(h.bus().card.blocks.get(&((9 + n) * unit)), Some(&block(100 + n)));
            }
            assert_eq!(h.bus().card.blocks.len(), count as usize, "nothing outside the run");
            fill(&mut h, 500, RUN_MAX);
            h.bus().cmds.clear();
            read_run(&mut h, &card, 9, count, &bounce).unwrap();
            assert_eq!(h.bus().cmds[0], (0, rd, 9 * unit));
            assert_eq!(h.bus().cmds.len(), if count > 1 { 2 } else { 1 });
            for n in 0..RUN_MAX {
                let want = if n < count { block(100 + n) } else { block(500 + n) };
                assert_eq!(held(&mut h, n), want, "block {n} of a run of {count}");
            }
            // the lines of the run and no more, before both transfers and after the read
            let len = count * BLOCK;
            assert_eq!(h.bus().syncs.iter().filter(|s| **s == (BUF, len)).count(), 3);
            assert_eq!(h.bus().reg(sdmmc::BYTCNT), len);
            assert_eq!(h.bus().reg(sdmmc::BLKSIZ), BLOCK);
        }
    }
}

#[test]
fn a_card_that_programs_is_busy_until_it_says_so() {
    let (mut h, card, bounce) = up(Sd { programs: 3, ..Sd::sdhc() });
    write_run(&mut h, &card, 0, 4, &bounce).unwrap();
    assert_eq!(indices(&mut h), [sdmmc::WRITE_MULTIPLE], "the write returns without a wait");
    for want in [false, false, false, true, true] {
        assert_eq!(ready(&mut h, &card), Ok(want));
    }
    // a card that never ends is given up after the bound, with and without a clock
    for clock_ok in [true, false] {
        h.bus().card.state = R1_STATE_PRG;
        h.bus().card.programs = u32::MAX;
        h.bus().clock_ok = clock_ok;
        let t0 = h.bus().delays;
        assert_eq!(settle(&mut h, &card, 0), Err(Error::Host(sdmmc::Error::Busy)));
        assert_eq!(h.bus().delays - t0, sdmmc::BUSY_US);
    }
}

#[test]
fn a_fault_in_the_middle_of_a_run_leaves_a_card_that_works() {
    for (fault, why) in [(DataReply::Crc, sdmmc::Error::DataCrc), (DataReply::Hang, sdmmc::Error::Stuck)] {
        for write in [false, true] {
            let (mut h, card, bounce) = up(Sd { data_fault: Some(fault), fault_after: 3, programs: 2, ..Sd::sdhc() });
            fill(&mut h, 0, 8);
            let go = if write { write_run } else { read_run };
            assert_eq!(go(&mut h, &card, 20, 8, &bounce), Err(Error::Host(why)));
            assert!(indices(&mut h).contains(&sdmmc::STOP), "the card is told, not only the controller");
            assert_eq!(h.bus().card.state, R1_STATE_TRAN);
            assert!(h.bus().card.blocks.keys().all(|b| (20..28).contains(b)), "never outside the run");
            assert!(!h.is_dead());
            h.bus().card.data_fault = None;
            fill(&mut h, 40, 8);
            write_run(&mut h, &card, 20, 8, &bounce).unwrap();
            settle(&mut h, &card, 0).unwrap();
            read_run(&mut h, &card, 24, 2, &bounce).unwrap();
            assert_eq!(held(&mut h, 1), block(45));
        }
    }
}

/// How long core 0's serve loop stands still for a write that breaks off, on a card that never ends its programming: the numbers
/// in ADR-001 and in the block service's head, under the 3 s after which the kernel calls core 0 hung.
#[test]
fn a_write_that_breaks_off_has_a_bound() {
    // the data phase's own bound, the controller held (not at all, or as long as it is waited for), the time in all
    for (holds, most) in [(0, 1_350_000), (750_000 + sdmmc::BUSY_US, 1_900_000)] {
        let (mut h, card, bounce) = up(Sd { data_fault: Some(DataReply::Hang), programs: u32::MAX, ..Sd::sdhc() });
        (h.bus().hang_holds, h.bus().card.fault_after) = (holds, 3);
        let t = h.bus().now;
        assert_eq!(write_run(&mut h, &card, 0, 32, &bounce), Err(Error::Host(sdmmc::Error::Stuck)));
        let took = h.bus().now - t;
        assert!(took < most && took > most - 200_000, "{took}");
        assert!(!h.is_dead());
    }
}

/// A write of one block that breaks off leaves the card waiting for the rest of it, as a run does.
#[test]
fn a_block_that_breaks_off_leaves_a_card_that_works() {
    let (mut h, card, bounce) = up(Sd { data_fault: Some(DataReply::Crc), ..Sd::sdhc() });
    fill(&mut h, 0, 1);
    assert_eq!(write_run(&mut h, &card, 20, 1, &bounce), Err(Error::Host(sdmmc::Error::DataCrc)));
    assert_eq!(h.bus().card.state, R1_STATE_TRAN);
    h.bus().card.data_fault = None;
    write_run(&mut h, &card, 20, 1, &bounce).unwrap();
}

/// A card reads ahead until the stop reaches it. After its last sector that is past its end, and it may say so in its next
/// status: no fault of the read. Anywhere else, and after a write, the same bit is one.
#[test]
fn out_of_range_after_the_last_sector_is_no_fault_of_a_read() {
    let (mut h, card, bounce) = up(Sd::sdhc());
    let last = card.sectors - 4;
    for _ in 0..FAULTS {
        h.bus().card.flags = R1_OUT_OF_RANGE;
        read_run(&mut h, &card, last, 4, &bounce).unwrap();
    }
    h.bus().card.flags = R1_OUT_OF_RANGE;
    assert!(matches!(read_run(&mut h, &card, last - 1, 4, &bounce), Err(Error::Status(_))));
    h.bus().card.flags = R1_OUT_OF_RANGE;
    write_run(&mut h, &card, last, 4, &bounce).unwrap();
    assert!(matches!(ready(&mut h, &card), Err(Error::Status(_))));
    // and at the end of the card every other bit still counts
    h.bus().card.flags = 1 << 21;
    assert!(matches!(read_run(&mut h, &card, last, 4, &bounce), Err(Error::Status(_))));
}

/// Two in a row give the card up (`kcore::blksvc::FAULT_LIMIT`).
const FAULTS: u32 = 2;

#[test]
fn a_stop_that_the_card_did_not_get_is_an_error_of_the_run() {
    for write in [false, true] {
        let (mut h, card, bounce) = up(Sd { stop_lost: true, ..Sd::sdhc() });
        h.bus().data_lag = 100; // the stop's own timeout comes after the command's good response
        let (got, state) = if write {
            write_run(&mut h, &card, 0, 2, &bounce).unwrap();
            (ready(&mut h, &card).map(|_| ()), RCV)
        } else {
            (read_run(&mut h, &card, 0, 2, &bounce), DATA)
        };
        assert_eq!(got, Err(Error::Status(state << 9 | R1_READY)));
        assert_eq!(h.bus().card.state, R1_STATE_TRAN, "stopped by a command of its own");
        h.bus().card.stop_lost = false;
        read_run(&mut h, &card, 0, 2, &bounce).unwrap();
    }
}

#[test]
fn the_c6_finds_its_own_clock_and_width_after_a_run() {
    use sdmmc::Source;
    let c6 = |h: &mut Host<FakeBus<Sd>>| {
        h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).unwrap();
        let (div, width) = (h.bus().reg(sdmmc::CLKDIV) >> 8 & 0xFF, h.bus().reg(sdmmc::CTYPE));
        assert_eq!(
            (h.bus().host_clocks.last(), div, width),
            (Some(&(Source::Pll160, 4)), 0, 0b11),
            "40 MHz, four lines"
        );
    };
    for data_fault in [None, Some(DataReply::Crc)] {
        let (mut h, card, bounce) = up(Sd { data_fault, programs: 5, ..Sd::sdhc() });
        assert_eq!(h.set_clock(Slot::C6, 40_000_000), Ok(40_000_000));
        h.set_width(Slot::C6, Width::Four);
        c6(&mut h);
        assert_eq!(write_run(&mut h, &card, 0, 8, &bounce).is_ok(), data_fault.is_none());
        // the C6 works while the card programs, and the card's clock stays its own 20 MHz all the while
        let clocks = h.bus().host_clocks.len();
        for _ in 0..3 {
            c6(&mut h);
            assert_eq!(ready(&mut h, &card), Ok(data_fault.is_some()));
            assert_eq!((h.bus().host_clocks.len(), h.bus().reg(sdmmc::CLKDIV) & 0xFF), (clocks, 1));
        }
    }
}

#[test]
fn runs_outside_the_card_or_flagged_by_it_fail() {
    let (mut h, card, bounce) = up(Sd::sdhc());
    for (lba, count) in [
        (card.sectors, 1),
        (card.sectors - 1, 2),
        (card.sectors - RUN_MAX as u64 + 1, RUN_MAX),
        (u64::MAX, 1),
        (u64::MAX, 2),
        (0, 0),
        (0, RUN_MAX + 1),
        (0, u32::MAX),
    ] {
        assert_eq!(read_run(&mut h, &card, lba, count, &bounce), Err(Error::Range), "{count} at {lba}");
        assert_eq!(write_run(&mut h, &card, lba, count, &bounce), Err(Error::Range), "{count} at {lba}");
    }
    assert!(h.bus().cmds.is_empty(), "refused before the bus");
    read_run(&mut h, &card, card.sectors - 2, 2, &bounce).unwrap();
    h.bus().card.r1_faults.insert(WRITE_SINGLE, 1 << 26 | TRAN);
    assert_eq!(write_run(&mut h, &card, 1, 1, &bounce), Err(Error::Status(1 << 26 | TRAN)));
    h.bus().card.r1_faults.clear();
    let small = kbuf(BUF, 512).unwrap();
    for f in [read_run, write_run] {
        let e = f(&mut h, &card, 1, 2, &small).unwrap_err();
        assert_eq!(
            e,
            Error::Host(sdmmc::Error::Buffer(crate::dma::DmaError::TooLong)),
            "a bounce smaller than the run"
        );
    }
    // an error that the card found while it programmed is an error of the write
    write_run(&mut h, &card, 1, 2, &bounce).unwrap();
    h.bus().card.r1_faults.insert(SEND_STATUS, 1 << 21 | TRAN);
    assert_eq!(settle(&mut h, &card, 0), Err(Error::Status(1 << 21 | TRAN)));
}

#[test]
fn a_status_outside_the_transfer_state_fails() {
    // the last step of the bring-up: not selected is an error at once, a card that stays busy one after the bounded wait
    for (state, why) in [(3, Error::Status(3 << 9)), (R1_STATE_PRG, Error::Host(sdmmc::Error::Busy))] {
        let mut h = host(Sd::sdhc());
        h.bus().card.r1_faults.insert(SEND_STATUS, state << 9);
        assert_eq!(bring_up(&mut h).0, Err(why));
    }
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
    assert_eq!(run_arg(&card, (1 << 23) - 1, 1), Ok(((1u64 << 23) - 1) as u32 * 512));
    assert_eq!(run_arg(&card, (1 << 23) - 32, 32), Ok(((1u64 << 23) - 32) as u32 * 512));
    assert_eq!(run_arg(&card, 1 << 23, 1), Err(Error::Range), "byte address past 4 GiB");
    assert_eq!(run_arg(&card, (1 << 23) - 1, 2), Err(Error::Range), "its last block is past 4 GiB");
    let hc = Card { high_capacity: true, sectors: u64::MAX, ..card };
    assert_eq!(run_arg(&hc, u32::MAX as u64 + 1, 1), Err(Error::Range));
    assert_eq!(run_arg(&hc, u32::MAX as u64, 1), Ok(u32::MAX));
    assert_eq!(run_arg(&hc, u32::MAX as u64, 2), Err(Error::Range));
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
