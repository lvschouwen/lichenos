//! Sound out (#874): I2S0 as the clock master and AHB-DMA channel 0, into the badge's MAX98357A amplifier. That chip has
//! three signal pins and one switch: DIN GPIO27, BCLK GPIO26, LRCLK GPIO25 and SD_MODE GPIO24 (10K to ground on the board:
//! low is off). No I2C, no master clock pin. The kernel is the only user of I2S0, of these pads and of AHB-DMA.
//!
//! 48 kHz, 16 bit, one channel that goes to both halves of the frame. The clock comes from the 40 MHz crystal, exactly:
//! 40 MHz / (3 + 49/192) = 12.288 MHz, / 8 = 1.536 MHz bit clock, / 32 = 48 kHz.
//!
//! The DMA plays a list of descriptors that ends (`Out::queue` puts one behind the last). At its end the transmitter's
//! FIFO runs empty and, with TX_STOP_EN, the transmitter stops both clocks itself; without a bit clock the amplifier is
//! silent. `Out::stop` then also takes the module's clock away.
//!
//! The register sequences are ported from ESP-IDF v6.1 (Apache-2.0, Copyright Espressif Systems (Shanghai) CO LTD):
//! `esp_hal_i2s/esp32p4/include/hal/i2s_ll.h` (clock divider order, standard mode slot setup), `esp_hal_i2s/i2s_hal.c`,
//! `esp_hal_dma/esp32p4/include/hal/ahb_dma_ll.h` and `esp_driver_i2s/i2s_common.c` (start and stop order). Rewritten in
//! Rust and cut down to this one format. Registers from the v1.0 headers (`soc/esp32p4/register/hw_ver1`).
use crate::dma::KernelBuf;
use crate::gpio::{self, Drive, Oen, Pad, Pull};
use crate::mmio::{modify32, read32, write32};

pub mod loopback;

pub const AMP_PIN: u32 = 24;
pub const LRCLK_PIN: u32 = 25;
pub const BCLK_PIN: u32 = 26;
pub const DIN_PIN: u32 = 27;
/// The amplifier stays off: nothing is heard until somebody with a speaker says so (#874). When this becomes a switch, the
/// first sound is at a tenth of the volume, never at full scale, and the amplifier goes off after 200 ms of silence.
pub const AMP_ON: bool = false;

/// Samples in one DMA block (10 ms), DMA blocks and descriptors, as `kcore::sndout` counts them.
pub const SAMPLES: usize = 480;
pub const BLOCKS: usize = lichen_kcore::sndout::BLOCKS;
pub const DESCS: usize = lichen_kcore::sndout::DESCS;
/// One block as the words the DMA reads: two samples each, the earlier one in the low half.
pub const WORDS: usize = SAMPLES / 2;
const BLOCK_BYTES: u32 = (WORDS * 4) as u32;

/// The memory the DMA reads: the descriptors and the blocks. In internal memory; only the CPU writes it.
#[repr(C, align(64))]
pub struct Mem {
    descs: [[u32; 4]; DESCS],
    blocks: [[u32; WORDS]; BLOCKS],
}
/// `Mem`'s size and alignment, for the `KernelBuf` over it.
pub const MEM_BYTES: u32 = core::mem::size_of::<Mem>() as u32;
pub const MEM_ALIGN: u32 = core::mem::align_of::<Mem>() as u32;
const DESC_BYTES: u32 = 16;
const BLOCKS_AT: u32 = core::mem::offset_of!(Mem, blocks) as u32;
impl Mem {
    pub const fn new() -> Mem {
        Mem { descs: [[0; 4]; DESCS], blocks: [[0; WORDS]; BLOCKS] }
    }
}
impl Default for Mem {
    fn default() -> Self {
        Mem::new()
    }
}

// I2S0 (DR_REG_I2S0_BASE).
const I2S: usize = 0x500C_6000;
const TX_CONF: usize = I2S + 0x24;
const TX_CONF1: usize = I2S + 0x2C;
const TX_PCM2PDM_CONF: usize = I2S + 0x40;
const TX_TDM_CTRL: usize = I2S + 0x54;
const TX_TIMING: usize = I2S + 0x5C;
const TX_RESET: u32 = 1;
const TX_FIFO_RESET: u32 = 1 << 1;
const TX_START: u32 = 1 << 2;
const TX_UPDATE: u32 = 1 << 8;
const PCM2PDM_CONV_EN: u32 = 1 << 25;

// AHB-DMA (DR_REG_AHB_DMA_BASE), transmit channel 0.
const DMA: usize = 0x5008_5000;
const DMA_MISC_CONF: usize = DMA + 0x64;
const DMA_OUT_CONF0: usize = DMA + 0xD0;
const DMA_OUT_LINK: usize = DMA + 0xE0;
const DMA_OUT_EOF_DES: usize = DMA + 0xE8;
const DMA_OUT_PERI_SEL: usize = DMA + 0x100;
const DMA_OUT_LINK_ADDR: usize = DMA + 0x3B8;
const DMA_MEM_START: usize = DMA + 0x3C4;
const DMA_MEM_END: usize = DMA + 0x3C8;
/// AHBM_RST_INTER: the engine's bus side, for every channel.
const DMA_RST_BUS: u32 = 1;
const OUT_RST: u32 = 1;
/// The end of a block is when its last word left the DMA's FIFO, not when it went in.
const OUT_EOF_WHEN_SENT: u32 = 1 << 3;
const OUTLINK_STOP: u32 = 1;
const OUTLINK_START: u32 = 1 << 1;
const OUTLINK_RESTART: u32 = 1 << 2;
/// The peripheral number of I2S0 at this DMA.
const PERI_I2S0: u32 = 3;
/// Internal memory, all this DMA is ever given (its own range check, beside `KernelBuf`'s).
const L2MEM: (u32, u32) = (0x4FF0_0000, 0x4FFC_0000);

// HP_SYS_CLKRST; core 0 is the one writer of these words, as in i2c.rs.
const SOC_CLK_CTRL1: usize = 0x500E_6018;
const SOC_CLK_CTRL2: usize = 0x500E_601C;
const PERI_CLK_CTRL13: usize = 0x500E_604C;
const PERI_CLK_CTRL14: usize = 0x500E_6050;
const HP_RST_EN1: usize = 0x500E_60C4;
const HP_RST_EN2: usize = 0x500E_60C8;
const AHB_PDMA_CLK_EN: u32 = 1 << 3;
const RST_AHB_PDMA: u32 = 1 << 1;
const I2S0_APB_CLK_EN: u32 = 1 << 14;
const RST_I2S0: u32 = 1 << 4;
// PERI_CLK_CTRL13: TX_CLK_EN bit 10, TX_CLK_SRC_SEL [12:11] (0: the crystal), TX_DIV_N [20:13], TX_DIV_X [29:21].
const TX_CLK_EN: u32 = 1 << 10;
const TX_CLK_SRC: u32 = 3 << 11;
const TX_DIV_N: (u32, u32) = (0xFF << 13, 13);
const TX_DIV_X: (u32, u32) = (0x1FF << 21, 21);
// PERI_CLK_CTRL14: TX_DIV_Y [8:0], TX_DIV_Z [17:9], TX_DIV_YN1 bit 18, MST_CLK_SEL bit 19 (1: the transmitter's clock).
const TX_DIV_Y: (u32, u32) = (0x1FF, 0);
const TX_DIV_Z: (u32, u32) = (0x1FF << 9, 9);
const TX_DIV_YN1: (u32, u32) = (1 << 18, 18);
const MST_CLK_SEL_TX: u32 = 1 << 19;

/// GPIO matrix signals of I2S0's transmitter (gpio_sig_map.h): I2S0_O_BCK, I2S0_O_WS, I2S0_O_SD.
const SIG_BCK: u32 = 25;
const SIG_WS: u32 = 27;
const SIG_SD_OUT: u32 = 28;

/// The bit clock divider.
const BCK_DIV: u32 = 8;
const UPDATE_POLLS: u32 = 100_000;

/// The fractional divider n + num/den in the hardware's terms (IDF `_i2s_ll_tx_set_mclk`): (n, x, y, z, yn1).
const fn divider(n: u32, num: u32, den: u32) -> (u32, u32, u32, u32, u32) {
    let yn1 = num * 2 > den;
    let z = if yn1 { den - num } else { num };
    (n, den / z - 1, den % z, z, yn1 as u32)
}
/// 40 MHz to 12.288 MHz, 256 times the sample rate.
const MCLK: (u32, u32, u32, u32, u32) = divider(3, 49, 192);

/// The format bits both directions have in the same place (TX_CONF and RX_CONF): no companding (12), one bit clock between
/// the frame clock and the first bit (13, the Philips standard), left aligned (15), standard mode is TDM mode (19).
const CONF_FORMAT: u32 = 1 << 12 | 1 << 13 | 1 << 15 | 1 << 19;
/// TX_CONF without start, reset and update: stop when the FIFO is empty (4), the one channel in both halves (5, 6), its data
/// is the first slot's (9), the bit clock not delayed (14), and the bit clock divider [26:21].
const TX_CONF_WORD: u32 = CONF_FORMAT | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 9 | 1 << 14 | (BCK_DIV - 1) << 21;
/// TX_CONF1 and RX_CONF1: frame clock width, sample bits [18:14], half a frame [26:19] and slot bits [31:27]: 16, minus one.
const CONF1_WORD: u32 = 15 | 15 << 14 | 15 << 19 | 15 << 27;
/// TX_TDM_CTRL: two slots, the first one is taken from the DMA.
const TDM_WORD: u32 = 1 | 1 << 16;

/// Descriptor word 0: size [11:0], length [23:12], end of a block (30), the DMA's (31).
const fn desc_word(bytes: u32) -> u32 {
    assert!(bytes <= 0xFFF && bytes.is_multiple_of(4));
    bytes | bytes << 12 | 1 << 30 | 1 << 31
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// The buffer is not a `Mem`.
    Buffer,
    /// A pad is not routable.
    Pin,
    /// The transmitter did not latch its configuration.
    Update,
}

/// The output, brought up. Core 0's, outside any trap handler.
pub struct Out {
    mem: KernelBuf,
    failed: bool,
}

impl Out {
    /// Bring the output up and leave its clock off. `mem` lies over a `Mem` that nothing else uses.
    ///
    /// # Safety
    /// Core 0, outside any trap handler, once per boot. `mem`'s range is a `Mem` in cached internal memory which this value
    /// has to itself for good.
    pub unsafe fn new(mem: KernelBuf) -> Result<Out, InitError> {
        if mem.len() != MEM_BYTES || !mem.addr().is_multiple_of(MEM_ALIGN) {
            return Err(InitError::Buffer);
        }
        gpio::output(AMP_PIN, false);
        // SAFETY: HP_SYS_CLKRST words, read-modify-write of this controller's and this DMA's bits, core 0 the single writer;
        // the DMA has no other user, so its reset hits nobody.
        unsafe {
            modify32(SOC_CLK_CTRL1, 0, AHB_PDMA_CLK_EN);
            modify32(HP_RST_EN1, 0, RST_AHB_PDMA);
            modify32(HP_RST_EN1, RST_AHB_PDMA, 0);
            modify32(SOC_CLK_CTRL2, 0, I2S0_APB_CLK_EN);
            modify32(HP_RST_EN2, 0, RST_I2S0);
            modify32(HP_RST_EN2, RST_I2S0, 0);
            set_clock();
        }
        // SAFETY: I2S0's and the DMA channel's own registers, clocked and out of reset, nothing running.
        let latched = unsafe {
            write32(TX_CONF, TX_CONF_WORD);
            write32(TX_CONF1, CONF1_WORD);
            write32(TX_TDM_CTRL, TDM_WORD);
            write32(TX_TIMING, 0);
            modify32(TX_PCM2PDM_CONF, PCM2PDM_CONV_EN, 0);
            write32(DMA_MISC_CONF, read32(DMA_MISC_CONF) | DMA_RST_BUS);
            write32(DMA_MISC_CONF, read32(DMA_MISC_CONF) & !DMA_RST_BUS);
            write32(DMA_MEM_START, L2MEM.0);
            write32(DMA_MEM_END, L2MEM.1);
            write32(DMA_OUT_CONF0, OUT_EOF_WHEN_SENT);
            write32(DMA_OUT_PERI_SEL, PERI_I2S0);
            latch()
        };
        clock(false);
        if !latched {
            return Err(InitError::Update);
        }
        for (pin, signal) in [(BCLK_PIN, SIG_BCK), (LRCLK_PIN, SIG_WS), (DIN_PIN, SIG_SD_OUT)] {
            let pad = Pad { input: false, pull: Pull::None, drive: Drive::Cap2 };
            gpio::configure_pad(pin, pad).map_err(|_| InitError::Pin)?;
            gpio::route_output(pin, signal, Oen::Gpio, false).map_err(|_| InitError::Pin)?;
        }
        Ok(Out { mem, failed: false })
    }

    /// Nothing failed since `new`. A failed output plays nothing any more.
    pub fn ok(&self) -> bool {
        !self.failed
    }

    fn desc(&self, i: usize) -> u32 {
        self.mem.addr() + (i % DESCS) as u32 * DESC_BYTES
    }
    fn block(&self, i: usize) -> u32 {
        self.mem.addr() + BLOCKS_AT + (i % BLOCKS) as u32 * BLOCK_BYTES
    }

    /// Fill DMA block `i`, word by word. It must not be queued.
    pub fn fill(&mut self, i: usize, mut word: impl FnMut(usize) -> u32) {
        let at = self.block(i) as usize;
        for n in 0..WORDS {
            // SAFETY: inside block `i` of the `Mem` this value owns; volatile because its reader is the DMA.
            unsafe { core::ptr::write_volatile((at + 4 * n) as *mut u32, word(n)) };
        }
        self.write_back(at as u32, BLOCK_BYTES);
    }

    /// Descriptor `desc` is block `i` and the end of the list, behind `after`. `running`: the DMA works on that list now, and
    /// is told to look at the end again. If it had already passed the end it goes on from there.
    pub fn queue(&mut self, desc: usize, i: usize, after: Option<usize>, running: bool) {
        self.write_desc(desc, [desc_word(BLOCK_BYTES), self.block(i), 0, 0]);
        let Some(after) = after else { return };
        let next = self.desc(desc);
        // SAFETY: the third word of a descriptor in the `Mem` this value owns; the DMA only reads it.
        unsafe { core::ptr::write_volatile((self.desc(after) + 8) as *mut u32, next) };
        self.write_back(self.desc(after), DESC_BYTES);
        if running && self.ok() {
            // SAFETY: the DMA channel's own register, a write-to-trigger bit.
            unsafe { modify32(DMA_OUT_LINK, 0, OUTLINK_RESTART) };
        }
    }

    fn write_desc(&mut self, desc: usize, words: [u32; 4]) {
        let at = self.desc(desc);
        for (n, w) in words.into_iter().enumerate() {
            // SAFETY: a descriptor in the `Mem` this value owns, which is in no running list.
            unsafe { core::ptr::write_volatile((at as usize + 4 * n) as *mut u32, w) };
        }
        self.write_back(at, DESC_BYTES);
    }

    /// The DMA reads internal memory behind the L1 data cache: what the CPU wrote goes back first. Whole lines go back, a
    /// neighbour's too, which is fine because the DMA writes nothing here.
    fn write_back(&mut self, addr: u32, len: u32) {
        // SAFETY: core 0 outside any trap handler (`new`'s contract), as the sync registers want.
        if unsafe { crate::psram::map::cache_writeback(addr as usize, len as usize) } != 0 {
            self.failed = true;
        }
    }

    /// Clocks on, and play the list that begins at `desc`.
    pub fn start(&mut self, desc: usize) {
        if self.failed {
            return;
        }
        clock(true);
        // SAFETY: I2S0's and the DMA channel's own registers, in IDF's order: reset the transmitter, the DMA channel and the
        // FIFO, give the DMA its list, then start the transmitter.
        unsafe {
            write32(TX_CONF, TX_CONF_WORD | TX_RESET);
            write32(TX_CONF, TX_CONF_WORD);
            write32(DMA_OUT_CONF0, OUT_EOF_WHEN_SENT | OUT_RST);
            write32(DMA_OUT_CONF0, OUT_EOF_WHEN_SENT);
            write32(TX_CONF, TX_CONF_WORD | TX_FIFO_RESET);
            write32(TX_CONF, TX_CONF_WORD);
            write32(DMA_OUT_LINK_ADDR, self.desc(desc));
            modify32(DMA_OUT_LINK, 0, OUTLINK_START);
            if !latch() {
                self.failed = true;
                return;
            }
            modify32(TX_CONF, 0, TX_START);
        }
        gpio::output(AMP_PIN, AMP_ON);
    }

    /// The descriptor whose block left the DMA last. The register keeps it until the next one.
    pub fn finished(&self) -> Option<usize> {
        // SAFETY: the DMA channel's own register, a read without side effects.
        desc_index(self.mem.addr(), unsafe { read32(DMA_OUT_EOF_DES) })
    }

    /// Everything off: the amplifier, the transmitter, the DMA channel and the clock.
    pub fn stop(&mut self) {
        gpio::output(AMP_PIN, false);
        // SAFETY: I2S0's and the DMA channel's own registers.
        unsafe {
            modify32(TX_CONF, TX_START, 0);
            modify32(DMA_OUT_LINK, 0, OUTLINK_STOP);
        }
        clock(false);
    }
}

/// Which descriptor of the table at `base` lies at `addr`.
const fn desc_index(base: u32, addr: u32) -> Option<usize> {
    let off = addr.wrapping_sub(base);
    if off < DESCS as u32 * DESC_BYTES && off.is_multiple_of(DESC_BYTES) {
        Some((off / DESC_BYTES) as usize)
    } else {
        None
    }
}

/// The transmitter's module clock.
fn clock(on: bool) {
    // SAFETY: HP_SYS_CLKRST PERI_CLK_CTRL13, this controller's enable bit only, core 0 the single writer.
    unsafe { modify32(PERI_CLK_CTRL13, TX_CLK_EN, if on { TX_CLK_EN } else { 0 }) };
}

/// The transmitter's clock on, from the crystal, divided by `MCLK`. IDF's order: a small whole divider first, then the parts
/// of the fraction, the whole part last ("workaround for the double division issue").
///
/// # Safety
/// Core 0, the single writer of these words.
unsafe fn set_clock() {
    let set = |reg: usize, f: (u32, u32), v: u32| {
        // SAFETY: the caller's contract; one field of this controller's divider.
        unsafe { modify32(reg, f.0, v << f.1) }
    };
    // SAFETY: as above.
    unsafe {
        modify32(PERI_CLK_CTRL13, TX_CLK_SRC, TX_CLK_EN);
        modify32(PERI_CLK_CTRL14, 0, MST_CLK_SEL_TX);
    }
    for (n, x, y, z, yn1) in [(2, 0, 1, 0, 0), MCLK] {
        if n == 2 {
            set(PERI_CLK_CTRL13, TX_DIV_N, n);
        }
        set(PERI_CLK_CTRL14, TX_DIV_YN1, yn1);
        set(PERI_CLK_CTRL14, TX_DIV_Z, z);
        set(PERI_CLK_CTRL14, TX_DIV_Y, y);
        set(PERI_CLK_CTRL13, TX_DIV_X, x);
        set(PERI_CLK_CTRL13, TX_DIV_N, n);
    }
}

/// Hand the configuration to the transmitter's clock domain. False: it never took it.
fn latch() -> bool {
    // SAFETY: I2S0 TX_CONF; TX_UPDATE clears itself once the registers are taken over.
    unsafe {
        modify32(TX_CONF, 0, TX_UPDATE);
        (0..UPDATE_POLLS).any(|_| read32(TX_CONF) & TX_UPDATE == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_divider_gives_exactly_48_khz_from_the_crystal() {
        let (n, x, y, z, yn1) = MCLK;
        assert_eq!((n, yn1), (3, 0));
        // the fraction is z / ((x + 1) * z + y)
        let den = (x + 1) * z + y;
        assert_eq!((z, den), (49, 192));
        // 40 MHz = 48 kHz * 32 * 8 * (n + z / den), without a remainder
        let frame = u64::from(32 * BCK_DIV) * 48_000;
        assert_eq!(40_000_000 * u64::from(den), frame * u64::from(n * den + z));
        assert!(x < 512 && y < 512 && z < 512);
    }

    #[test]
    fn a_fraction_over_a_half_is_turned_round() {
        assert_eq!(divider(5, 3, 4), (5, 3, 0, 1, 1));
    }

    #[test]
    fn the_register_words_match_what_idf_writes_for_this_format() {
        // the reset value of TX_CONF is 0x00C0_F210 (hw_ver1 i2s_reg.h); mono, both halves, TDM, divider 8 on top
        assert_eq!(TX_CONF_WORD, (0x00C0_F210 & !(0x3F << 21)) | 1 << 5 | 1 << 6 | 1 << 19 | 7 << 21);
        assert_eq!(CONF1_WORD, 0x787B_C00F);
        assert_eq!(TDM_WORD, 0x0001_0001);
        assert_eq!(desc_word(BLOCK_BYTES), 0xC03C_03C0);
    }

    #[test]
    fn the_memory_is_descriptors_then_blocks_and_every_descriptor_is_found_again() {
        assert_eq!((BLOCKS_AT, MEM_BYTES), (DESCS as u32 * DESC_BYTES, 128 + 3 * 960));
        assert_eq!(BLOCK_BYTES as usize, SAMPLES * 2);
        let base = 0x4FF2_0000;
        for i in 0..DESCS {
            assert_eq!(desc_index(base, base + i as u32 * 16), Some(i));
        }
        for a in [0, base - 16, base + 8, base + 128, u32::MAX] {
            assert_eq!(desc_index(base, a), None, "{a:#x}");
        }
    }

    #[test]
    fn the_amplifier_stays_off() {
        const { assert!(!AMP_ON) };
    }
}
