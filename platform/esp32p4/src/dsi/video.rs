//! Stage 4: DPI scan-out (display-spec section 6). The host's DPI/video registers, the DSI bridge, and DW-GDMA
//! channel 0 in RELOAD multi-block mode: one block of one frame (129 600 64-bit items) repeats from the channel
//! registers with no descriptor, no memory write by the engine and no interrupt (owner decision D2, 2026-12-03; list
//! mode with a per-frame ISR re-arm, #628, is the fallback). Start order as IDF's `dpi_panel_init`: the channel first
//! (it waits on the bridge's handshake), then the host in video mode, then the bridge's DPI output.
//!
//! Evidence without interrupts: the channel's `cmpltd_blk_tfr_size` (items done in the current block) drops at every
//! new frame, so a busy-poll counts frames; the bridge's underrun bit latches in `int_raw` whatever `int_ena` says.
use super::regs::*;
use super::{modify, wait_until, Elapsed, Hw, MAX_POLLS};

// ---- the host's DPI side (base 0x500A_0000) -------------------------------------------------------------------------
const DPI_VCID: usize = HOST + 0x00C;
const DPI_COLOR_CODING: usize = HOST + 0x010; // 0: 16-bit config 1 (RGB565)
const DPI_CFG_POL: usize = HOST + 0x014; // 0: every signal active high
const VID_MODE_CFG: usize = HOST + 0x038;
const VID_PKT_SIZE: usize = HOST + 0x03C;
const VID_NUM_CHUNKS: usize = HOST + 0x040;
const VID_NULL_SIZE: usize = HOST + 0x044;
const VID_HSA_TIME: usize = HOST + 0x048;
const VID_HBP_TIME: usize = HOST + 0x04C;
const VID_HLINE_TIME: usize = HOST + 0x050;
const VID_VSA_LINES: usize = HOST + 0x054;
const VID_VBP_LINES: usize = HOST + 0x058;
const VID_VFP_LINES: usize = HOST + 0x05C;
const VID_VACTIVE_LINES: usize = HOST + 0x060;

/// Burst with sync pulses (type 2), LP allowed in vsa/vbp/vfp/vact/hbp/hfp (bits 8-13), a BTA ack per frame (b14),
/// LP commands in video mode (b15), no pattern generator: `esp_lcd_new_panel_dpi` with v2's flags.
pub const VID_MODE: u32 = 0x0000_FF02;

/// The panel timing (v2 `st7703_bono.h`): 720 active, hsync 60, hbp 120, hfp 106 (htotal 1006); 720 active lines,
/// vsync 4, vbp 20, vfp 20 (vtotal 764). 48 MHz / (1006 x 764) = 62.45 Hz.
pub const H: (u32, u32, u32, u32) = (720, 60, 120, 106);
pub const V: (u32, u32, u32, u32) = (720, 4, 20, 20);

/// The host's horizontal periods in lane byte clocks: x 1000 / 48 / 8 = 2.6041667, rounded half away from zero as
/// IDF's `roundf`: hsa 156, hbp 313, hline 156 + 313 + 1875 + 276 = 2620 (exact clock, no compensation).
pub const fn lane_bytes(pixels: u32) -> u32 {
    // pixels * 1000 / 384, rounded half up (all values positive)
    (pixels * 1000 * 2 + 384) / (2 * 384)
}
pub const HOST_H: (u32, u32, u32) =
    (lane_bytes(H.1), lane_bytes(H.2), { lane_bytes(H.1) + lane_bytes(H.2) + lane_bytes(H.0) + lane_bytes(H.3) });

/// (address, value, field mask) of the host DPI words, in IDF's order; read back under the hw_ver1 field masks, so a
/// reserved bit the 1.41a host happens to return never fails the check.
pub const HOST_DPI: [(usize, u32, u32); 14] = [
    (DPI_VCID, 0, 0x3),
    (DPI_COLOR_CODING, 0, 0x10F),
    (DPI_CFG_POL, 0, 0x1F),
    (VID_MODE_CFG, VID_MODE, 0x0111_FF03),
    (VID_PKT_SIZE, H.0, 0x3FFF),
    (VID_NUM_CHUNKS, 0, 0x1FFF),
    (VID_NULL_SIZE, 0, 0x1FFF),
    (VID_HSA_TIME, HOST_H.0, 0xFFF),
    (VID_HBP_TIME, HOST_H.1, 0xFFF),
    (VID_HLINE_TIME, HOST_H.2, 0x7FFF),
    (VID_VSA_LINES, V.1, 0x3FF),
    (VID_VBP_LINES, V.2, 0x3FF),
    (VID_VFP_LINES, V.3, 0x3FF),
    (VID_VACTIVE_LINES, V.0, 0x3FFF),
];

// ---- the bridge (base 0x500A_0800) ----------------------------------------------------------------------------------
const BRG_EN: usize = BRIDGE + 0x004; // dsi_en b0
const BRG_RAW_NUM_CFG: usize = BRIDGE + 0x00C;
pub const BRG_FIFO_FLOW_STATUS: usize = BRIDGE + 0x014; // raw_buf_depth [13:0]
const BRG_PIXEL_TYPE: usize = BRIDGE + 0x018;
const BRG_DPI_V_CFG0: usize = BRIDGE + 0x030;
const BRG_DPI_V_CFG1: usize = BRIDGE + 0x034;
const BRG_DPI_H_CFG0: usize = BRIDGE + 0x038;
const BRG_DPI_H_CFG1: usize = BRIDGE + 0x03C;
pub const BRG_DPI_MISC_CONFIG: usize = BRIDGE + 0x040; // dpi_en b0, fifo_underrun_discard_vcnt [15:4]
pub const BRG_DPI_CONFIG_UPDATE: usize = BRIDGE + 0x044;
/// `int_raw` bit 0: FIFO underrun. R/WTC/SS: hardware sets it, `int_clr` clears it, latched whatever `int_ena`.
pub const BRG_INT_CLR: usize = BRIDGE + 0x054;
pub const BRG_INT_RAW: usize = BRIDGE + 0x058;
pub const BRG_UNDERRUN: u32 = 1 << 0;
const BRG_DMA_FRAME_INTERVAL: usize = BRIDGE + 0x06C; // dma_multiblk_en b28
const BRG_DMA_FLOW_CTRL: usize = BRIDGE + 0x088; // dsi_dma_flow_controller b0, dma_flow_multiblk_num [7:4]
const BRG_RAW_BUF_ALMOST_EMPTY_THRD: usize = BRIDGE + 0x08C;

/// 720 x 720 x 16 bits in 64-bit units: the bridge's frame and the DMA block.
pub const FRAME_ITEMS: u32 = 720 * 720 * 16 / 64;
pub const VTOTAL: u32 = V.0 + V.1 + V.2 + V.3;
pub const HTOTAL: u32 = H.0 + H.1 + H.2 + H.3;

// ---- DW-GDMA (base 0x5008_1000), channel 0 --------------------------------------------------------------------------
const GDMA: usize = 0x5008_1000;
const GDMA_CFG0: usize = GDMA + 0x010; // dmac_en b0, int_en b1
pub const GDMA_CHEN0: usize = GDMA + 0x018; // ch_en [3:0], ch_en_we [11:8]
pub const GDMA_COMMON_INT_ST0: usize = GDMA + 0x050;
const GDMA_RESET0: usize = GDMA + 0x058; // dmac_rst b0, self-clearing
const CH0: usize = GDMA + 0x100;
pub const CH0_SAR0: usize = CH0;
const CH0_SAR1: usize = CH0 + 0x04;
pub const CH0_DAR0: usize = CH0 + 0x08;
const CH0_DAR1: usize = CH0 + 0x0C;
pub const CH0_BLOCK_TS0: usize = CH0 + 0x10;
pub const CH0_CTL0: usize = CH0 + 0x18;
pub const CH0_CTL1: usize = CH0 + 0x1C;
pub const CH0_CFG0: usize = CH0 + 0x20; // src_multblk_type [1:0], dst_multblk_type [3:2]
pub const CH0_CFG1: usize = CH0 + 0x24;
/// The first list item's address (`loc0` [31:6], `lms` b0 the master it is fetched through), list mode only (#632).
pub const CH0_LLP0: usize = CH0 + 0x28;
const CH0_LLP1: usize = CH0 + 0x2C;
/// `cmpltd_blk_tfr_size` [21:0]: items done in the current block.
pub const CH0_STATUS0: usize = CH0 + 0x30;
const CH0_INT_ST_ENA0: usize = CH0 + 0x80;
/// Channel 0 status: bit 0 BLOCK_TFR_DONE, bits 5-12 decode/slave errors, bit 13 SHADOWREG_OR_LLI_INVALID.
pub const CH0_INT_ST0: usize = CH0 + 0x88;
const CH0_INT_SIG_ENA0: usize = CH0 + 0x90;
pub const CH0_ERRORS: u32 = 0x3FE0;
pub const BLOCK_DONE: u32 = 1 << 0;
/// `int_clr0`: write 1 to clear a status bit.
pub const CH0_INT_CLR0: usize = CH0 + 0x98;
/// `DMAC_CHn_BLK_TFR_RESUMEREQ0` (write-only, bit 0): after an invalid list item the engine halts the channel and waits
/// for this before it fetches the item again (ESP32-P4 TRM 7.5).
pub const CH0_BLK_TFR_RESUMEREQ0: usize = CH0 + 0x48;
/// CH0_INT_ST0's `SHADOWREG_OR_LLI_INVALID_ERR` (bit 13): the engine fetched a list item whose valid bit was clear.
pub const LLI_INVALID: u32 = 1 << 13;

/// The bridge's write port (`MIPI_DSI_BRG_MEM_BASE`): the fixed destination, a peripheral endpoint, not a buffer.
pub const BRIDGE_FIFO: u32 = 0x5010_5000;

/// HP_SYS_CLKRST: `gdma_cpu_clk_en` soc_clk_ctrl0 b13, `gdma_sys_clk_en` soc_clk_ctrl1 b5, `rst_en_gdma`
/// hp_rst_en0 b21.
pub const SOC_CLK_CTRL0: usize = 0x500E_6014;
pub const GDMA_CPU_CLK_EN: u32 = 1 << 13;
pub const GDMA_SYS_CLK_EN: u32 = 1 << 5;
pub const RST_EN_GDMA: u32 = 1 << 21;

/// CTL lo: src master 1 (memory) INCR, dst master 0 (the bridge) FIXED, 64-bit both sides, src msize 512 items, dst
/// msize 256 items. CTL hi: arlen 16 and awlen 16 enabled, `ioc_blktfr` (b26) set so BLOCK_TFR_DONE latches once per
/// frame block: the frame counter, since `cmpltd_blk_tfr_size` reads a constant 129 599 in reload mode. `last` and
/// `valid` 0 (reload mode). Bench 2026-12-03: with ioc set, 63 blocks in 1 s, and a latch left uncleared for 100 ms
/// did not hold the next reload (the bridge FIFO kept moving, no underrun), so a slow reader cannot stall scan-out.
pub const CTL_LO: u32 = 0x001E_1B41;
pub const CTL_HI: u32 = 0x0410_8840;
/// cfg hi: M2P with the DMAC as flow controller (tt_fc 1), hardware handshake both sides, dst peripheral 0 (DSI),
/// priority 1, src_osr_lmt 4 (5 outstanding), dst_osr_lmt 1.
const CFG1_MASK: u32 = 0x7 | (1 << 3) | (1 << 4) | (3 << 12) | (7 << 17) | (0xF << 23) | (0xF << 27);
pub const CFG1: u32 = 1 | (1 << 17) | (4 << 23) | (1 << 27);
/// cfg lo: RELOAD on both sides (src_multblk_type 1, dst_multblk_type 1).
pub const CFG0_RELOAD: u32 = 0x5;
/// cfg lo: linked list on both sides (src_multblk_type 3, dst_multblk_type 3): the #632 scan-out ring.
pub const CFG0_LIST: u32 = 0xF;
/// A list item's CTL hi `shadowreg_or_lli_valid` (b31) and `_last` (b30).
pub const LLI_VALID: u32 = 1 << 31;
pub const LLI_LAST: u32 = 1 << 30;
/// The list-item master: 1, memory (the same as the source, `CTL_LO` sms).
const LLI_MASTER: u32 = 1;
/// A list item: 64 bytes, 64-byte aligned (`dw_gdma_link_list_item_t`); CTL hi is word 9.
pub const LLI_BYTES: u32 = 64;
pub const LLI_CTL_HI_WORD: usize = 9;

/// The words of one list item of the scan-out ring (#632, IDF's `dw_gdma_link_list_item_t` layout): a frame from
/// `sar`, `items` 64-bit items into the bridge, then the item at `next` (64-byte aligned), valid and not last.
pub const fn lli_words(sar: u32, next: u32, items: u32) -> [u32; 16] {
    let mut w = [0u32; 16];
    w[0] = sar;
    w[2] = BRIDGE_FIFO;
    w[4] = items - 1;
    w[6] = (next & !0x3F) | LLI_MASTER;
    w[8] = CTL_LO;
    w[LLI_CTL_HI_WORD] = CTL_HI | LLI_VALID;
    w
}
pub const RESET_US: u64 = 1_000;

/// What was programmed, read back, for one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoReport {
    /// SAR read back, and whether it is the claimed framebuffer's address (the kernel FAILs disp.dma otherwise).
    /// SAR as read back, opaque (review-684-s6b L4: the framebuffer's address leaves the platform only as `FbAddr`).
    pub sar: crate::dma::FbAddr,
    pub sar_ok: bool,
    pub dar: u32,
    pub block_ts: u32,
    pub ctl: (u32, u32),
    pub cfg: (u32, u32),
    pub chen: u32,
    pub mode_cfg: u32,
    pub dpi_misc: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFail {
    /// The DW-GDMA reset did not self-clear within `RESET_US`: `reset0`.
    DmaReset(u32),
    /// A host DPI word did not read back: its index in `HOST_DPI`.
    HostWord(usize),
    /// A channel or bridge word did not read back: the word.
    Program(u32),
}

/// The scan-out source: the framebuffer's cached-alias address and the 64-bit items per frame. Only built from a
/// `ScanoutBuf` (review-684 L8): private fields, so only the claimed address goes into SAR and items x 8 is the
/// buffer's frame length, never more than its region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    addr: u32,
    items: u32,
    /// The first list item's address in list mode (#632 ring); 0 for RELOAD mode.
    lli: u32,
}
impl From<&crate::dma::ScanoutBuf> for Source {
    fn from(fb: &crate::dma::ScanoutBuf) -> Source {
        Source { addr: fb.addr().get(), items: fb.len() / 8, lli: 0 }
    }
}
impl Source {
    /// The address, for the platform's host tests only (review-684-s6b L4).
    #[cfg(test)]
    pub(crate) const fn addr(&self) -> u32 {
        self.addr
    }
    pub const fn items(&self) -> u32 {
        self.items
    }
    /// List mode from the ring (#632, internal SRAM since #917; `ScanoutBuf::write_ring` wrote it back), first frame `fb`.
    pub fn ring(fb: &crate::dma::ScanoutBuf) -> Source {
        Source { lli: crate::dma::ring_base(), ..Source::from(fb) }
    }
    /// `a`'s byte offset inside this source's frame (SAR read while the engine runs on it); None outside it.
    pub fn offset_of(&self, a: crate::dma::FbAddr) -> Option<u32> {
        let off = a.get().wrapping_sub(self.addr);
        (off < self.items * 8).then_some(off)
    }
    /// The host tests' list-mode source.
    #[cfg(test)]
    pub(crate) const fn ring_for_test(addr: u32, lli: u32) -> Source {
        Source { addr, items: FRAME_ITEMS, lli }
    }
    /// The host tests' framebuffer: the reserved region's cached alias and one frame.
    #[cfg(test)]
    pub(crate) const fn for_test(addr: u32) -> Source {
        Source { addr, items: FRAME_ITEMS, lli: 0 }
    }
}

fn gdma_reset(hw: &mut impl Hw) -> Result<(), VideoFail> {
    modify(hw, SOC_CLK_CTRL0, 0, GDMA_CPU_CLK_EN);
    modify(hw, SOC_CLK_CTRL1, 0, GDMA_SYS_CLK_EN);
    modify(hw, HP_RST_EN0, 0, RST_EN_GDMA);
    modify(hw, HP_RST_EN0, RST_EN_GDMA, 0);
    hw.write(GDMA_RESET0, 1);
    wait_until(hw, GDMA_RESET0, RESET_US, |v| v & 1 == 0).map_err(|(_, v)| VideoFail::DmaReset(v))?;
    hw.write(GDMA_CFG0, 0x3); // dmac_en, int_en (int_en only gates the line; no line is routed)
    Ok(())
}

/// Channel 0 in reload mode over `src` (or list mode from its ring, #632); not enabled yet.
fn gdma_channel(hw: &mut impl Hw, src: Source) -> Result<(), VideoFail> {
    modify(hw, CH0_CFG1, CFG1_MASK, CFG1);
    if src.lli != 0 {
        return gdma_list(hw, src);
    }
    modify(hw, CH0_CFG0, 0xF, CFG0_RELOAD);
    hw.write(CH0_SAR0, src.addr);
    hw.write(CH0_SAR1, 0);
    hw.write(CH0_DAR0, BRIDGE_FIFO);
    hw.write(CH0_DAR1, 0);
    hw.write(CH0_BLOCK_TS0, src.items - 1);
    hw.write(CH0_CTL0, CTL_LO);
    hw.write(CH0_CTL1, CTL_HI);
    // Error status, plus BLOCK_TFR_DONE (bit 0) as the frame counter: `cmpltd_blk_tfr_size` does not move in reload
    // mode (bench 2026-12-03: 0 changes in 1 s with the FIFO moving); and the suspend/disable/abort events the stop
    // escalation waits on (`stop_channel`, their reset value is on). Status only, never an interrupt line.
    hw.write(CH0_INT_ST_ENA0, CH0_ERRORS | BLOCK_DONE | CH_STOP_EVENTS);
    hw.write(CH0_INT_SIG_ENA0, 0);
    let ok = hw.read(CH0_SAR0) == src.addr
        && hw.read(CH0_BLOCK_TS0) & 0x3F_FFFF == src.items - 1
        && hw.read(CH0_CFG0) & 0xF == CFG0_RELOAD;
    ok.then_some(()).ok_or(VideoFail::Program(hw.read(CH0_SAR0)))
}

/// List mode: SAR, DAR, BLOCK_TS and CTL come from the list items the channel fetches; only the first item's
/// address is programmed (through master 1, memory).
fn gdma_list(hw: &mut impl Hw, src: Source) -> Result<(), VideoFail> {
    modify(hw, CH0_CFG0, 0xF, CFG0_LIST);
    hw.write(CH0_LLP0, (src.lli & !0x3F) | LLI_MASTER);
    hw.write(CH0_LLP1, 0);
    hw.write(CH0_INT_ST_ENA0, CH0_ERRORS | BLOCK_DONE | CH_STOP_EVENTS);
    hw.write(CH0_INT_SIG_ENA0, 0);
    let ok = hw.read(CH0_LLP0) & !0x3F == src.lli & !0x3F && hw.read(CH0_CFG0) & 0xF == CFG0_LIST;
    ok.then_some(()).ok_or(VideoFail::Program(hw.read(CH0_LLP0)))
}

/// SAR now, opaque: where the engine reads (it tracks the transfer while the channel runs, bench 2026-12-03).
pub fn sar(hw: &mut impl Hw) -> crate::dma::FbAddr {
    crate::dma::FbAddr::new(hw.read(CH0_SAR0))
}

fn host_dpi(hw: &mut impl Hw) -> Result<(), VideoFail> {
    for (a, v, m) in HOST_DPI {
        modify(hw, a, m, v);
    }
    match HOST_DPI.iter().position(|(a, v, m)| hw.read(*a) & m != *v) {
        Some(i) => Err(VideoFail::HostWord(i)),
        None => Ok(()),
    }
}

/// The bridge words (`esp_lcd_new_panel_dpi` and the hal's timing writers), `dpi_en` still 0.
fn bridge(hw: &mut impl Hw) -> Result<(), VideoFail> {
    hw.write(BRG_RAW_NUM_CFG, (1 << 31) | FRAME_ITEMS); // raw_num_total_set, aligned (unalign_64bit_en 0)
    modify(hw, BRG_DPI_MISC_CONFIG, 0xFFF1, VTOTAL << 4);
    modify(hw, BRG_PIXEL_TYPE, 0x7F, 2); // raw_type RGB565 (in and out on rev 1), dpi_config 0, data_in_type 0
    modify(hw, BRG_DMA_FLOW_CTRL, 0xF1, 1 << 4); // the DMA is the flow controller, one block per frame
    modify(hw, BRG_DMA_FRAME_INTERVAL, 1 << 28, 0);
    modify(hw, BRG_DMA_REQ_CFG, BRG_BURST_LEN, 256);
    modify(hw, BRG_RAW_BUF_ALMOST_EMPTY_THRD, 0x7FF, 1024 - 256);
    hw.write(BRG_DPI_H_CFG0, (H.0 << 16) | HTOTAL);
    hw.write(BRG_DPI_H_CFG1, (H.1 << 16) | H.2);
    hw.write(BRG_DPI_V_CFG0, (V.0 << 16) | VTOTAL);
    hw.write(BRG_DPI_V_CFG1, (V.1 << 16) | V.2);
    modify(hw, BRG_EN, 0, 1);
    hw.write(BRG_DPI_CONFIG_UPDATE, 1);
    let raw = hw.read(BRG_RAW_NUM_CFG);
    (raw & 0x3F_FFFF == FRAME_ITEMS).then_some(()).ok_or(VideoFail::Program(raw))
}

/// Program everything, then start in IDF's order: channel enable, host video mode, bridge DPI output + update. The
/// bridge's latched underrun is cleared first so the scan's reading is this run's.
pub fn start(hw: &mut impl Hw, src: Source) -> Result<VideoReport, VideoFail> {
    gdma_reset(hw)?;
    gdma_channel(hw, src)?;
    host_dpi(hw)?;
    bridge(hw)?;
    hw.write(BRG_INT_CLR, BRG_UNDERRUN);
    // The channel words are read back before the enable: once it runs, SAR and CTL hi track the transfer (bench
    // 2026-12-03: SAR read 0x48410200 a moment after the enable).
    let sar = hw.read(CH0_SAR0);
    let mut r = VideoReport {
        sar: crate::dma::FbAddr::new(sar),
        // List mode loads SAR from the first item at the enable.
        sar_ok: sar == src.addr || src.lli != 0,
        dar: hw.read(CH0_DAR0),
        block_ts: hw.read(CH0_BLOCK_TS0),
        ctl: (hw.read(CH0_CTL0), hw.read(CH0_CTL1)),
        cfg: (hw.read(CH0_CFG0), hw.read(CH0_CFG1)),
        chen: 0,
        mode_cfg: 0,
        dpi_misc: 0,
    };
    hw.write(GDMA_CHEN0, 0x101);
    hw.write(MODE_CFG, 0);
    modify(hw, BRG_DPI_MISC_CONFIG, 0, 1);
    hw.write(BRG_DPI_CONFIG_UPDATE, 1);
    (r.chen, r.mode_cfg, r.dpi_misc) = (hw.read(GDMA_CHEN0), hw.read(MODE_CFG), hw.read(BRG_DPI_MISC_CONFIG));
    Ok(r)
}

/// Take the channel's BLOCK_TFR_DONE latch (#632): true when a frame block completed since the last take, and the
/// latch cleared. The kernel's frame counter is its one caller after bring-up (the watch gets `done` from that counter,
/// `watch::sample_with`), so no two readers race for one latch.
pub fn take_frame(hw: &mut impl Hw) -> bool {
    let done = hw.read(CH0_INT_ST0) & BLOCK_DONE != 0;
    if done {
        hw.write(CH0_INT_CLR0, BLOCK_DONE);
        // the item that frame came from was written back with its valid bit clear (#917): valid again before the ring
        // comes round to it
        hw.rearm_ring();
    }
    done
}

// No retarget of a running channel (#632, psram-architecture §11 M-4, bench 2026-12-07): a write of CH0_SAR0 while
// the channel is enabled is refused by the DW-GDMA's slave interface (`slvif_wronchen_err`) and comes back to core 0
// as a store access fault (mcause 7, mtval 0x50081100). A flip between two framebuffers needs list mode with a
// per-frame restart (IDF's way) or a descriptor chain in memory: the compositor's ring (`CFG0_LIST`, `ring_item`), whose
// items the engine fetches at each frame's end, so a flip rewrites memory only. The engine writes each finished item back
// with its valid bit clear (TRM 7.5 "LLI write-back"; bench ac783b6a saw them stay valid only because the ring was in
// PSRAM, where the TRM says not to keep LLIs without SSTAT/DSTAT write-back): every frame block re-arms the ring.

/// The tier-2 reading over one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scan {
    /// New blocks seen (`cmpltd_blk_tfr_size` dropped).
    pub frames: u32,
    /// BLOCK_TFR_DONE latches seen and cleared: one per completed frame block, if the engine raises it.
    pub blocks: u32,
    /// Polls whose value differed from the one before: the engine moves even if no drop was seen.
    pub changes: u32,
    pub window_us: u64,
    /// The longest gap between two polls; a drop is missed only if a gap exceeds a frame (16 ms).
    pub max_gap_us: u64,
    /// Polls whose bridge FIFO depth differed from the one before: a second liveness signal, in case
    /// `cmpltd_blk_tfr_size` does not move in reload mode.
    pub fifo_changes: u32,
    /// The bridge underrun latch and DSI `int_st1` as found at the window's start (start-up transients), before the
    /// latch is cleared; `underrun` and `dsi_st1` are the window's own.
    pub start_underrun: bool,
    pub start_dsi_st1: u32,
    pub underrun: bool,
    /// DSI host `int_st1` at the window's end (bit 19 `dpi_buff_pld_under`, bit 7 `dpi_pld_wr_err`); whether it clears
    /// on read is not settled, so a sticky start-up bit can show here too: compare with `start_dsi_st1`.
    pub dsi_st1: u32,
    pub dma_st: u32,
    pub dma_common: u32,
    pub fifo_depth: u32,
    pub last: u32,
    /// The clock stopped (or stopped answering) during the window: nothing in it can be trusted (review-684 L10).
    pub clock_stalled: bool,
}
impl Scan {
    /// Frames per second x 100, from the BLOCK_TFR_DONE count where the engine raises it, else the progress drops.
    pub fn fps_x100(&self) -> u64 {
        (self.counted() as u64 * 100_000_000).checked_div(self.window_us).unwrap_or(0)
    }
    pub fn counted(&self) -> u32 {
        self.blocks.max(self.frames)
    }
    /// 62.45 Hz expected: 61-64 counts as running at rate; no underrun anywhere and no DMA error.
    pub fn healthy(&self) -> bool {
        (6_100..=6_400).contains(&self.fps_x100())
            && !self.underrun
            && self.dsi_st1 & ((1 << 19) | (1 << 7)) == 0
            && self.dma_st & CH0_ERRORS == 0
    }
    /// The engine reported an error, or none of the block-done latch, the block progress and the bridge FIFO moved:
    /// scan-out is not running. One still counter alone is not enough (bench 2026-12-03: `cmpltd_blk_tfr_size`
    /// reads a constant in reload mode while frames go out).
    pub fn dead(&self) -> bool {
        self.clock_stalled
            || self.dma_st & CH0_ERRORS != 0
            || (self.changes == 0 && self.fifo_changes == 0 && self.blocks == 0)
    }
}

/// Busy-poll the channel's progress for `window_us` (bounded also by `MAX_POLLS`, and ended by a stopped clock).
pub fn measure(hw: &mut impl Hw, window_us: u64) -> Scan {
    let mut s = Scan {
        frames: 0,
        blocks: 0,
        changes: 0,
        window_us: 0,
        max_gap_us: 0,
        fifo_changes: 0,
        start_underrun: hw.read(BRG_INT_RAW) & BRG_UNDERRUN != 0,
        start_dsi_st1: hw.read(INT_ST1),
        underrun: false,
        dsi_st1: 0,
        dma_st: 0,
        dma_common: 0,
        fifo_depth: 0,
        last: 0,
        clock_stalled: false,
    };
    hw.write(BRG_INT_CLR, BRG_UNDERRUN);
    let Some(mut clock) = Elapsed::start(hw) else {
        s.clock_stalled = true;
        return s;
    };
    let mut t_prev = 0;
    let depth = |hw: &mut _| Hw::read(hw, BRG_FIFO_FLOW_STATUS) & 0x3FFF;
    let (mut last, mut last_depth) = (hw.read(CH0_STATUS0) & 0x3F_FFFF, depth(hw));
    for _ in 0..MAX_POLLS {
        let v = hw.read(CH0_STATUS0) & 0x3F_FFFF;
        let d = depth(hw);
        let Some(t) = clock.tick(hw) else {
            s.clock_stalled = true;
            break;
        };
        s.max_gap_us = s.max_gap_us.max(t.saturating_sub(t_prev));
        t_prev = t;
        s.frames += (v < last) as u32;
        if hw.read(CH0_INT_ST0) & BLOCK_DONE != 0 {
            hw.write(CH0_INT_CLR0, BLOCK_DONE);
            hw.rearm_ring();
            s.blocks += 1;
        }
        s.changes += (v != last) as u32;
        s.fifo_changes += (d != last_depth) as u32;
        (last, last_depth) = (v, d);
        s.window_us = t;
        if s.window_us >= window_us {
            break;
        }
    }
    s.last = last;
    s.underrun = hw.read(BRG_INT_RAW) & BRG_UNDERRUN != 0;
    s.dsi_st1 = hw.read(INT_ST1);
    s.dma_st = hw.read(CH0_INT_ST0);
    s.dma_common = hw.read(GDMA_COMMON_INT_ST0);
    s.fifo_depth = hw.read(BRG_FIFO_FLOW_STATUS) & 0x3FFF;
    s
}

/// DW-GDMA back in reset with both clocks off (the unwind's last DMA step, after `stop`; review-684 L5's shape).
pub fn power_off(hw: &mut impl Hw) {
    modify(hw, HP_RST_EN0, 0, RST_EN_GDMA);
    modify(hw, SOC_CLK_CTRL0, GDMA_CPU_CLK_EN, 0);
    modify(hw, SOC_CLK_CTRL1, GDMA_SYS_CLK_EN, 0);
}

/// `chen1`: `ch_abort` [3:0], `ch_abort_we` [11:8] (hw_ver1 `dw_gdma_struct.h` ch1_abort bit 0, ch1_abort_we bit 8;
/// IDF `dw_gdma_ll_channel_abort` writes 0x101 << ch and waits for it to clear).
pub const GDMA_CHEN1: usize = GDMA + 0x01C;
/// `chen0` suspend for channel 0: `ch1_susp` bit 16 with its write enable `ch1_susp_we` bit 24 (hw_ver1
/// `dw_gdma_struct.h`; IDF `dw_gdma_ll_channel_suspend` writes 0x1010000 << ch).
pub const CHEN0_SUSPEND: u32 = 0x0101_0000;
/// Channel status `ch_suspended_intstat` (bit 29), with `ch_disabled` 30 and `ch_aborted` 31 (hw_ver1
/// `dw_gdma_struct.h`, IDF `DW_GDMA_LL_CHANNEL_EVENT_SUSPENDED`); status only, their `int_st_ena0` bits are set at
/// start.
pub const CH_SUSPENDED: u32 = 1 << 29;
pub const CH_STOP_EVENTS: u32 = (1 << 29) | (1 << 30) | (1 << 31);
/// Each stop step's bound. A plain disable may only take effect at the end of the current block (a 16 ms frame in
/// reload mode; Linux dw-axi-dmac waits up to 50 ms), so the first wait covers more than a frame.
pub const DISABLE_US: u64 = 20_000;
pub const SUSPEND_US: u64 = 20_000;
pub const ABORT_US: u64 = 20_000;

/// How the channel stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopVia {
    /// A plain `chen0` disable.
    Disabled,
    /// Suspended, then disabled.
    Suspended,
    /// Aborted through `chen1`.
    Aborted,
    /// None of them: the channel is still enabled and may hold an AXI burst open.
    Stuck,
}

/// A stop and what each step took (None: the step did not run).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stop {
    pub via: StopVia,
    /// `chen0` at the end: bit 0 set unless the channel stopped.
    pub chen: u32,
    pub disable_us: u64,
    pub suspend_us: Option<u64>,
    /// Whether the suspend step saw `CH_SUSPENDED` (review-684-dsi L3): `StopVia::Suspended` with `false` means
    /// the suspend timed out and only the second disable took. False when no suspend ran.
    pub suspend_acked: bool,
    pub abort_us: Option<u64>,
}
impl Stop {
    pub const fn stopped(&self) -> bool {
        !matches!(self.via, StopVia::Stuck)
    }
}

fn off(hw: &mut impl Hw, us: u64) -> (bool, u64) {
    match wait_until(hw, GDMA_CHEN0, us, |v| v & 1 == 0) {
        Ok((t, _)) => (true, t),
        Err((t, _)) => (false, t),
    }
}

/// Stop the channel, escalating (review-684-dsi M3): (1) a plain disable, waited for up to `DISABLE_US`, more than a
/// frame; (2) suspend, wait for `CH_SUSPENDED`, then disable; (3) abort through `chen1`, waited for; (4) only if all
/// fail, `StopVia::Stuck`.
pub fn stop_channel(hw: &mut impl Hw) -> Stop {
    hw.write(GDMA_CHEN0, 0x100);
    let (ok, disable_us) = off(hw, DISABLE_US);
    let mut s =
        Stop { via: StopVia::Disabled, chen: 0, disable_us, suspend_us: None, suspend_acked: false, abort_us: None };
    if !ok {
        hw.write(GDMA_CHEN0, CHEN0_SUSPEND);
        let acked = wait_until(hw, CH0_INT_ST0, SUSPEND_US, |v| v & CH_SUSPENDED != 0);
        let t = acked.map_or_else(|(t, _)| t, |(t, _)| t);
        hw.write(GDMA_CHEN0, 0x100);
        let (ok, t2) = off(hw, RESET_US);
        s.suspend_us = Some(t + t2);
        s.suspend_acked = acked.is_ok();
        s.via = StopVia::Suspended;
        if !ok {
            hw.write(GDMA_CHEN1, 0x101);
            let r = wait_until(hw, GDMA_CHEN1, ABORT_US, |v| v & 0x101 == 0);
            let (ok, t3) = off(hw, RESET_US);
            s.abort_us = Some(r.map_or_else(|(t, _)| t, |(t, _)| t) + t3);
            s.via = if ok && r.is_ok() { StopVia::Aborted } else { StopVia::Stuck };
        }
    }
    s.chen = hw.read(GDMA_CHEN0);
    s
}

/// Stop scan-out (display-spec section 10, steps 1-2): the channel stopped (`stop_channel`), then, only if it
/// stopped, the bridge's DPI output and the bridge off. A stuck channel (#689 L1) may hold an AXI burst open into
/// the bridge: the bridge stays enabled and draining (review-684-dsi M1) and the caller must not reset the
/// controller under it (`power_off`).
pub fn stop(hw: &mut impl Hw) -> Stop {
    let s = stop_channel(hw);
    if s.stopped() {
        modify(hw, BRG_DPI_MISC_CONFIG, 1, 0);
        hw.write(BRG_DPI_CONFIG_UPDATE, 1);
        modify(hw, BRG_EN, 1, 0);
    }
    s
}
