//! The peripheral permission blocks (the P4's "APM", #622): HP_PERI_PMS, HP2LP_PERI_PMS and LP_PERI_PMS hold one allow
//! bit per peripheral, per HP core and per privilege (MM = machine, UM = user). Their reset value allows everything.
//! Lichen clears every UM bit of both cores at boot, so a U access to a peripheral is refused by the bus even where a
//! PMP entry would let it through: the PMP stays the first fence, this is the second.
//!
//! Register maps from the rev v1.0 headers (hw_ver1 `hp_peri_pms_reg.h`, `hp2lp_peri_pms_reg.h`, `lp_peri_pms_reg.h`,
//! `reg_base.h`), cross-checked against IDF's `apm_ll.h` indexing (core stride 0x20 / mode stride 0x10 / register
//! stride 4 in HP_PERI_PMS, core stride 8 / mode stride 4 in HP2LP) and the `apm_defs.h` slave masks (CPU_PERI 0xFCF,
//! HP_PERI1 0x1F_DFEF_FFFF, LP_PERI 0xFF_FFFF for rev < 3). A refused CPU access is a load or store access fault with
//! mtval = the address (IDF's TEE test panic handler relies on the same).
//!
//! The APM is a backstop, never the fence: a refusal is imprecise on the P4 (mepc lands on the instruction after the
//! access, bench #622), so the kernel's U views never grant MMIO at all and the PMP is what stops U first (review-622
//! A7). The LP core is its own bus master: its LP_PERI_PMS and LP2HP_PERI_PMS bits stay at reset (all allowed), so
//! the kernel never starts it with code it did not write (review-622 A12).
//!
//! What these blocks cannot fence (the bench rows report each): the cached aliases of memory (no UM bit: the PMP and
//! the MMU are the only fences there), the core-local CPU subsystem 0x2000_0000-0x3000_0000 (the hardware privilege
//! check and the PMP, #646), TCM, the LP ROM, and the HP blocks without an allow bit (DDRPHY, MEM_MON, AUDIO_ADDC).
//! REGDMA (REG1 bit 4, missing from the header) and LP_GPIO (the LP IO MUX bit) are gated; the bench shows both. DMA masters are not CPU accesses at all: see `dma.rs`.
use crate::mmio::{read32, write32};
use core::sync::atomic::{AtomicBool, Ordering};

pub const HP_PERI_PMS: usize = 0x500A_5000; // DR_REG_HPPERIPH0_BASE + 0xA5000
pub const LP2HP_PERI_PMS: usize = 0x500A_5800;
pub const DMA_PMS: usize = 0x500A_6000;
pub const LP_PERI_PMS: usize = 0x5012_E000; // DR_REG_LPPERIPH_BASE + 0xE000
pub const HP2LP_PERI_PMS: usize = 0x5012_E800;

/// The defined bits of HP_PERI_PMS UM REG0..3 (the reserved ones read 0): REG0 memory without the cache and the
/// CPU-subsystem blocks, REG1 HP_PERIPH0, REG2/REG3 HP_PERIPH1.
pub const HP_UM_MASK: [u32; 4] = [0x0000_0FCF, 0x1FFF_FFEF, 0xDFEF_FFFF, 0x0000_001F];
/// The UM words as the chip resets them (bench, #622): the defined bits plus REG1 bit 4, which the v1.0 header omits.
pub const HP_UM_RESET: [u32; 4] = [0x0000_0FCF, 0x1FFF_FFFF, 0xDFEF_FFFF, 0x0000_001F];
/// The defined bits of the HP2LP UM register (24 LP blocks).
pub const LP_UM_MASK: u32 = 0x00FF_FFFF;
/// PMS_PERI_REGION_PMS_REG: the HP cores' UM bits for LP_PERI_PMS regions 0 and 1 (core 0 [3:2], core 1 [7:6]). The
/// reset regions span the whole address space, so they are cleared too.
const LP_REGION_PMS: usize = LP_PERI_PMS + 0x1C;
pub const LP_REGION_UM_MASK: [u32; 2] = [0b11 << 2, 0b11 << 6];

/// HP_PERI_PMS UM register `k` (0..4) of HP core `core` (0 or 1).
pub const fn hp_um(core: usize, k: usize) -> usize {
    HP_PERI_PMS + 0x08 + core * 0x20 + 0x10 + k * 4
}
/// HP2LP_PERI_PMS UM register of HP core `core`.
pub const fn lp_um(core: usize) -> usize {
    HP2LP_PERI_PMS + 0x08 + core * 0x08 + 0x04
}
/// The machine-mode twin of `hp_um`, only read (the kernel keeps every MM bit).
pub const fn hp_mm(core: usize, k: usize) -> usize {
    HP_PERI_PMS + 0x08 + core * 0x20 + k * 4
}

/// What a lockdown left in the hardware, per core: the four HP UM words, the LP UM word, and the region word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UmState {
    pub hp: [u32; 4],
    pub lp: u32,
    pub region: u32,
}

impl UmState {
    /// Is every UM bit of `core` clear? The whole words count, reserved bits too: HP REG1 bit 4 is not in the v1.0
    /// header yet resets to 1 and is writable (bench, #622), so a bit the header does not name is not assumed dead.
    pub fn sealed(&self, core: usize) -> bool {
        self.hp == [0; 4] && self.lp == 0 && self.region & LP_REGION_UM_MASK[core & 1] == 0
    }
}

/// Read core `core`'s UM state.
pub fn um_state(core: usize) -> UmState {
    // SAFETY: PMS configuration registers of this chip; reads have no side effects.
    unsafe {
        UmState {
            hp: core::array::from_fn(|k| read32(hp_um(core, k))),
            lp: read32(lp_um(core)),
            region: read32(LP_REGION_PMS),
        }
    }
}

/// Clear every UM allow bit of HP core `core` (0 or 1), named or not, and read the result back. M-mode only; either
/// core may do it for both (the blocks are ordinary peripherals). MM bits stay as they are, so the kernel keeps its
/// access.
pub fn deny_user(core: usize) -> UmState {
    let core = core & 1;
    // SAFETY: PMS configuration registers of this chip; clearing UM bits only takes access away from U-mode, which
    // the kernel never needs (it runs in M-mode). The region word keeps its MM and LP-core bits.
    unsafe {
        for k in 0..4 {
            write32(hp_um(core, k), 0);
        }
        write32(lp_um(core), 0);
        write32(LP_REGION_PMS, read32(LP_REGION_PMS) & !LP_REGION_UM_MASK[core]);
    }
    um_state(core)
}

/// Bench control only (#622, feature probe-622): give core `core` every UM bit back except `gate` (all of them for None). Opening a single
/// bit is not enough for U to reach its block (bench: UART0's bit alone still faults), so a control row closes one
/// bit of an open set instead. SEALED is false from here until `reseal` (review-622 D2); only the probe's own U run
/// may enter U meanwhile (`u_entry_allowed`).
#[cfg(feature = "probe-622")]
pub fn allow_user_all_but(core: usize, gate: Option<Gate>) {
    let core = core & 1;
    SEALED.store(false, Ordering::Release);
    PROBE_OPEN.store(true, Ordering::Release);
    let mut hp = HP_UM_RESET;
    let mut lp = LP_UM_MASK;
    match gate {
        Some(Gate::Hp { reg, bit }) => hp[reg as usize & 3] &= !(1 << (bit & 31)),
        Some(Gate::Lp { bit }) => lp &= !(1 << (bit & 31)),
        _ => {}
    }
    // SAFETY: PMS configuration registers of this chip; this opens peripherals to U-mode on this core, and the
    // bring-up runs only its own U load stub before it seals again.
    unsafe {
        for (k, v) in hp.iter().enumerate() {
            write32(hp_um(core, k), *v);
        }
        write32(lp_um(core), lp);
        write32(LP_REGION_PMS, read32(LP_REGION_PMS) | LP_REGION_UM_MASK[core]);
    }
}

/// The boot policy (#622), without any bench reporting: both cores' UM bits sealed (and the MM bits still all set,
/// so the kernel keeps its access), and no pad routed to or from CORE_GPIO. Every boot path calls it before the
/// first U entry and refuses to run U code unless `ok()`.
#[derive(Clone, Copy, Debug)]
pub struct Lockdown {
    pub before: [UmState; 2],
    pub after: [UmState; 2],
    pub mm: [[u32; 4]; 2],
    pub routes: crate::gpio::CoreGpioRoutes,
}
impl Lockdown {
    pub fn sealed(&self, core: usize) -> bool {
        self.after[core & 1].sealed(core) && self.mm[core & 1].iter().zip(HP_UM_MASK).all(|(v, m)| v & m == m)
    }
    pub fn ok(&self) -> bool {
        self.sealed(0) && self.sealed(1) && self.routes.none()
    }
}
pub fn lockdown() -> Lockdown {
    let before = [um_state(0), um_state(1)];
    let after = [deny_user(0), deny_user(1)];
    // SAFETY: PMS configuration registers of this chip; reads have no side effects.
    let mm = core::array::from_fn(|c| core::array::from_fn(|k| unsafe { read32(hp_mm(c, k)) }));
    let l = Lockdown { before, after, mm, routes: crate::gpio::scan_core_gpio() };
    SEALED.store(l.ok(), Ordering::Release);
    l
}

/// Set by `lockdown` when it held (review-622 A8): every U entry refuses while it is false, whatever the call order.
static SEALED: AtomicBool = AtomicBool::new(false);
pub fn sealed_at_boot() -> bool {
    SEALED.load(Ordering::Acquire)
}

/// May code enter U now? Only when sealed, or (probe-622 builds) inside a control row's deliberate opening.
pub fn u_entry_allowed() -> bool {
    #[cfg(feature = "probe-622")]
    if PROBE_OPEN.load(Ordering::Acquire) {
        return true;
    }
    sealed_at_boot()
}

/// Set by `allow_user_all_but`, cleared by `reseal`: the one window in which U runs with UM bits open on purpose.
#[cfg(feature = "probe-622")]
static PROBE_OPEN: AtomicBool = AtomicBool::new(false);

/// End a control row's opening: clear core `core`'s UM bits again; SEALED comes back only if both cores read back
/// sealed (review-622 D2). False means the kernel must not run U again.
#[cfg(feature = "probe-622")]
pub fn reseal(core: usize) -> bool {
    let ok = deny_user(core).sealed(core) && um_state(core ^ 1).sealed(core ^ 1);
    PROBE_OPEN.store(false, Ordering::Release);
    SEALED.store(ok, Ordering::Release);
    ok
}

/// The clocks of the blocks that read as an imprecise bus error with the ROM's clock state (bench #622): the probe
/// turns each block's bus clock (SOC_CLK_CTRL1 +0x18 / CTRL2 +0x1C) and, where it has one, its function clock (the
/// PERI_CLK_CTRLxx word, default source) on around its rows so a refusal there is the APM's, then restores both words
/// (review-622 A2). Bits from hw_ver1 `hp_sys_clkrst_reg.h`; a (0, 0) pair is unused.
#[cfg(feature = "probe-622")]
pub const PROBE_CLOCKS: [(&str, [(usize, u32); 2]); 14] = {
    const B: usize = 0x500E_6000;
    const C1: usize = B + 0x18;
    const C2: usize = B + 0x1C;
    [
        ("gdma", [(C1, 1 << 5), (0, 0)]),
        ("csi", [(C1, 1 << 11 | 1 << 10), (0, 0)]),
        ("dsi", [(C1, 1 << 12), (0, 0)]),
        ("emac", [(C1, 1 << 13), (0, 0)]),
        ("h264", [(C1, 1 << 31), (B + 0xAC, 1 << 19)]),
        ("h264-dma2d", [(C1, 1 << 31), (B + 0xAC, 1 << 19)]),
        ("isp", [(B + 0xA8, 1 << 25), (0, 0)]),
        ("i3c-mst", [(C2, 1 << 17), (B + 0x8C, 1 << 18)]),
        ("i3c-slv", [(C2, 1 << 18), (0, 0)]),
        ("twai0", [(C2, 1 << 24), (B + 0x7C, 1 << 25)]),
        ("twai1", [(C2, 1 << 25), (B + 0x7C, 1 << 27)]),
        ("twai2", [(C2, 1 << 26), (B + 0x7C, 1 << 29)]),
        ("mcpwm0", [(C2, 1 << 27), (B + 0x94, 1 << 2)]),
        ("mcpwm1", [(C2, 1 << 28), (B + 0x94, 1 << 13)]),
    ]
};

/// Run `f` with the clocks of window `name` on (if `PROBE_CLOCKS` has them), then put the words back.
#[cfg(feature = "probe-622")]
pub fn with_bus_clock<R>(name: &str, f: impl FnOnce() -> R) -> R {
    let Some(&(_, pairs)) = PROBE_CLOCKS.iter().find(|c| c.0 == name) else {
        return f();
    };
    // SAFETY (all three blocks): HP_SYS_CLKRST clock-gate words; turning a clock on for an idle block has no other
    // effect, and the old words are written back (in reverse) before returning.
    let old = pairs.map(|(reg, _)| (reg != 0).then(|| unsafe { read32(reg) }));
    for (&(reg, bits), o) in pairs.iter().zip(old) {
        if let Some(o) = o {
            unsafe { write32(reg, o | bits) };
        }
    }
    let r = f();
    for (&(reg, _), o) in pairs.iter().zip(old).rev() {
        if let Some(o) = o {
            unsafe { write32(reg, o) };
        }
    }
    r
}

/// Which allow bit fences a window: HP_PERI_PMS UM register `reg` bit `bit`, HP2LP bit `bit`, or none at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Hp { reg: u8, bit: u8 },
    Lp { bit: u8 },
    None,
}

/// One address window and the bit that fences it for U.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub name: &'static str,
    pub base: usize,
    pub len: usize,
    pub gate: Gate,
}

const fn w(name: &'static str, base: usize, len: usize, gate: Gate) -> Window {
    Window { name, base, len, gate }
}
const fn hp(reg: u8, bit: u8) -> Gate {
    Gate::Hp { reg, bit }
}
const fn lp(bit: u8) -> Gate {
    Gate::Lp { bit }
}
const K4: usize = 0x1000;

/// The memory a core reaches without the cache (UM REG0 bits 0-3): the uncached aliases at +0x4000_0000
/// (SOC_NON_CACHEABLE_OFFSET_*), in the order the bench probes them (L2MEM and ROM first, they are always up).
pub const MEMORY: [Window; 4] = [
    w("l2mem-nc", 0x8FF0_0000, 0xC_0000, hp(0, 2)),
    w("l2rom-nc", 0x8FC0_0000, 0x2_0000, hp(0, 3)),
    w("psram-nc", 0x8800_0000, 0x400_0000, hp(0, 0)),
    w("flash-nc", 0x8000_0000, 0x400_0000, hp(0, 1)),
];

/// Every register window from 0x3FF0_0000 and 0x5000_0000 up, sorted, with its gate. Gaps between windows hold
/// nothing (reg_base.h names no block there).
pub const MMIO: [Window; 87] = [
    w("trace0", 0x3FF0_4000, K4, hp(0, 6)),
    w("trace1", 0x3FF0_5000, K4, hp(0, 7)),
    w("cpu-bus-mon", 0x3FF0_6000, K4, hp(0, 8)),
    w("l2mem-mon", 0x3FF0_E000, K4, hp(0, 9)),
    w("tcm-mon", 0x3FF0_F000, K4, hp(0, 10)),
    w("cache", 0x3FF1_0000, 16 * K4, hp(0, 11)),
    w("usb-otg20", 0x5000_0000, 0x4_0000, hp(1, 0)),
    w("usb-otg11", 0x5004_0000, 0x4_0000, hp(1, 1)),
    w("usb-wrap", 0x5008_0000, K4, hp(1, 2)),
    w("gdma", 0x5008_1000, K4, hp(1, 3)),
    // REG1 bit 4 is not in the v1.0 header; it resets to 1 and the bench control row shows it gates REGDMA (#622).
    w("regdma", 0x5008_2000, K4, hp(1, 4)),
    w("sdmmc", 0x5008_3000, K4, hp(1, 5)),
    w("h264", 0x5008_4000, K4, hp(1, 21)),
    w("ahb-dma", 0x5008_5000, K4, hp(1, 6)),
    w("jpeg", 0x5008_6000, K4, hp(1, 7)),
    w("ppa", 0x5008_7000, K4, hp(1, 8)),
    w("dma2d", 0x5008_8000, K4, hp(1, 9)),
    w("key-mgr", 0x5008_9000, K4, hp(1, 10)),
    w("axi-dma", 0x5008_A000, K4, hp(1, 11)),
    w("flash-mspi", 0x5008_C000, 2 * K4, hp(1, 12)),
    w("psram-mspi", 0x5008_E000, 2 * K4, hp(1, 13)),
    w("crypto", 0x5009_0000, 7 * K4, hp(1, 14)),
    w("emac", 0x5009_8000, 4 * K4, hp(1, 15)),
    w("usb-phy", 0x5009_C000, K4, hp(1, 16)),
    w("ddrphy", 0x5009_D000, K4, Gate::None),
    w("pvt", 0x5009_E000, K4, hp(1, 17)),
    w("csi", 0x5009_F000, K4, hp(1, 18)),
    w("dsi", 0x500A_0000, K4, hp(1, 19)),
    w("isp", 0x500A_1000, K4, hp(1, 20)),
    w("rmt", 0x500A_2000, K4, hp(1, 22)),
    w("bitscrambler", 0x500A_3000, K4, hp(1, 23)),
    w("axi-icm", 0x500A_4000, K4, hp(1, 24)),
    w("hp-peri-pms", 0x500A_5000, 0x800, hp(1, 25)),
    w("lp2hp-pms", 0x500A_5800, 0x800, hp(1, 26)),
    w("dma-pms", 0x500A_6000, K4, hp(1, 27)),
    w("h264-dma2d", 0x500A_7000, K4, hp(1, 28)),
    w("mcpwm0", 0x500C_0000, K4, hp(2, 0)),
    w("mcpwm1", 0x500C_1000, K4, hp(2, 1)),
    w("timg0", 0x500C_2000, K4, hp(2, 2)),
    w("timg1", 0x500C_3000, K4, hp(2, 3)),
    w("i2c0", 0x500C_4000, K4, hp(2, 4)),
    w("i2c1", 0x500C_5000, K4, hp(2, 5)),
    w("i2s0", 0x500C_6000, K4, hp(2, 6)),
    w("i2s1", 0x500C_7000, K4, hp(2, 7)),
    w("i2s2", 0x500C_8000, K4, hp(2, 8)),
    w("pcnt", 0x500C_9000, K4, hp(2, 9)),
    w("uart0", 0x500C_A000, K4, hp(2, 10)),
    w("uart1", 0x500C_B000, K4, hp(2, 11)),
    w("uart2", 0x500C_C000, K4, hp(2, 12)),
    w("uart3", 0x500C_D000, K4, hp(2, 13)),
    w("uart4", 0x500C_E000, K4, hp(2, 14)),
    w("parlio", 0x500C_F000, K4, hp(2, 15)),
    w("spi2", 0x500D_0000, K4, hp(2, 16)),
    w("spi3", 0x500D_1000, K4, hp(2, 17)),
    w("usb-jtag", 0x500D_2000, K4, hp(2, 18)),
    w("ledc", 0x500D_3000, K4, hp(2, 19)),
    w("etm", 0x500D_5000, K4, hp(2, 21)),
    w("intmtx", 0x500D_6000, K4, hp(2, 22)),
    w("twai0", 0x500D_7000, K4, hp(2, 23)),
    w("twai1", 0x500D_8000, K4, hp(2, 24)),
    w("twai2", 0x500D_9000, K4, hp(2, 25)),
    w("i3c-mst", 0x500D_A000, K4, hp(2, 26)),
    w("i3c-slv", 0x500D_B000, K4, hp(2, 27)),
    w("lcdcam", 0x500D_C000, K4, hp(2, 28)),
    w("adc", 0x500D_E000, K4, hp(2, 30)),
    w("uhci", 0x500D_F000, K4, hp(2, 31)),
    w("gpio", 0x500E_0000, K4, hp(3, 0)),
    w("iomux", 0x500E_1000, K4, hp(3, 1)),
    w("systimer", 0x500E_2000, K4, hp(3, 2)),
    w("mem-mon", 0x500E_3000, K4, Gate::None),
    w("audio-addc", 0x500E_4000, K4, Gate::None),
    w("hp-sys", 0x500E_5000, K4, hp(3, 3)),
    w("hp-clkrst", 0x500E_6000, K4, hp(3, 4)),
    w("lp-rom", 0x5010_0000, 4 * K4, Gate::None),
    // The MIPI CSI and DSI bridge FIFOs (MIPI_CSI_BRG_MEM_BASE / MIPI_DSI_BRG_MEM_BASE, hw_ver1 reg_base.h; #684): the
    // scan-out DMA writes the DSI one. No UM bit is known for them, so only the PMP fences U (rows u.deny.*brg-*).
    w("csi-brg-mem", 0x5010_4000, K4, Gate::None),
    w("dsi-brg-mem", 0x5010_5000, K4, Gate::None),
    w("lp-sram", 0x5010_8000, 8 * K4, lp(23)),
    w("lp-sys", 0x5011_0000, K4, lp(0)),
    w("lp-clkrst", 0x5011_1000, K4, lp(1)),
    w("lp-timer", 0x5011_2000, K4, lp(2)),
    w("lp-ana", 0x5011_3000, K4, lp(3)),
    w("lp-huk", 0x5011_4000, K4, lp(22)),
    w("pmu", 0x5011_5000, K4, lp(4)),
    w("lp-wdt", 0x5011_6000, K4, lp(5)),
    w("lp-mailbox", 0x5011_8000, K4, lp(6)),
    w("rtc", 0x5011_9000, K4, lp(7)),
    w("lp-peri", 0x5012_0000, K4, lp(8)),
];

/// The LP_PERIPH blocks past `MMIO` (split only to keep each table readable).
pub const MMIO_LP: [Window; 14] = [
    w("lp-uart", 0x5012_1000, K4, lp(9)),
    w("lp-i2c", 0x5012_2000, K4, lp(10)),
    w("lp-spi", 0x5012_3000, K4, lp(11)),
    w("lp-i2c-mst", 0x5012_4000, K4, lp(12)),
    w("lp-i2s", 0x5012_5000, K4, lp(13)),
    w("lp-adc", 0x5012_7000, K4, lp(14)),
    w("lp-touch", 0x5012_8000, K4, lp(15)),
    // No bit of its own: the LP IO MUX bit gates it too (bench control row, #622).
    w("lp-gpio", 0x5012_A000, K4, lp(16)),
    w("lp-iomux", 0x5012_B000, K4, lp(16)),
    w("lp-intr", 0x5012_C000, K4, lp(17)),
    w("efuse", 0x5012_D000, K4, lp(18)),
    w("lp-peri-pms", 0x5012_E000, 0x800, lp(19)),
    w("hp2lp-pms", 0x5012_E800, 0x800, lp(20)),
    w("lp-tsens", 0x5012_F000, K4, lp(21)),
];

/// All register windows, in address order.
pub fn mmio() -> impl Iterator<Item = &'static Window> {
    MMIO.iter().chain(MMIO_LP.iter())
}

/// The window holding `a`, if any.
pub fn window_of(a: usize) -> Option<&'static Window> {
    mmio().chain(MEMORY.iter()).find(|w| (w.base..w.base + w.len).contains(&a))
}

/// The address ranges the sweep covers, one U load per 4 KB page: the CPU-subsystem registers and every HP and LP
/// peripheral (`SOC_PERIPHERAL_LOW` .. `SOC_LP_PERIPH_HIGH`, LP ROM and LP SRAM included).
pub const SWEEP: [(usize, usize); 2] = [(0x3FF0_0000, 0x3FF2_0000), (0x5000_0000, 0x5013_0000)];

/// How a page of the sweep must end for U: a window with a gate must fault; a page with no gate, or no window at
/// all, is reported but not judged (only the PMP fences it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    Fault,
    Unfenced,
    Hole,
}
pub fn expect(a: usize) -> Expect {
    match window_of(a) {
        Some(w) if w.gate != Gate::None => Expect::Fault,
        Some(_) => Expect::Unfenced,
        None => Expect::Hole,
    }
}

/// Is bit `bit` of UM register `reg` one the chip implements (resets to 1)? (`reg` 4 = the HP2LP word.)
pub const fn bit_defined(reg: u8, bit: u8) -> bool {
    let mask = if reg < 4 { HP_UM_RESET[reg as usize] } else { LP_UM_MASK };
    bit < 32 && mask & (1 << bit) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> impl Iterator<Item = &'static Window> {
        mmio().chain(MEMORY.iter())
    }

    #[test]
    fn register_addresses_match_the_v1_headers() {
        assert_eq!(hp_mm(0, 0), 0x500A_5008); // PMS_CORE0_MM_HP_PERI_PMS_REG0_REG
        assert_eq!(hp_um(0, 0), 0x500A_5018); // PMS_CORE0_UM_HP_PERI_PMS_REG0_REG
        assert_eq!(hp_um(0, 3), 0x500A_5024);
        assert_eq!(hp_mm(1, 0), 0x500A_5028);
        assert_eq!(hp_um(1, 0), 0x500A_5038);
        assert_eq!(hp_um(1, 3), 0x500A_5044); // PMS_CORE1_UM_HP_PERI_PMS_REG3_REG
        assert_eq!(lp_um(0), 0x5012_E80C); // PMS_HP_CORE0_UM_PMS_REG0_REG
        assert_eq!(lp_um(1), 0x5012_E814); // PMS_HP_CORE1_UM_PMS_REG0_REG
        assert_eq!(LP_REGION_PMS, 0x5012_E01C);
    }

    #[test]
    fn masks_match_the_apm_defs_slave_masks() {
        assert_eq!(HP_UM_MASK[0], 0x0FCF); // APM_SLAVE_CPU_PERI_ALL_MASK
        let peri1 = HP_UM_MASK[2] as u64 | (HP_UM_MASK[3] as u64) << 32;
        assert_eq!(peri1, 0x1F_DFEF_FFFF); // APM_SLAVE_HP_PERI1_ALL_MASK
        assert_eq!(HP_UM_MASK[1], 0x3FFF_FFEF & 0x1FFF_FFEF); // HP_PERI0 without the rev-3 bit 29
        assert_eq!(LP_UM_MASK, 0x00FF_FFFF); // APM_SLAVE_LP_PERI_ALL_MASK, rev < 3
        for (r, m) in HP_UM_RESET.iter().zip(HP_UM_MASK) {
            assert_eq!(r & m, m);
        }
        assert_eq!(HP_UM_RESET[1] ^ HP_UM_MASK[1], 1 << 4); // only REG1 bit 4 (REGDMA) is beyond the header
    }

    #[test]
    fn windows_are_sorted_and_disjoint() {
        let v: [&Window; 105] = {
            let mut it = all();
            core::array::from_fn(|_| it.next().unwrap())
        };
        assert!(all().nth(105).is_none());
        let mut mm: [&Window; 101] = core::array::from_fn(|i| v[i]);
        mm.sort_by_key(|w| w.base);
        for p in mm.windows(2) {
            assert!(p[0].base + p[0].len <= p[1].base, "{} overlaps {}", p[0].name, p[1].name);
        }
        for w in mmio() {
            assert!(w.len != 0 && w.base & 0x7FF == 0, "{}", w.name);
        }
        // mmio() itself is in address order.
        let b: [usize; 101] = core::array::from_fn(|i| v[i].base);
        assert!(b.windows(2).all(|p| p[0] < p[1]));
    }

    #[test]
    fn every_gate_is_a_defined_bit_and_every_defined_bit_gates_a_window() {
        for w in all() {
            match w.gate {
                Gate::Hp { reg, bit } => assert!(bit_defined(reg, bit), "{}", w.name),
                Gate::Lp { bit } => assert!(bit_defined(4, bit), "{}", w.name),
                Gate::None => {}
            }
        }
        for reg in 0..5u8 {
            for bit in 0..32u8 {
                if !bit_defined(reg, bit) {
                    continue;
                }
                let used = all().any(|w| match w.gate {
                    Gate::Hp { reg: r, bit: b } => r == reg && b == bit,
                    Gate::Lp { bit: b } => reg == 4 && b == bit,
                    Gate::None => false,
                });
                assert!(used, "UM register {reg} bit {bit} gates no window");
            }
        }
    }

    #[test]
    fn sealed_needs_every_um_bit_clear_named_or_not() {
        let clear = UmState { hp: [0; 4], lp: 0, region: 0x3F3 };
        assert!(clear.sealed(0) && !clear.sealed(1)); // region bits 7:6 belong to core 1
                                                      // HP REG1 bit 4: not in the v1.0 header, reads back 1 after a masked clear on the badge.
        assert!(!UmState { hp: [0, 1 << 4, 0, 0], lp: 0, region: 0 }.sealed(0));
        assert!(!UmState { hp: [0; 4], lp: 1 << 24, region: 0 }.sealed(1));
        assert!(UmState { hp: [0; 4], lp: 0, region: 0x333 }.sealed(1));
        for (k, m) in HP_UM_MASK.iter().enumerate() {
            let mut s = UmState { hp: [0; 4], lp: 0, region: 0 };
            s.hp[k] = m & m.wrapping_neg();
            assert!(!s.sealed(0));
        }
    }

    #[test]
    fn lockdown_needs_both_cores_sealed_mm_kept_and_no_core_gpio_route() {
        let z = UmState { hp: [0; 4], lp: 0, region: 0x333 };
        let routes = crate::gpio::CoreGpioRoutes { out_pads: 0, in_sigs: 0 };
        let good = Lockdown { before: [z; 2], after: [z; 2], mm: [HP_UM_MASK; 2], routes };
        assert!(good.ok());
        let mut l = good;
        l.after[1].lp = 1;
        assert!(!l.ok() && l.sealed(0) && !l.sealed(1));
        let mut l = good;
        l.mm[0][2] &= !(1 << 10); // the kernel lost UART0
        assert!(!l.ok() && !l.sealed(0));
        let mut l = good;
        l.routes.out_pads = 1 << 7;
        assert!(!l.ok() && l.sealed(0) && l.sealed(1));
    }

    #[test]
    fn sweep_classification() {
        assert_eq!(expect(0x500C_A01C), Expect::Fault); // uart0
        assert_eq!(expect(0x5008_2000), Expect::Fault); // regdma, REG1 bit 4
        assert_eq!(expect(0x500E_3000), Expect::Unfenced); // mem-mon
        assert_eq!(expect(0x5008_B000), Expect::Hole);
        // #684: the bridge FIFOs are windows now, reported as unfenced by the APM (the PMP is their fence).
        assert_eq!(window_of(0x5010_5000).map(|w| w.name), Some("dsi-brg-mem"));
        assert_eq!(expect(0x5010_5000), Expect::Unfenced);
        assert_eq!(expect(0x5010_4FFC), Expect::Unfenced);
        assert_eq!(expect(0x5010_6000), Expect::Hole);
        assert_eq!(expect(0x3FF0_0000), Expect::Hole); // an ICM address hole: M faults there too
        assert_eq!(expect(0x3FF1_F000), Expect::Fault); // cache
        assert_eq!(expect(0x5012_EFFC), Expect::Fault); // hp2lp-pms
        assert_eq!(expect(0x5010_8000), Expect::Fault); // lp-sram
        assert_eq!(expect(0x8FF7_0000), Expect::Fault); // l2mem-nc
        assert_eq!(window_of(0x5009_6FFC).map(|w| w.name), Some("crypto"));
        assert_eq!(window_of(0x5009_7000).map(|w| w.name), None);
        for (lo, hi) in SWEEP {
            assert!(lo < hi && lo & 0xFFF == 0 && hi & 0xFFF == 0);
        }
    }
}
