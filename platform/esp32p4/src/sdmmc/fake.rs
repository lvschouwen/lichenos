//! A register-level fake of the SDMMC controller with a scripted card behind it, for the host tests of `sdmmc` and
//! `sdio`. It models what the host core relies on: CMD's start bit, W1C status registers, self-clearing resets, and
//! an IDMAC that walks the descriptor table in fake memory.
extern crate std;

use super::*;
use std::collections::HashMap;
use std::vec::Vec;

/// What the card answers to a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Short(u32),
    Long([u32; 4]),
    /// No response at all (RTO).
    Timeout,
    /// A response with a bad CRC (RCRC).
    Crc(u32),
}

/// What the card does with a data phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataReply {
    Ok,
    Timeout,
    Crc,
    /// Nothing ever ends (the host must time out).
    Hang,
}

/// The card side of the fake.
pub trait Card {
    fn cmd(&mut self, slot: u32, index: u8, arg: u32) -> Reply;
    /// A data phase after a good response: a read fills `bytes`, a write hands them over.
    fn data(&mut self, _slot: u32, _index: u8, _arg: u32, _write: bool, _bytes: &mut [u8]) -> DataReply {
        DataReply::Ok
    }
    /// The host's own CMD12 after an open-ended data phase that went well.
    fn auto_stop(&mut self) -> Reply {
        Reply::Short(0)
    }
}

/// A card that answers every command with `Short(0)`.
pub struct Quiet;
impl Card for Quiet {
    fn cmd(&mut self, _: u32, _: u8, _: u32) -> Reply {
        Reply::Short(0)
    }
}

pub struct FakeBus<C: Card> {
    pub regs: [u32; 64],
    pub mem: HashMap<u32, u32>,
    pub card: C,
    pub now: u64,
    /// The SYSTIMER answers (false: only the poll counts bound the waits).
    pub clock_ok: bool,
    /// CMD's start bit never clears.
    pub stuck_take: bool,
    /// Until then the controller leaves a command standing, and takes it by itself afterwards (0: takes all at once).
    pub untaken_until: u64,
    /// A data phase that hangs makes the controller leave commands standing for this long (0: not).
    pub hang_holds: u64,
    /// CTRL's reset bits never clear.
    pub stuck_reset: bool,
    pub pll200: bool,
    /// The SDIO PLL is "powered" but gives no clock: while it is the source the CIU takes no command and no reset
    /// ends (review-722 M1; the real `configure` cannot tell).
    pub pll200_dead: bool,
    pub src: Source,
    /// The data phase ends this many microseconds after it starts (0: at once).
    pub data_lag: u64,
    pending: Option<(u64, u32, u32)>,
    pub cache_fail: bool,
    pub syncs: Vec<(u32, u32)>,
    pub host_clocks: Vec<(Source, u32)>,
    pub clock_updates: u32,
    pub resets: u32,
    /// Every bus command: (slot, index, arg).
    pub cmds: Vec<(u32, u8, u32)>,
    pub delays: u64,
}

impl<C: Card> FakeBus<C> {
    pub fn new(card: C) -> FakeBus<C> {
        FakeBus {
            regs: [0; 64],
            mem: HashMap::new(),
            card,
            now: 0,
            clock_ok: true,
            stuck_take: false,
            untaken_until: 0,
            hang_holds: 0,
            stuck_reset: false,
            pll200: true,
            pll200_dead: false,
            src: Source::Pll160,
            data_lag: 0,
            pending: None,
            cache_fail: false,
            syncs: Vec::new(),
            host_clocks: Vec::new(),
            clock_updates: 0,
            resets: 0,
            cmds: Vec::new(),
            delays: 0,
        }
    }
    pub fn reg(&self, off: usize) -> u32 {
        self.regs[off / 4]
    }
    pub fn byte(&self, addr: u32) -> u8 {
        let w = self.mem.get(&(addr & !3)).copied().unwrap_or(0);
        (w >> (8 * (addr & 3))) as u8
    }
    pub fn set_byte(&mut self, addr: u32, v: u8) {
        let e = self.mem.entry(addr & !3).or_insert(0);
        let sh = 8 * (addr & 3);
        *e = (*e & !(0xFF << sh)) | (v as u32) << sh;
    }

    fn no_clock(&self) -> bool {
        self.pll200_dead && self.src == Source::Sdio200
    }

    fn command(&mut self, w: u32) {
        if self.stuck_take || self.no_clock() || self.now < self.untaken_until {
            self.regs[CMD / 4] = w;
            return;
        }
        self.regs[CMD / 4] = w & !CMD_START;
        if w & CMD_UPDATE_CLK != 0 {
            self.clock_updates += 1;
            return;
        }
        let slot = (w >> 16) & 0x1F;
        let index = (w & 0x3F) as u8;
        let arg = self.reg(CMDARG);
        self.cmds.push((slot, index, arg));
        let reply = self.card.cmd(slot, index, arg);
        let mut st = INT_CMD_DONE;
        match reply {
            Reply::Short(r) => self.regs[RESP0 / 4] = r,
            Reply::Long(r) => self.regs[RESP0 / 4..RESP0 / 4 + 4].copy_from_slice(&r),
            Reply::Timeout => st |= INT_RTO,
            Reply::Crc(r) => {
                self.regs[RESP0 / 4] = r;
                st |= INT_RCRC;
            }
        }
        self.regs[RINTSTS / 4] |= st;
        if w & (1 << 9) != 0 && st == INT_CMD_DONE {
            self.dma(slot, index, arg, w & (1 << 10) != 0, w & (1 << 12) != 0);
        }
    }

    /// Walk the descriptors from DBADDR, as the IDMAC would.
    fn dma(&mut self, slot: u32, index: u8, arg: u32, write: bool, auto_stop: bool) {
        let mut segs = Vec::new();
        let mut at = self.reg(DBADDR);
        let mut total = 0;
        loop {
            let des0 = self.mem.get(&at).copied().unwrap_or(0);
            if des0 & DES0_OWN == 0 {
                self.regs[IDSTS / 4] |= ID_DU;
                return;
            }
            let size = self.mem[&(at + 4)] & 0x1FFF;
            segs.push((self.mem[&(at + 8)], size));
            total += size;
            self.mem.insert(at, des0 & !DES0_OWN);
            if des0 & 0b100 != 0 {
                break;
            }
            at = self.mem[&(at + 12)];
        }
        let n = (self.reg(BYTCNT) as usize).min(total as usize);
        let mut bytes = Vec::new();
        for &(a, s) in &segs {
            bytes.extend((0..s).map(|i| self.byte(a + i)));
        }
        bytes.truncate(n);
        match self.card.data(slot, index, arg, write, &mut bytes) {
            DataReply::Ok => {}
            DataReply::Timeout => return self.regs[RINTSTS / 4] |= INT_DRTO,
            DataReply::Crc => return self.regs[RINTSTS / 4] |= INT_DCRC,
            DataReply::Hang if self.hang_holds == 0 => return,
            DataReply::Hang => return self.untaken_until = self.now + self.hang_holds,
        }
        if !write {
            let mut k = 0;
            for &(a, s) in &segs {
                for i in 0..s {
                    if k < bytes.len() {
                        self.set_byte(a + i, bytes[k]);
                        k += 1;
                    }
                }
            }
        }
        let id = if write { ID_TI } else { ID_RI };
        let mut rint = INT_DATA_OVER;
        if auto_stop {
            rint |= match self.card.auto_stop() {
                Reply::Timeout => INT_RTO,
                Reply::Crc(_) => INT_RCRC | INT_ACD,
                _ => INT_ACD,
            };
        }
        if self.data_lag > 0 {
            self.pending = Some((self.now + self.data_lag, rint, id));
            return;
        }
        self.regs[RINTSTS / 4] |= rint;
        self.regs[IDSTS / 4] |= id;
    }
}

impl<C: Card> Bus for FakeBus<C> {
    fn read(&mut self, off: usize) -> u32 {
        if let Some((due, rint, id)) = self.pending
            && self.now >= due
        {
            self.regs[RINTSTS / 4] |= rint;
            self.regs[IDSTS / 4] |= id;
            self.pending = None;
        }
        let standing = self.reg(CMD);
        if off == CMD && standing & CMD_START != 0 && self.untaken_until != 0 && self.now >= self.untaken_until {
            self.untaken_until = 0;
            self.command(standing);
        }
        self.regs[off / 4]
    }
    fn write(&mut self, off: usize, v: u32) {
        match off {
            CMD if v & CMD_START != 0 => self.command(v),
            RINTSTS | IDSTS => self.regs[off / 4] &= !v,
            CTRL => {
                if v & CTRL_ALL_RESETS != 0 {
                    self.resets += 1;
                    if v & CTRL_RESET != 0 && !self.no_clock() {
                        // The CIU reset drops a command it never took (as IDF's recovery relies on).
                        self.regs[CMD / 4] &= !CMD_START;
                    }
                }
                let stuck = self.stuck_reset || self.no_clock();
                self.regs[off / 4] = if stuck { v } else { v & !CTRL_ALL_RESETS };
            }
            _ => self.regs[off / 4] = v,
        }
    }
    fn mem_write(&mut self, addr: u32, v: u32) {
        self.mem.insert(addr, v);
    }
    fn mem_read(&mut self, addr: u32) -> u32 {
        self.mem.get(&addr).copied().unwrap_or(0)
    }
    fn cache_sync(&mut self, addr: u32, len: u32) -> bool {
        self.syncs.push((addr, len));
        !self.cache_fail
    }
    fn host_clock(&mut self, src: Source, div: u32) -> bool {
        self.host_clocks.push((src, div));
        let ok = src == Source::Pll160 || self.pll200;
        if ok {
            self.src = src;
        }
        ok
    }
    fn now_us(&mut self) -> Option<u64> {
        self.now += 1;
        self.clock_ok.then_some(self.now)
    }
    fn delay_us(&mut self, us: u32) {
        self.now += us as u64;
        self.delays += us as u64;
    }
}

/// Kernel RAM for the tests: the table at 0x4FF4_0000, buffers above it; process memory and PSRAM refuse.
pub const TABLE: u32 = 0x4FF4_0000;
pub const BUF: u32 = 0x4FF4_1000;
const KERNEL: [crate::dma::Span; 1] = [crate::dma::Span::new(0x4FF0_1000, 0x4FF6_0000)]; // the image from 0x4FF01000 (#740)
const PROCESS: [crate::dma::Span; 2] =
    [crate::dma::Span::new(0x4FF6_0000, 0x4FF8_0000), crate::dma::Span::new(0x4800_0000, 0x4A00_0000)];

pub fn kbuf(addr: u32, len: u32) -> Result<KernelBuf, DmaError> {
    KernelBuf::new(addr, len, DMA_ALIGN, &KERNEL, &PROCESS)
}
pub fn host<C: Card>(card: C) -> Host<FakeBus<C>> {
    let h = Host::new(FakeBus::new(card), kbuf(TABLE, TABLE_BYTES).unwrap());
    h.unwrap_or_else(|_| panic!("host init"))
}
