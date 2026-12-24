extern crate std;
use super::fake::*;
use super::*;

#[test]
fn registers_match_the_v1_headers() {
    assert_eq!(BASE, 0x5000_0000 + 0x83000); // DR_REG_HPPERIPH0_BASE + 0x83000
    let offs = [CTRL, CLKDIV, CLKSRC, CLKENA, TMOUT, CTYPE, BLKSIZ, BYTCNT, INTMASK, CMDARG, CMD, RESP0];
    assert_eq!(offs, [0x0, 0x8, 0xC, 0x10, 0x14, 0x18, 0x1C, 0x20, 0x24, 0x28, 0x2C, 0x30]);
    assert_eq!([RINTSTS, STATUS, FIFOTH], [0x44, 0x48, 0x4C]);
    assert_eq!([BMOD, PLDMND, DBADDR, IDSTS, IDINTEN], [0x80, 0x84, 0x88, 0x8C, 0x90]);
    assert_eq!(CTRL_USE_IDMAC, 1 << 25);
    assert_eq!((int_io(Slot::Card), int_io(Slot::C6)), (1 << 16, 1 << 17));
}

#[test]
fn command_words() {
    // CMD0: send_init, no response, no wait_complete.
    let w = cmd_word(&Cmd::new(0, 0, Resp::None), Slot::C6, None);
    assert_eq!(w, CMD_START | CMD_USE_HOLD | 1 << 16 | CMD_SEND_INIT);
    // CMD5 (R4): response, no CRC check.
    let w = cmd_word(&Cmd::new(5, 0, Resp::ShortNoCrc), Slot::C6, None);
    assert_eq!(w & 0x1FF, 5 | CMD_RESP_EXPECT);
    assert_ne!(w & CMD_WAIT_COMPLETE, 0);
    // CMD52 (R5) on slot 0.
    let w = cmd_word(&Cmd::new(52, 0, Resp::Short), Slot::Card, None);
    assert_eq!(w, 52 | CMD_RESP_EXPECT | CMD_CHECK_CRC | CMD_WAIT_COMPLETE | CMD_USE_HOLD | CMD_START);
    // CMD53 read and write.
    let r = cmd_word(&Cmd::new(53, 0, Resp::Short), Slot::C6, Some(false));
    let wr = cmd_word(&Cmd::new(53, 0, Resp::Short), Slot::C6, Some(true));
    assert_eq!((r & (CMD_DATA | CMD_WRITE), wr & (CMD_DATA | CMD_WRITE)), (CMD_DATA, CMD_DATA | CMD_WRITE));
    // An open-ended transfer ends with the host's own CMD12 (bit 12); CMD12 as a command ends one at once (bit 14, no wait).
    for (index, write) in [(READ_MULTIPLE, false), (WRITE_MULTIPLE, true)] {
        let w = cmd_word(&Cmd::new(index, 0, Resp::Short), Slot::Card, Some(write));
        assert_eq!((w & CMD_AUTO_STOP != 0, w & CMD_WRITE != 0, w & CMD_WAIT_COMPLETE != 0), (true, write, true));
    }
    assert_eq!((r | wr) & CMD_AUTO_STOP, 0, "SDIO names its length");
    let w = cmd_word(&Cmd::new(STOP, 0, Resp::Short), Slot::Card, None);
    assert_eq!(w & (CMD_STOP_ABORT | CMD_WAIT_COMPLETE | CMD_AUTO_STOP), CMD_STOP_ABORT);
    // CMD2 (R2): long.
    assert_ne!(cmd_word(&Cmd::new(2, 0, Resp::Long), Slot::Card, None) & CMD_RESP_LONG, 0);
    assert_eq!(clock_update_word(Slot::C6), CMD_START | CMD_UPDATE_CLK | CMD_WAIT_COMPLETE | CMD_USE_HOLD | 1 << 16);
}

#[test]
fn dividers_never_exceed_the_target() {
    let d = |s, hz| dividers(s, hz).map(|d| (d.host, d.card, d.hz()));
    assert_eq!(d(Source::Pll160, 400_000), Some((4, 50, 400_000)));
    assert_eq!(d(Source::Pll160, 20_000_000), Some((4, 1, 20_000_000))); // the C6's host divider
    assert_eq!(d(Source::Pll160, 40_000_000), Some((4, 0, 40_000_000)));
    assert_eq!(d(Source::Sdio200, 50_000_000), Some((4, 0, 50_000_000)));
    assert_eq!(d(Source::Pll160, 50_000_000), Some((4, 0, 40_000_000))); // 53.3 would be over
    assert_eq!(d(Source::Pll160, 200_000_000), Some((1, 0, 160_000_000)));
    assert_eq!(d(Source::Pll160, 0), None);
    assert_eq!(d(Source::Pll160, 1_000), None); // below 160 MHz / 16 / 510
    for hz in [100_000, 312_500, 1_000_000, 13_000_000, 26_000_000, 33_000_000] {
        let x = dividers(Source::Pll160, hz).unwrap();
        assert!(x.hz() <= hz && x.host >= 1 && x.host <= 16 && x.card <= 255, "{hz}");
    }
    assert_eq!((source_for(40_000_000), source_for(50_000_000)), (Source::Pll160, Source::Sdio200));
}

#[test]
fn timeouts_follow_the_clock() {
    assert_eq!(tmout_word(400_000), 40_000 << 8 | 0xFF);
    assert_eq!(tmout_word(50_000_000), 5_000_000 << 8 | 0xFF);
    assert_eq!(tmout_word(200_000_000), 0xFF_FFFF << 8 | 0xFF); // capped at 24 bits
}

#[test]
fn status_decoding() {
    assert_eq!(cmd_status(0, true), None);
    assert_eq!(cmd_status(INT_CMD_DONE, true), Some(Ok(())));
    assert_eq!(cmd_status(INT_CMD_DONE | INT_RTO, true), Some(Err(Error::CmdTimeout)));
    assert_eq!(cmd_status(INT_CMD_DONE | INT_RCRC, true), Some(Err(Error::CmdCrc)));
    assert_eq!(cmd_status(INT_CMD_DONE | INT_RCRC, false), Some(Ok(()))); // R4 has no CRC
    assert_eq!(cmd_status(INT_RESP_ERR, true), Some(Err(Error::CmdResp)));
    assert_eq!(data_status(INT_DATA_OVER, 0, false), None); // the IDMAC still drains the FIFO
    assert_eq!(data_status(INT_DATA_OVER, ID_RI, false), Some(Ok(())));
    assert_eq!(data_status(INT_DATA_OVER, ID_RI, true), None);
    assert_eq!(data_status(INT_DATA_OVER, ID_TI, true), Some(Ok(())));
    assert_eq!(data_status(INT_DRTO, 0, false), Some(Err(Error::DataTimeout)));
    assert_eq!(data_status(INT_DCRC, 0, false), Some(Err(Error::DataCrc)));
    assert_eq!(data_status(INT_EBE, 0, true), Some(Err(Error::DataTimeout)));
    assert_eq!(data_status(INT_EBE, 0, false), Some(Err(Error::DataBus)));
    assert_eq!(data_status(INT_SBE, 0, false), Some(Err(Error::DataBus)));
    assert_eq!(data_status(0, ID_FBE, false), Some(Err(Error::Dma)));
    assert_eq!(data_status(0, ID_DU, true), Some(Err(Error::Dma)));
}

fn data(buf: &KernelBuf, off: u32, len: u32, block: u32, write: bool) -> Data<'_> {
    Data { buf, off, len, block, write }
}

#[test]
fn descriptor_chains() {
    let t = kbuf(TABLE, TABLE_BYTES).unwrap();
    let b = kbuf(BUF, XFER_MAX).unwrap();
    let mut out = [[0; 4]; DESCS];
    assert_eq!(chain(&t, &data(&b, 0, 512, 512, false), &mut out), Ok(1));
    assert_eq!(out[0], [DES0_OWN | DES0_CH | DES0_FS | DES0_LD, 512, BUF, 0]);
    assert_eq!(chain(&t, &data(&b, 0, 8192 + 1024, 512, true), &mut out), Ok(3));
    assert_eq!(out[0], [DES0_OWN | DES0_CH | DES0_FS | DES0_DIC, 4096, BUF, TABLE + 16]);
    assert_eq!(out[1], [DES0_OWN | DES0_CH | DES0_DIC, 4096, BUF + 4096, TABLE + 32]);
    assert_eq!(out[2], [DES0_OWN | DES0_CH | DES0_LD, 1024, BUF + 8192, 0]);
    assert_eq!(chain(&t, &data(&b, 0, XFER_MAX, 512, false), &mut out), Ok(4));
    assert_eq!(chain(&t, &data(&b, 64, 4, 4, false), &mut out), Ok(1));
    assert_eq!(out[0][2], BUF + 64);
}

#[test]
fn descriptor_chains_refuse() {
    let t = kbuf(TABLE, TABLE_BYTES).unwrap();
    let b = kbuf(BUF, 1024).unwrap();
    let mut out = [[0; 4]; DESCS];
    let mut c = |d: Data| chain(&t, &d, &mut out);
    assert_eq!(c(data(&b, 0, 0, 512, false)), Err(DmaError::Empty));
    assert_eq!(c(data(&b, 0, 6, 6, false)), Err(DmaError::Unaligned)); // not words
    assert_eq!(c(data(&b, 2, 4, 4, false)), Err(DmaError::Unaligned)); // unaligned start
    assert_eq!(c(data(&b, 0, 768, 512, false)), Err(DmaError::Unaligned)); // not whole blocks
    assert_eq!(c(data(&b, 0, 512, 0, false)), Err(DmaError::Unaligned));
    assert_eq!(c(data(&b, 512, 1024, 512, false)), Err(DmaError::TooLong)); // past the buffer
    assert_eq!(c(data(&b, u32::MAX - 3, 4, 4, false)), Err(DmaError::Overflow));
    let big = kbuf(BUF, XFER_MAX + 4096).unwrap();
    assert_eq!(chain(&t, &data(&big, 0, XFER_MAX + 512, 512, false), &mut out), Err(DmaError::TooLong)); // no refill
                                                                                                         // A table too small, a buffer that does not own whole lines.
    let small = KernelBuf::new(TABLE, 32, 32, &[crate::dma::Span::new(TABLE, TABLE + 0x1000)], &[]).unwrap();
    assert_eq!(chain(&small, &data(&b, 0, 512, 512, false), &mut out), Err(DmaError::Unaligned));
    let odd = KernelBuf::new(BUF + 32, 512, 32, &[crate::dma::Span::new(BUF, BUF + 0x1000)], &[]).unwrap();
    assert_eq!(chain(&t, &data(&odd, 0, 512, 512, false), &mut out), Err(DmaError::Unaligned));
}

/// #121/#260: a PSRAM or process address never becomes a buffer, so it never reaches a descriptor.
#[test]
fn no_psram_address_reaches_a_descriptor() {
    assert_eq!(kbuf(0x4800_1000, 512), Err(DmaError::ProcessMemory)); // the PSRAM arena
    assert_eq!(kbuf(0x8800_1000, 512), Err(DmaError::NotKernel)); // its uncached alias
    assert_eq!(kbuf(0x4FF7_0000, 512), Err(DmaError::ProcessMemory)); // an app slot
                                                                      // The table goes through the same door, and must own whole lines.
    let half = KernelBuf::new(TABLE, 32, 32, &[crate::dma::Span::new(TABLE, TABLE + 0x100)], &[]).unwrap();
    assert!(matches!(Host::new(FakeBus::new(Quiet), half), Err(Error::Buffer(DmaError::Unaligned))));
}

#[test]
fn init_resets_and_masks_everything() {
    let h = host(Quiet);
    let b = &h.bus;
    assert_eq!(b.resets, 1);
    assert_eq!(b.reg(INTMASK), 0);
    assert_eq!(b.reg(CTRL) & CTRL_INT_ENABLE, 0);
    assert_eq!(b.reg(FIFOTH) & FIFOTH_MSIZE_MASK, FIFOTH_MSIZE_16);
    assert_eq!(b.host_clocks, [(Source::Pll160, 4)]);
}

#[test]
fn a_command_programs_the_slot_clock_once() {
    let mut h = host(Quiet);
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0x1234, Resp::Short), None), Ok([0; 4]));
    let b = &h.bus;
    assert_eq!(b.cmds, [(1, 52, 0x1234)]);
    assert_eq!(b.clock_updates, 3); // clock off, dividers, clock on
    assert_eq!((b.reg(CLKDIV) >> 8) & 0xFF, 50); // slot 1's divider: 400 kHz
    assert_eq!(b.reg(CLKSRC), 1 << 2);
    assert_eq!(b.reg(CLKENA), 1 << 1 | 1 << 17);
    assert_eq!(b.reg(TMOUT), tmout_word(PROBE_HZ));
    h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).unwrap();
    assert_eq!(h.bus.clock_updates, 3, "unchanged clock: no reprogramming");
}

#[test]
fn slots_share_the_host_divider() {
    let mut h = host(Quiet);
    h.set_clock(Slot::C6, 50_000_000).unwrap();
    h.set_width(Slot::C6, Width::Four);
    h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).unwrap();
    assert_eq!(h.bus.host_clocks.last(), Some(&(Source::Sdio200, 4)));
    assert_eq!(h.bus.reg(CTYPE), 1 << 1);
    // Slot 0 at 20 MHz moves the host clock to the other source; slot 1's next transaction moves it back.
    h.set_clock(Slot::Card, 20_000_000).unwrap();
    h.transact(Slot::Card, &Cmd::new(13, 0, Resp::Short), None).unwrap();
    assert_eq!(h.bus.host_clocks.last(), Some(&(Source::Pll160, 4)));
    assert_eq!(h.bus.reg(CTYPE), 1 << 1, "slot 0 stays 1-bit, slot 1 keeps 4");
    h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).unwrap();
    assert_eq!(h.bus.host_clocks.last(), Some(&(Source::Sdio200, 4)));
}

#[test]
fn a_missing_sdio_pll_is_a_clock_error() {
    let mut h = host(Quiet);
    h.bus.pll200 = false;
    h.set_clock(Slot::C6, 50_000_000).unwrap();
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None), Err(Error::Clock));
}

struct Script(Reply, DataReply);
impl Card for Script {
    fn cmd(&mut self, _: u32, _: u8, _: u32) -> Reply {
        self.0
    }
    fn data(&mut self, _: u32, _: u8, _: u32, write: bool, bytes: &mut [u8]) -> DataReply {
        if !write {
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = i as u8;
            }
        }
        self.1
    }
}

#[test]
fn command_errors_without_data_need_no_reset() {
    let mut h = host(Script(Reply::Timeout, DataReply::Ok));
    assert_eq!(h.transact(Slot::C6, &Cmd::new(5, 0, Resp::ShortNoCrc), None), Err(Error::CmdTimeout));
    assert_eq!(h.bus.resets, 1);
    h.bus.card.0 = Reply::Crc(7);
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None), Err(Error::CmdCrc));
    // R4 has no CRC: a CRC flag on it is no error.
    assert_eq!(h.transact(Slot::C6, &Cmd::new(5, 0, Resp::ShortNoCrc), None), Ok([7, 0, 0, 0]));
    h.bus.card.0 = Reply::Long([1, 2, 3, 4]);
    assert_eq!(h.transact(Slot::Card, &Cmd::new(2, 0, Resp::Long), None), Ok([1, 2, 3, 4]));
}

#[test]
fn a_read_lands_in_the_buffer_with_cache_syncs() {
    let mut h = host(Script(Reply::Short(0x1000), DataReply::Ok));
    let b = kbuf(BUF, 8192).unwrap();
    let d = data(&b, 0, 4608, 512, false);
    assert_eq!(h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&d)), Ok([0x1000, 0, 0, 0]));
    assert_eq!(h.bus.byte(BUF + 5), 5);
    assert_eq!(h.bus.byte(BUF + 4607), (4607 % 256) as u8);
    assert_eq!(h.bus.reg(BYTCNT), 4608);
    assert_eq!(h.bus.reg(BLKSIZ), 512);
    assert_eq!(h.bus.reg(DBADDR), TABLE);
    // buffer and table before START, the buffer again after the read.
    // Only the lines of the transfer: the rest of a large buffer costs nothing.
    assert_eq!(h.bus.syncs, [(BUF, 4608), (TABLE, TABLE_BYTES), (BUF, 4608)]);
    assert_eq!(h.bus.resets, 1);
}

#[test]
fn the_sync_covers_every_line_the_transfer_touches() {
    let b = kbuf(BUF, 512).unwrap();
    for (off, len, want) in [(0, 4, (0, 64)), (60, 8, (0, 128)), (64, 64, (64, 64)), (448, 64, (448, 64))] {
        assert_eq!(data(&b, off, len, 4, false).lines(), (BUF + want.0, want.1), "{len} bytes at {off}");
    }
}

#[test]
fn a_write_sends_the_buffer() {
    struct Sink(std::vec::Vec<u8>);
    impl Card for Sink {
        fn cmd(&mut self, _: u32, _: u8, _: u32) -> Reply {
            Reply::Short(0)
        }
        fn data(&mut self, _: u32, _: u8, _: u32, write: bool, bytes: &mut [u8]) -> DataReply {
            assert!(write);
            self.0.extend_from_slice(bytes);
            DataReply::Ok
        }
    }
    extern crate std;
    let mut h = host(Sink(std::vec::Vec::new()));
    let b = kbuf(BUF, 64).unwrap();
    for i in 0..8 {
        h.bus.set_byte(BUF + i, 0xA0 + i as u8);
    }
    h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 8, 8, true))).unwrap();
    assert_eq!(h.bus.card.0, [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7]);
    assert_eq!(h.bus.syncs.len(), 2, "no invalidate after a write");
}

#[test]
fn data_errors_reset_the_controller() {
    let b = kbuf(BUF, 512).unwrap();
    for (reply, want) in [(DataReply::Timeout, Error::DataTimeout), (DataReply::Crc, Error::DataCrc)] {
        let mut h = host(Script(Reply::Short(0), reply));
        let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
        assert_eq!(r, Err(want));
        assert_eq!(h.bus.resets, 3); // init; the DMA reset, then the full one
        assert_eq!(h.bus.reg(CTRL) & CTRL_USE_IDMAC, 0, "IDMAC stopped");
        assert_eq!(h.bus.reg(BMOD) & BMOD_DE, 0);
        assert!(!h.is_dead());
    }
    // A command error with data armed resets too.
    let mut h = host(Script(Reply::Timeout, DataReply::Ok));
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
    assert_eq!(r, Err(Error::CmdTimeout));
    assert_eq!(h.bus.resets, 3);
}

#[test]
fn a_hung_transfer_times_out_and_recovers() {
    let mut h = host(Script(Reply::Short(0), DataReply::Hang));
    let b = kbuf(BUF, 512).unwrap();
    let t0 = h.bus.now;
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
    assert_eq!(r, Err(Error::Stuck));
    assert!(h.bus.now - t0 > DATA_US && h.bus.now - t0 < DATA_US + CMD_US);
    assert_eq!(h.bus.resets, 3);
    assert!(!h.is_dead());
    // The SIO interrupt bit survives the recovery's clear.
    h.bus.regs[RINTSTS / 4] = int_io(Slot::C6);
    h.bus.card.1 = DataReply::Ok;
    h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false))).unwrap();
    assert!(h.io_int_pending(Slot::C6));
    assert!(!h.io_int_pending(Slot::C6), "cleared when read");
}

#[test]
fn a_dead_systimer_still_ends_the_wait() {
    let mut h = host(Script(Reply::Short(0), DataReply::Hang));
    h.bus.clock_ok = false;
    let b = kbuf(BUF, 512).unwrap();
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
    assert_eq!(r, Err(Error::Stuck));
}

#[test]
fn a_reset_that_never_ends_kills_the_host() {
    let mut h = host(Script(Reply::Short(0), DataReply::Hang));
    h.bus.stuck_reset = true;
    let b = kbuf(BUF, 512).unwrap();
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
    assert_eq!(r, Err(Error::Dead));
    assert!(h.is_dead());
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None), Err(Error::Dead));
}

#[test]
fn a_controller_that_never_takes_a_command_is_stuck() {
    let mut h = host(Quiet);
    h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).unwrap();
    h.bus.stuck_take = true;
    // The command cannot be taken and neither can the recovery's clock update: dead.
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None), Err(Error::Dead));
}

/// Block 7 goes to the card, which then programs it.
fn write_one(h: &mut Host<FakeBus<Quiet>>) {
    let buf = kbuf(BUF, 512).unwrap();
    let d = Data { buf: &buf, off: 0, len: 512, block: 512, write: true };
    h.transact(Slot::Card, &Cmd::new(24, 7, Resp::Short), Some(&d)).unwrap();
}

/// #830: should the controller leave the C6's command standing while the card programs, the command waits for the card and is
/// counted; the controller is not reset, and the command is written once.
#[test]
fn a_command_left_standing_while_the_card_programs_waits_for_it() {
    let mut h = host(Quiet);
    let c6 = |h: &mut Host<FakeBus<Quiet>>| h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None);
    c6(&mut h).unwrap();
    write_one(&mut h);
    let resets = h.bus.resets;
    h.bus.untaken_until = h.bus.now + 200_000;
    assert_eq!(c6(&mut h), Ok([0; 4]));
    assert_eq!((h.troubles(), h.bus.resets), ((1, 0), resets));
    assert_eq!(h.bus.cmds.iter().map(|c| (c.0, c.1)).collect::<std::vec::Vec<_>>(), [(1, 52), (0, 24), (1, 52)]);
}

/// The first long wait is the programming's alone: with nothing being written, a command that is not taken resets the controller
/// at once. The clock update after the reset has the time of a busy card, whoever holds it.
#[test]
fn without_programming_a_command_left_standing_is_reset_at_once() {
    let mut h = host(Quiet);
    let c6 = |h: &mut Host<FakeBus<Quiet>>| h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None);
    c6(&mut h).unwrap();
    write_one(&mut h);
    h.programmed();
    let t = h.bus.now;
    h.bus.untaken_until = t + 200_000;
    assert_eq!(c6(&mut h), Err(Error::Stuck));
    assert!(h.bus.now - t < 200_000 + TAKE_US);
    assert_eq!(h.troubles(), (1, 1));
    assert_eq!(c6(&mut h), Ok([0; 4]));
}

/// A card that is busy for longer than it may be costs the C6 the command that waited, and not its link: the controller is
/// reset, its clock comes back when the card lets go, and both slots go on.
#[test]
fn a_card_that_is_busy_past_the_wait_does_not_end_the_c6() {
    let mut h = host(Quiet);
    let c6 = |h: &mut Host<FakeBus<Quiet>>| h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None);
    c6(&mut h).unwrap();
    write_one(&mut h);
    h.bus.untaken_until = h.bus.now + BUSY_US + 200_000;
    assert_eq!(c6(&mut h), Err(Error::Stuck));
    assert!(!h.is_dead());
    assert_eq!(h.troubles(), (2, 1));
    assert_eq!(c6(&mut h), Ok([0; 4]));
    write_one(&mut h);
}

/// Both long waits have an end: a controller that takes nothing any more is given up after them.
#[test]
fn a_controller_held_for_good_is_given_up_after_both_waits() {
    let mut h = host(Quiet);
    write_one(&mut h);
    h.bus.stuck_take = true;
    let t = h.bus.now;
    assert_eq!(h.transact(Slot::Card, &Cmd::new(13, 0, Resp::Short), None), Err(Error::Dead));
    assert!(h.bus.now - t < 2 * BUSY_US + 5 * TAKE_US);
}

/// #830: the card's clock stays what it is while the C6 is spoken to, and each slot has its own timeouts.
#[test]
fn the_slots_share_the_host_clock_and_not_the_timeouts() {
    let mut h = host(Quiet);
    h.set_clock(Slot::Card, 20_000_000).unwrap();
    h.set_clock(Slot::C6, 40_000_000).unwrap();
    let ask = |h: &mut Host<FakeBus<Quiet>>, slot| {
        h.transact(slot, &Cmd::new(13, 0, Resp::Short), None).unwrap();
        h.bus.reg(TMOUT)
    };
    ask(&mut h, Slot::Card);
    ask(&mut h, Slot::C6);
    let (clocks, updates) = (h.bus.host_clocks.len(), h.bus.clock_updates);
    assert_eq!(ask(&mut h, Slot::Card), tmout_word(20_000_000));
    assert_eq!(ask(&mut h, Slot::C6), tmout_word(40_000_000));
    assert_eq!((h.bus.host_clocks.len(), h.bus.clock_updates), (clocks, updates));
}

#[test]
fn a_failed_cache_sync_refuses_the_transfer() {
    let mut h = host(Quiet);
    h.bus.cache_fail = true;
    let b = kbuf(BUF, 512).unwrap();
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 512, 512, false)));
    assert_eq!(r, Err(Error::Cache));
    assert!(h.bus.cmds.is_empty(), "nothing started");
}

/// review: a data buffer over the table would let the card's bytes become descriptors (and their pointers).
#[test]
fn a_buffer_over_the_table_is_refused() {
    let mut h = host(Quiet);
    for (a, l) in [(TABLE, 64), (TABLE - 64, 128), (TABLE - 0x1000, 0x2000)] {
        let b = kbuf(a, l).unwrap();
        let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, 64, 64, false)));
        assert_eq!(r, Err(Error::Overlap));
    }
    let next = kbuf(TABLE + 64, 64).unwrap();
    assert!(h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&next, 0, 64, 64, false))).is_ok());
    assert_eq!(h.bus.cmds.iter().filter(|c| c.1 == 53).count(), 1, "only the last one reached the bus");
}

/// review-722 L2: the data deadline follows the transfer; 16 KB at 400 kHz on one line takes 328 ms on the wire.
#[test]
fn the_data_deadline_scales_with_the_transfer() {
    assert_eq!(data_us(512, 50_000_000, Width::Four), DATA_US);
    let slow = data_us(XFER_MAX, PROBE_HZ, Width::One);
    assert_eq!(slow, 2 * 327_680 + 10_000);
    assert_eq!(data_us(XFER_MAX, PROBE_HZ, Width::Four), DATA_US); // 82 ms on the wire
    assert_eq!(data_us(4, 0, Width::One), 2 * 32_000_000 + 10_000, "no clock: no division by zero");
    // A 16 KB read at 400 kHz 1-bit that takes 400 ms completes (a fixed 250 ms deadline reset it).
    let mut h = host(Script(Reply::Short(0), DataReply::Ok));
    h.bus.data_lag = 400_000;
    let b = kbuf(BUF, XFER_MAX).unwrap();
    let r = h.transact(Slot::C6, &Cmd::new(53, 0, Resp::Short), Some(&data(&b, 0, XFER_MAX, 512, false)));
    assert_eq!(r, Ok([0; 4]));
    assert_eq!(h.bus.resets, 1);
}

/// review-722 M1: a source that gives the CIU no clock. The clock update is never taken; the host goes back to
/// PLL_F160M, resets, and both slots work again.
#[test]
fn a_clockless_source_falls_back_and_both_slots_recover() {
    let mut h = host(Quiet);
    h.bus.pll200_dead = true;
    h.set_clock(Slot::C6, 50_000_000).unwrap();
    assert_eq!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None), Err(Error::Stuck));
    assert!(!h.is_dead());
    assert_eq!(h.bus.src, Source::Pll160);
    h.set_clock(Slot::C6, 40_000_000).unwrap();
    assert!(h.transact(Slot::C6, &Cmd::new(52, 0, Resp::Short), None).is_ok());
    assert!(h.transact(Slot::Card, &Cmd::new(13, 0, Resp::Short), None).is_ok());
    assert_eq!(h.bus.cmds.iter().map(|c| (c.0, c.1)).collect::<std::vec::Vec<_>>(), [(1, 52), (0, 13)]);
}

#[test]
fn only_core_0_claims_once() {
    let f = core::sync::atomic::AtomicBool::new(false);
    assert!(!claim_from(&f, 1));
    assert!(claim_from(&f, 0));
    assert!(!claim_from(&f, 0));
}
