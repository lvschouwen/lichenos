//! What leaves the badge's sound pins, read back (#874, the check image's rows only; no other image calls it). The receiving
//! half of the same I2S0 runs as a slave on the three pads themselves: the GPIO matrix feeds it the bit clock, the frame
//! clock and the data from the inputs of GPIO26, GPIO25 and GPIO27, so a wrong pin, a wrong format or a wrong divider shows.
//! AHB-DMA receive channel 0 puts `SAMPLES` samples in memory, once.
//!
//! Register sequences as in the parent module: ported from ESP-IDF v6.1 (Apache-2.0, Copyright Espressif Systems (Shanghai)
//! CO LTD), the `_rx_` halves of the same files.
use super::*;

/// Descriptors and blocks of one capture.
const TAP_BLOCKS: usize = 4;
/// Samples in one capture (40 ms: more than the output queues, so it crosses its block ends).
pub const TAP_SAMPLES: usize = TAP_BLOCKS * SAMPLES;

/// The memory a capture goes to, in internal memory. The DMA writes it, so it shares no cache line with anything else.
#[repr(C, align(128))]
pub struct TapMem {
    blocks: [[u32; WORDS]; TAP_BLOCKS],
    descs: [[u32; 4]; TAP_BLOCKS],
}
pub const TAP_BYTES: u32 = core::mem::size_of::<TapMem>() as u32;
pub const TAP_ALIGN: u32 = core::mem::align_of::<TapMem>() as u32;
impl TapMem {
    pub const fn new() -> TapMem {
        TapMem { blocks: [[0; WORDS]; TAP_BLOCKS], descs: [[0; 4]; TAP_BLOCKS] }
    }
}
impl Default for TapMem {
    fn default() -> Self {
        TapMem::new()
    }
}

const RX_CONF: usize = I2S + 0x20;
const RX_CONF1: usize = I2S + 0x28;
const RX_PDM2PCM_CONF: usize = I2S + 0x48;
const RX_TDM_CTRL: usize = I2S + 0x50;
const RX_TIMING: usize = I2S + 0x58;
const RX_EOF_NUM: usize = I2S + 0x64;
const RX_PDM2PCM_EN: u32 = 1 << 19;
/// Slave (3), one channel (6), the first slot's (9).
const RX_CONF_WORD: u32 = CONF_FORMAT | 1 << 3 | 1 << 6 | 1 << 9;

const DMA_IN_CONF0: usize = DMA + 0x70;
const DMA_IN_LINK: usize = DMA + 0x80;
const DMA_IN_PERI_SEL: usize = DMA + 0xA0;
const DMA_IN_LINK_ADDR: usize = DMA + 0x3AC;
const IN_RST: u32 = 1;
const INLINK_STOP: u32 = 1 << 1;
const INLINK_START: u32 = 1 << 2;

const PERI_CLK_CTRL11: usize = 0x500E_6044;
const PERI_CLK_CTRL12: usize = 0x500E_6048;
const RX_CLK_EN: u32 = 1 << 24;
const RX_CLK_SRC: u32 = 3 << 25;

const SIG_SD_IN: u32 = 28;
const SIG_BCK_IN: u32 = 29;
const SIG_WS_IN: u32 = 30;

/// Is the output at rest: the transmitter's clock off, the transmitter stopped, the DMA channel's list machine idle
/// (OUTLINK_PARK)?
pub fn at_rest() -> [bool; 3] {
    // SAFETY: reads without side effects of the output's own registers (`Out::new` clocked them).
    let (clk, conf, link) = unsafe { (read32(PERI_CLK_CTRL13), read32(TX_CONF), read32(DMA_OUT_LINK)) };
    [clk & TX_CLK_EN == 0, conf & TX_START == 0, link & 1 << 3 != 0]
}

/// The receiving half, set up. Core 0's, outside any trap handler.
pub struct Tap {
    mem: KernelBuf,
}

impl Tap {
    /// Set the receiver up beside a running or stopped `Out`.
    ///
    /// # Safety
    /// As `Out::new`, for a `TapMem`; an `Out` exists (its bring-up clocks the controller and the DMA).
    pub unsafe fn new(mem: KernelBuf) -> Result<Tap, InitError> {
        if mem.len() != TAP_BYTES || !mem.addr().is_multiple_of(TAP_ALIGN) {
            return Err(InitError::Buffer);
        }
        for (pin, signal) in [(BCLK_PIN, SIG_BCK_IN), (LRCLK_PIN, SIG_WS_IN), (DIN_PIN, SIG_SD_IN)] {
            gpio::route_input(pin, signal, false).map_err(|_| InitError::Pin)?;
        }
        let (n, x, y, z, yn1) = MCLK;
        // SAFETY: HP_SYS_CLKRST's receiver fields of this controller, core 0 the single writer; then I2S0's receiver
        // registers and the receive channel's.
        unsafe {
            modify32(PERI_CLK_CTRL11, RX_CLK_SRC, RX_CLK_EN);
            modify32(PERI_CLK_CTRL13, 0x3FF, z | yn1 << 9);
            modify32(PERI_CLK_CTRL12, 0x3FF_FFFF, n | x << 8 | y << 17);
            write32(RX_CONF, RX_CONF_WORD);
            write32(RX_CONF1, CONF1_WORD);
            write32(RX_TDM_CTRL, TDM_WORD);
            write32(RX_TIMING, 0);
            modify32(RX_PDM2PCM_CONF, RX_PDM2PCM_EN, 0);
            write32(RX_EOF_NUM, BLOCK_BYTES - 1);
            write32(DMA_IN_CONF0, 0);
            write32(DMA_IN_PERI_SEL, PERI_I2S0);
        }
        Ok(Tap { mem })
    }

    fn block(&self, i: usize) -> u32 {
        self.mem.addr() + i as u32 * BLOCK_BYTES
    }
    fn desc(&self, i: usize) -> u32 {
        self.mem.addr() + core::mem::offset_of!(TapMem, descs) as u32 + i as u32 * DESC_BYTES
    }

    /// Clear the memory and take the next `TAP_SAMPLES` samples from the pads. False: the caches or the receiver failed.
    pub fn capture(&mut self) -> bool {
        for i in 0..TAP_BLOCKS {
            for n in 0..WORDS {
                // SAFETY: inside the `TapMem` this value owns; no capture runs (the channel is reset below).
                unsafe { core::ptr::write_volatile((self.block(i) as usize + 4 * n) as *mut u32, 0) };
            }
            let next = if i + 1 < TAP_BLOCKS { self.desc(i + 1) } else { 0 };
            // word 0 of a receive descriptor: the size, and the DMA's
            let words = [BLOCK_BYTES | 1 << 31, self.block(i), next, 0];
            for (n, w) in words.into_iter().enumerate() {
                // SAFETY: as above.
                unsafe { core::ptr::write_volatile((self.desc(i) as usize + 4 * n) as *mut u32, w) };
            }
        }
        // SAFETY: core 0 outside any trap handler (`new`'s contract).
        if unsafe { crate::psram::map::cache_writeback(self.mem.addr() as usize, TAP_BYTES as usize) } != 0 {
            return false;
        }
        // SAFETY: I2S0's receiver registers and the receive channel's, in IDF's order.
        unsafe {
            write32(RX_CONF, RX_CONF_WORD | 1);
            write32(RX_CONF, RX_CONF_WORD);
            write32(DMA_IN_CONF0, IN_RST);
            write32(DMA_IN_CONF0, 0);
            write32(RX_CONF, RX_CONF_WORD | 1 << 1);
            write32(RX_CONF, RX_CONF_WORD);
            write32(DMA_IN_LINK_ADDR, self.desc(0));
            modify32(DMA_IN_LINK, 0, INLINK_START);
            modify32(RX_CONF, 0, TX_UPDATE);
            let taken = (0..UPDATE_POLLS).any(|_| read32(RX_CONF) & TX_UPDATE == 0);
            modify32(RX_CONF, 0, TX_START);
            taken
        }
    }

    /// Captured sample `i`, as memory holds it (the cached copy is the zeros of `capture`).
    pub fn sample(&self, i: usize) -> i16 {
        let i = i % TAP_SAMPLES;
        // SAFETY: a word inside the `TapMem` this value owns, in internal memory.
        let w = unsafe { crate::mailbox::read_uncached((self.mem.addr() as usize + 2 * i) & !3) };
        (w >> (16 * (i % 2))) as i16
    }

    /// The receiver and its clock off.
    pub fn stop(&mut self) {
        // SAFETY: I2S0's receiver, the receive channel, and the receiver's clock enable.
        unsafe {
            modify32(RX_CONF, TX_START, 0);
            modify32(DMA_IN_LINK, 0, INLINK_STOP);
            modify32(PERI_CLK_CTRL11, RX_CLK_EN, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_has_its_cache_lines_to_itself() {
        assert_eq!(TAP_BYTES % TAP_ALIGN, 0);
        assert_eq!(core::mem::offset_of!(TapMem, blocks), 0);
        assert_eq!(TAP_SAMPLES * 2, core::mem::offset_of!(TapMem, descs));
    }
}
