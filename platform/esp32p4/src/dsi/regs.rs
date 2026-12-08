//! Register addresses and fields of the display path (#684 stage 1), from the hw_ver1 struct headers of ESP-IDF v6.1
//! as extracted by a host program (display-spec section "Sources"): each field set to all ones in a zeroed struct,
//! offset and mask printed. Only what stage 1 touches is here.

// ---- PMU: the VO3 LDO (VDD_MIPI_DPHY) and the SPLL power-up trigger ---------------------------------------------
const PMU: usize = 0x5011_5000;
/// `PMU.ext_ldo[1].pmu_ext_ldo`: LDO channel 3 is unit 2, and unit 2 is ext_ldo index 1 (`ldo_ll.h` index_array
/// {0, 3, 1, 4}).
pub const LDO_VO3: usize = PMU + 0x1C0;
/// `PMU.ext_ldo[1].pmu_ext_ldo_ana`.
pub const LDO_VO3_ANA: usize = PMU + 0x1C4;
pub const LDO_FORCE_TIEH_SEL: u32 = 1 << 7;
pub const LDO_XPD: u32 = 1 << 8;
pub const LDO_TIEH_SEL: u32 = 7 << 9;
pub const LDO_TIEH: u32 = 1 << 14;
pub const ANA_MUL_SHIFT: u32 = 23;
pub const ANA_MUL: u32 = 7 << ANA_MUL_SHIFT;
pub const ANA_EN_VDET: u32 = 1 << 26;
pub const ANA_EN_CUR_LIM: u32 = 1 << 27;
pub const ANA_DREF_SHIFT: u32 = 28;
pub const ANA_DREF: u32 = 0xF << ANA_DREF_SHIFT;

/// `PMU_IMM_HP_CK_POWER`: write-trigger bits, nothing reads back.
pub const PMU_IMM_HP_CK_POWER: usize = PMU + 0xCC;
/// `PMU_TIE_HIGH_XPD_SPLL` (bit 28) | `PMU_TIE_HIGH_XPD_SPLL_I2C` (bit 24), hw_ver1 `pmu_reg.h`.
pub const IMM_SPLL_POWER: u32 = (1 << 28) | (1 << 24);
/// `PMU_TIE_HIGH_GLOBAL_SPLL_ICG` (bit 18).
pub const IMM_SPLL_GATE: u32 = 1 << 18;

// ---- eFuse: read only (the LDO calibration) ------------------------------------------------------------------------
pub const EFUSE_RD_MAC_SYS_2: usize = 0x5012_D04C;
pub const EFUSE_RD_MAC_SYS_3: usize = 0x5012_D050;

// ---- HP_SYS_CLKRST ---------------------------------------------------------------------------------------------------
const CLKRST: usize = 0x500E_6000;
/// `soc_clk_ctrl1.dsi_sys_clk_en` bit 12: the APB clock of the DSI host and bridge registers.
pub const SOC_CLK_CTRL1: usize = CLKRST + 0x018;
pub const DSI_SYS_CLK_EN: u32 = 1 << 12;
/// `ref_clk_ctrl1`: `ref_240m_clk_en` bit 30, `ref_20m_clk_div_num` [23:16].
pub const REF_CLK_CTRL1: usize = CLKRST + 0x028;
pub const REF_240M_EN: u32 = 1 << 30;
pub const REF_20M_DIV_SHIFT: u32 = 16;
pub const REF_20M_DIV: u32 = 0xFF << REF_20M_DIV_SHIFT;
/// SPLL 480 MHz / (23 + 1) = 20 MHz: the PHY PLL maths assumes exactly this.
pub const REF_20M_DIV_RESET: u32 = 23;
/// `ref_clk_ctrl2.ref_20m_clk_en` bit 8.
pub const REF_CLK_CTRL2: usize = CLKRST + 0x02C;
pub const REF_20M_EN: u32 = 1 << 8;
/// `peri_clk_ctrl02.mipi_dsi_dphy_clk_src_sel` [31:30]: on rev 1 the PHY config clock AND the PHY PLL reference;
/// 0 = PLL_F20M (`mipi_dsi_ll.h`, the `CHIP_SUPPORT_MIN_REV < 300` branch).
pub const PERI_CLK_CTRL02: usize = CLKRST + 0x038;
pub const DPHY_CLK_SRC: u32 = 3 << 30;
/// `peri_clk_ctrl03`: `dphy_cfg_clk_en` b0, `dphy_pll_refclk_en` b1, `dpiclk_src_sel` [6:5], `dpiclk_en` b7,
/// `dpiclk_div_num` [15:8].
pub const PERI_CLK_CTRL03: usize = CLKRST + 0x03C;
pub const DPHY_CFG_CLK_EN: u32 = 1 << 0;
pub const DPHY_PLL_REFCLK_EN: u32 = 1 << 1;
pub const DPICLK_SRC_SHIFT: u32 = 5;
pub const DPICLK_SRC: u32 = 3 << DPICLK_SRC_SHIFT;
/// `MIPI_DSI_DPI_CLK_SRC_PLL_F240M`.
pub const DPICLK_SRC_PLL_F240M: u32 = 1;
pub const DPICLK_EN: u32 = 1 << 7;
pub const DPICLK_DIV_SHIFT: u32 = 8;
pub const DPICLK_DIV: u32 = 0xFF << DPICLK_DIV_SHIFT;
/// 240 MHz / (4 + 1) = 48 MHz, v2's `ST7703_DPI_CLOCK_MHZ`.
pub const DPICLK_DIV_48MHZ: u32 = 4;
/// `hp_rst_en0.rst_en_dsi_brg` bit 26.
pub const HP_RST_EN0: usize = CLKRST + 0x0C0;
pub const RST_EN_DSI_BRG: u32 = 1 << 26;

// ---- DSI host (DW MIPI DSI) -----------------------------------------------------------------------------------------
pub const HOST: usize = 0x500A_0000;
/// `version`, RO. The hw_ver1 header's reset value is "130*" (DW DSI 1.30a); the badge's rev 1.0 chip reads "141*"
/// (1.41a, stage 1 bench 2026-12-03) and its registers behave as the header describes. Both are known.
pub const VERSION: usize = HOST;
pub const VERSIONS_KNOWN: [u32; 2] = [0x3134_312A, 0x3133_302A];
/// `pwr_up.shutdownz` bit 0.
pub const PWR_UP: usize = HOST + 0x004;
/// `clkmgr_cfg`: `tx_esc_clk_division` [7:0], `to_clk_division` [15:8].
pub const CLKMGR_CFG: usize = HOST + 0x008;
/// `pckhdl_cfg`: `eotp_tx_en` b0, `bta_en` b2, `ecc_rx_en` b3, `crc_rx_en` b4, `eotp_tx_lp_en` b5.
pub const PCKHDL_CFG: usize = HOST + 0x02C;
pub const EOTP_TX_EN: u32 = 1 << 0;
pub const BTA_EN: u32 = 1 << 2;
pub const ECC_RX_EN: u32 = 1 << 3;
pub const CRC_RX_EN: u32 = 1 << 4;
pub const EOTP_TX_LP_EN: u32 = 1 << 5;
/// `gen_vcid.gen_vcid_rx` [1:0].
pub const GEN_VCID: usize = HOST + 0x030;
/// `mode_cfg.cmd_video_mode` bit 0: 1 = command mode.
pub const MODE_CFG: usize = HOST + 0x034;
/// `cmd_mode_cfg`: `ack_rqst_en` b1, every generic and DCS transfer in LP (bits 8-14, 16-19) and `max_rd_pkt_size`
/// b24 in LP, `tear_fx_en` 0 (`esp_lcd_new_panel_io_dbi`).
pub const CMD_MODE_CFG: usize = HOST + 0x068;
pub const CMD_MODE_LP_ACK: u32 = 0x010F_7F02;
/// `gen_hdr`: `(wc_msb << 16) | (wc_lsb << 8) | (vc << 6) | dt`.
pub const GEN_HDR: usize = HOST + 0x06C;
/// `gen_pld_data`: the payload FIFO, written for long packets, read for responses.
pub const GEN_PLD_DATA: usize = HOST + 0x070;
/// `cmd_pkt_status`.
pub const CMD_PKT_STATUS: usize = HOST + 0x074;
pub const GEN_CMD_EMPTY: u32 = 1 << 0;
pub const GEN_CMD_FULL: u32 = 1 << 1;
pub const GEN_PLD_W_EMPTY: u32 = 1 << 2;
pub const GEN_PLD_W_FULL: u32 = 1 << 3;
pub const GEN_PLD_R_EMPTY: u32 = 1 << 4;
pub const GEN_RD_CMD_BUSY: u32 = 1 << 6;
/// `to_cnt_cfg`: `lprx_to_cnt` [15:0], `hstx_to_cnt` [31:16]; then the hs_rd, lp_rd, hs_wr, lp_wr and bta timeout
/// counts, one word each at 0x07C..0x08C.
pub const TO_CNT_CFG: usize = HOST + 0x078;
pub const RD_WR_BTA_TO: [usize; 5] = [HOST + 0x07C, HOST + 0x080, HOST + 0x084, HOST + 0x088, HOST + 0x08C];
/// `lpclk_ctrl`: `phy_txrequestclkhs` b0, `auto_clklane_ctrl` b1.
pub const LPCLK_CTRL: usize = HOST + 0x094;
/// `phy_tmr_lpclk_cfg`: clock lane lp2hs [9:0], hs2lp [25:16].
pub const PHY_TMR_LPCLK_CFG: usize = HOST + 0x098;
/// `phy_tmr_cfg`: data lanes lp2hs [9:0], hs2lp [25:16].
pub const PHY_TMR_CFG: usize = HOST + 0x09C;
/// `int_st0`: ack_with_err_0..15 [15:0], D-PHY errors [20:16]. `int_st1`: to_hs_tx b0, to_lp_rx b1, ECC, CRC, packet
/// size, EoTp, dpi_pld_wr_err b7, gen_* FIFO errors b8-12, dpi_buff_pld_under b19. Read once per command and OR-ed
/// into a sticky log: whether they clear on read is not settled (the header says RO).
pub const INT_ST0: usize = HOST + 0x0BC;
pub const INT_ST1: usize = HOST + 0x0C0;
pub const TO_LP_RX: u32 = 1 << 1;
/// `phy_tmr_rd_cfg.max_rd_time` [14:0].
pub const PHY_TMR_RD_CFG: usize = HOST + 0x0F4;
/// `phy_rstz`: `phy_shutdownz` b0, `phy_rstz` b1, `phy_enableclk` b2, `phy_forcepll` b3.
pub const PHY_RSTZ: usize = HOST + 0x0A0;
pub const PHY_SHUTDOWNZ: u32 = 1 << 0;
pub const PHY_RSTZ_BIT: u32 = 1 << 1;
pub const PHY_ENABLECLK: u32 = 1 << 2;
pub const PHY_FORCEPLL: u32 = 1 << 3;
/// `phy_if_cfg.n_lanes` [1:0] = data lanes - 1, `phy_stop_wait_time` [15:8].
pub const PHY_IF_CFG: usize = HOST + 0x0A4;
pub const N_LANES: u32 = 3;
pub const STOP_WAIT: u32 = 0xFF << 8;
/// `phy_status`: `phy_lock` b0, clock lane stop b2, lane 0 stop b4, lane 1 stop b7
/// (`mipi_dsi_phy_ll_are_lanes_stopped` for two lanes).
pub const PHY_STATUS: usize = HOST + 0x0B0;
pub const PHY_LOCK: u32 = 1 << 0;
pub const PHY_STOPSTATE_2LANES: u32 = (1 << 2) | (1 << 4) | (1 << 7);
/// The PHY test interface: `tst_ctrl0` testclk b1, testclr b0; `tst_ctrl1` testen b16, testdin [7:0].
pub const PHY_TST_CTRL0: usize = HOST + 0x0B4;
pub const PHY_TST_CTRL1: usize = HOST + 0x0B8;
pub const TST_CLK: u32 = 1 << 1;
pub const TST_EN: u32 = 1 << 16;

// ---- DSI bridge ------------------------------------------------------------------------------------------------------
pub const BRIDGE: usize = 0x500A_0800;
/// `dma_req_cfg.dma_burst_len` [11:0], reset value 128: read before anything writes it, it proves the bridge's APB
/// clock and reset release.
pub const BRG_DMA_REQ_CFG: usize = BRIDGE + 0x008;
pub const BRG_BURST_LEN: u32 = 0xFFF;
pub const BRG_BURST_LEN_RESET: u32 = 128;

// ---- the panel reset ------------------------------------------------------------------------------------------------
/// GPIO17, active HIGH as v2 configures it (`reset_active_high`); low is the released level.
pub const PANEL_RESET_PIN: u32 = 17;
