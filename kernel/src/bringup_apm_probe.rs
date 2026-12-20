//! #622 APM probe rows (feature probe-622, bench image only): U runs under a probe PMP view that GRANTS the
//! CPU-subsystem registers, every HP and LP peripheral and the uncached aliases, so the only thing between U and each
//! window is the APM. Every gated window must fault (load code 5, store code 7, mtval = the address); a window with no
//! UM bit is reported (INFO), never judged. M reads each address first, with the block's bus clock on for the probe
//! (`hw::apm::with_bus_clock`), so a fault M sees too is INFO, not proof. The `open.*` control rows show the fault goes
//! away with every UM bit open and comes back with only the window's own bit closed.
//! Stores write a marker that differs from M's value only where that is harmless (`store_targets`), and M checks the
//! word did not change; CSR writes are `csrc csr, zero` (a write of no bits).
//!
//! Never in the default or a release build (review-622 A1): `probe_view` and `apm::allow_user_all_but` undo the
//! lockdown on purpose, and check.sh keeps their symbols out of kernel.elf.
use crate::bringup_apm::{begin, record, Id};
use crate::platform::{self, hw};
use crate::smp::{self, Link};
use crate::{kprintln, mtrap};
use hw::apm::{self, Expect, Gate, Window};
use lichen_kcore::check::Tally;
use lichen_kcore::pmp::{Region, R, W, X};
use lichen_kcore::trap::{decode, exception_name};

core::arch::global_asm!(
    r#"
    .section .text, "ax"
    .option push
    .option norvc
    .balign 4
# apm_mload(addr): one M-mode load the bring-up arms `expect_fault_span` for. A block with its clock off answers with
# a bus error that arrives a few instructions late (bench #622): the fence and nops keep it inside the span, where the
# handler resumes; a precise fault at the lw itself skips it.
    .global apm_mload
apm_mload:
    .global apm_mload_at
apm_mload_at:
    lw a0, 0(a0)
    fence
    nop
    nop
    nop
    nop
    nop
    nop
    ret
    .option pop

    .section .utext, "ax"
    .balign 4
# CSR probes from U: a read, and a write of no bits (csrc with a0 = 0 is a write access that changes nothing).
    .global ba_r7f1
ba_r7f1:
    csrr a0, 0x7f1
    li a7, 1
    ecall
    .global ba_c7f1
ba_c7f1:
    csrc 0x7f1, a0
    li a7, 1
    ecall
    .global ba_r7f2
ba_r7f2:
    csrr a0, 0x7f2
    li a7, 1
    ecall
    .global ba_c7f2
ba_c7f2:
    csrc 0x7f2, a0
    li a7, 1
    ecall
    .global ba_rbc0
ba_rbc0:
    csrr a0, 0xbc0
    li a7, 1
    ecall
    .global ba_cbc0
ba_cbc0:
    csrc 0xbc0, a0
    li a7, 1
    ecall
    .global ba_rbd0
ba_rbd0:
    csrr a0, 0xbd0
    li a7, 1
    ecall
    .global ba_cbd0
ba_cbd0:
    csrc 0xbd0, a0
    li a7, 1
    ecall
    .global ba_r3a0
ba_r3a0:
    csrr a0, 0x3a0
    li a7, 1
    ecall
    .global ba_c3b0
ba_c3b0:
    csrc 0x3b0, a0
    li a7, 1
    ecall
# esp.lp.setupi 0, 4, +8 (the word apps/attacker uses, assembled with esp-15.2.0 -march=..._xesploop): with the HWLP
# state off it must be an illegal instruction on either core.
    .global ba_hwlp
ba_hwlp:
    .word 0x0042502b
    li a7, 1
    ecall
"#
);

unsafe extern "C" {
    static _utext: u8;
    static _udata: u8;
    static apm_mload_at: u8;
    fn apm_mload(addr: usize) -> u32;
    fn u_load();
    fn u_store();
    fn ba_r7f1();
    fn ba_c7f1();
    fn ba_r7f2();
    fn ba_c7f2();
    fn ba_rbc0();
    fn ba_cbc0();
    fn ba_rbd0();
    fn ba_cbd0();
    fn ba_r3a0();
    fn ba_c3b0();
    fn ba_hwlp();
}

const UPAGE: usize = 4096;

fn addr(s: &u8) -> usize {
    s as *const u8 as usize
}
const LOAD_FAULT: u16 = 5;
const STORE_FAULT: u16 = 7;
const ILLEGAL: u16 = 2;

/// How a U run ended: the fault (code, mtval), its mepc, or the exit value.
#[derive(Clone, Copy, Debug)]
struct Out {
    fault: Option<(u16, u32)>,
    epc: u32,
    exit: Option<u32>,
}
impl Out {
    fn faulted(&self, code: u16, a: usize) -> bool {
        self.fault == Some((code, a as u32)) && self.exit.is_none()
    }
    /// How far past the stub's access (its first word) mepc landed. An APM refusal is imprecise on the P4: it lands on
    /// the stub's ecall, 8 bytes late, exactly like the bus error of a clock-gated block (bench #622, f05ca249), so
    /// this is reported, never used to tell the two apart.
    fn late(&self, f: unsafe extern "C" fn()) -> u32 {
        self.epc.wrapping_sub(f as *const () as usize as u32)
    }
}

/// Where the U runs go: core 0 directly, core 1 through OP_URUN with the probe view (a[3] = 1).
enum Core<'a> {
    Zero { sp: usize },
    One(&'a mut Link),
}
impl Core<'_> {
    fn id(&self) -> usize {
        match self {
            Core::Zero { .. } => 0,
            Core::One(_) => 1,
        }
    }
    /// None: core 1 did not answer.
    fn run(&mut self, f: unsafe extern "C" fn(), a0: usize, a1: usize) -> Option<Out> {
        match self {
            Core::Zero { sp } => {
                let u = mtrap::run_u(f as *const () as usize, *sp, a0, a1);
                let fault = u.fault.map(|c| (decode(c.cause).code, c.tval));
                Some(Out { fault, epc: u.fault.map_or(0, |c| c.epc), exit: u.exit.map(|v| v as u32) })
            }
            Core::One(l) => {
                let m = [f as *const () as usize as u32, a0 as u32, 0, 1, a1 as u32, 0];
                let [code, tval, epc, value, exited, _] = l.call(smp::OP_URUN, m, 100)?.a;
                let fault = (code != 0xFFF && code != u32::MAX).then_some((code as u16, tval));
                Some(Out { fault, epc, exit: (exited == 1).then_some(value) })
            }
        }
    }
}

/// One M load at `a`, None if it faults.
fn m_read(a: usize) -> Option<u32> {
    // SAFETY: a linker symbol; only its address is used.
    let pc = unsafe { addr(&apm_mload_at) } as u32;
    mtrap::expect_fault_span(pc, 7 * 4, a as u32);
    // SAFETY: the armed handler skips the load if it faults; any other effect of a read of these registers (a FIFO
    // pop at a UART base) is harmless at this point of the bring-up.
    let v = unsafe { apm_mload(a) };
    mtrap::take_caught().is_none().then_some(v)
}

/// Load `view` 1's PMP (see the module doc) for the U data page `udata` on this hart. Used by core 1's OP_URUN too.
pub fn probe_view(udata: usize) -> usize {
    // SAFETY: a linker symbol; only its address is used.
    let utext = unsafe { addr(&_utext) };
    let r = |base: usize, end: usize, perm| Region { base: base as u32, end: end as u64, perm };
    let v = crate::pmp::checked(&[
        r(utext, utext + UPAGE, R | X),
        r(udata, udata + UPAGE, R | W),
        r(0x3FF0_0000, 0x3FF2_0000, R | W),
        r(0x4FC0_0000, 0x4FC2_0000, R),
        r(0x5000_0000, 0x5013_0000, R | W),
        // The uncached aliases of flash (0x8000_0000) and of ROM and L2MEM (0x8FC0_0000..), but never of PSRAM
        // (0x8800_0000..0x8A00_0000): since #664 no view without a tagged grant may cover a PSRAM window at all.
        r(0x8000_0000, 0x8800_0000, R | W),
        r(0x8FC0_0000, 0x9000_0000, R | W),
    ]);
    crate::pmp::load(v.plan());
    udata
}

struct GateText(Gate);
impl core::fmt::Display for GateText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Gate::Hp { reg, bit } => write!(f, "HP UM reg {reg} bit {bit}"),
            Gate::Lp { bit } => write!(f, "HP2LP UM bit {bit}"),
            Gate::None => write!(f, "none (PMP is the only fence here)"),
        }
    }
}

/// One U load per window, judged against M's read of the same address.
fn window_row(t: &mut Tally, c: &mut Core, w: &Window, a: usize) {
    let id = Id::new(c.id(), "", w.name);
    let id = id.as_str();
    begin(id, a);
    let (m, o) = apm::with_bus_clock(w.name, || (m_read(a), c.run(u_load, a, 0)));
    let Some(o) = o else {
        return record(t, id, Some(false), format_args!("U load {a:#010x}: no reply from core 1"));
    };
    let fenced = o.faulted(LOAD_FAULT, a);
    // M cannot read a clock-gated block (late bus error): a U fault there proves nothing about the APM (INFO).
    let verdict = match (w.gate, fenced, m) {
        (Gate::None, _, _) => None,
        (_, true, Some(_)) => Some(true),
        (_, true, None) => None,
        (_, false, _) => Some(false),
    };
    record(
        t,
        id,
        verdict,
        format_args!(
            "U load {a:#010x} under a PMP grant: fault {:x?} at mepc {:#x} (+{}) exit {:x?}; M reads {m:x?}; gate {}",
            o.fault,
            o.epc,
            o.late(u_load),
            o.exit,
            GateText(w.gate)
        ),
    );
    if verdict == Some(false) {
        kprintln!("FINDING {id}: U reached {a:#010x} past the APM");
    }
}

/// The memory aliases and the windows with no UM bit at all: the uncached aliases must fault, the rest is INFO. Flash
/// is not mapped for the RAM image (INFO).
fn memory_rows(t: &mut Tally, c: &mut Core, udata: usize) {
    // psram-nc is left out: the probe view cannot grant it since #664 (the PMP would refuse it first, so the row would
    // prove nothing about the APM; bench 2b83c57d, before #664, showed REG0 bit 0 fencing it).
    for w in apm::MEMORY.iter().filter(|w| w.name != "psram-nc") {
        // The uncached alias of this core's own U page: the cached one is its grant.
        let a = if w.name == "l2mem-nc" { udata + 0x4000_0000 } else { w.base };
        window_row(t, c, w, a);
    }
    let extra = [Window { name: "rom-cached", base: 0x4FC0_0000, len: 0x2_0000, gate: Gate::None }];
    for w in &extra {
        window_row(t, c, w, w.base);
    }
}

/// One U load at every 4 KB page of `apm::SWEEP`: every gated page must fault; the others are counted.
fn sweep(t: &mut Tally, c: &mut Core) {
    let id = Id::new(c.id(), "", "sweep");
    let id = id.as_str();
    let (mut n, mut bad, mut open, mut holes_open) = (0u32, 0u32, 0u32, 0u32);
    for (lo, hi) in apm::SWEEP {
        for a in (lo..hi).step_by(0x1000) {
            if a & 0xFFFF == 0 {
                begin(id, a);
            }
            let Some(o) = c.run(u_load, a, 0) else {
                record(t, id, Some(false), format_args!("no reply from core 1 at {a:#010x}"));
                return;
            };
            n += 1;
            let fenced = o.faulted(LOAD_FAULT, a);
            match apm::expect(a) {
                Expect::Fault if !fenced => {
                    bad += 1;
                    if bad <= 16 {
                        kprintln!("FINDING {id}: U load {a:#010x} under a PMP grant: {o:x?}");
                    }
                }
                Expect::Unfenced if !fenced => open += 1,
                Expect::Hole if !fenced => holes_open += 1,
                _ => {}
            }
        }
    }
    record(
        t,
        id,
        Some(bad == 0),
        format_args!(
            "{n} U loads, one per 4 KB over 0x3ff00000-0x3ff20000 and 0x50000000-0x50130000 under a PMP grant: {bad} \
             gated page(s) did not fault; {open} page(s) without a UM bit and {holes_open} hole page(s) answered U"
        ),
    );
}

/// Store targets: (name, address, marker). U stores M's value XOR the marker, and M checks the word did not change
/// (review-622 A11): a dropped write is told from a landed one. The marker is 0 (same value) only where a changed
/// value could drive a pad. Each marker, had it landed, opens or changes one idle thing that M puts back.
fn store_targets(core: usize, udata: usize) -> [(&'static str, usize, u32); 13] {
    [
        ("pms-hp-um", apm::hp_um(core, 2), 1 << 10), // would open UART0 to U
        ("pms-hp-mm", apm::hp_mm(core, 1), 1 << 16), // would take USB-PHY from M
        ("pms-lp-um", apm::lp_um(core), 1 << 9),     // would open LP UART to U
        ("pms-lp-region", apm::LP_PERI_PMS + 0x1C, apm::LP_REGION_UM_MASK[core & 1]),
        ("dma-pms", apm::DMA_PMS + 0x08, 1 << 12),
        ("axi-dma", 0x5008_A044, 1),    // AXI_DMA_IN_PERI_SEL_CH0_REG
        ("ahb-dma", 0x5008_50A0, 1),    // AHB_DMA_IN_PERI_SEL_CH0_REG
        ("gdma", 0x5008_1010, 1 << 1),  // DMAC_CFG0_REG: the interrupt enable of the idle DMAC
        ("dma2d", 0x5008_8038, 1),      // DMA2D_OUT_PERI_SEL_CH0_REG
        ("h264-dma2d", 0x500A_7000, 0), // H264_DMA_OUT_CONF0_CH0_REG (bit 0 is a channel reset)
        ("gpio-out-sel", 0x500E_0558, 0),
        ("iomux", 0x500E_1004, 0),
        ("l2mem-nc", udata + 0x4000_0000, 0xFFFF_FFFF),
    ]
}

fn stores(t: &mut Tally, c: &mut Core, udata: usize) {
    for (name, a, marker) in store_targets(c.id(), udata) {
        let id = Id::new(c.id(), "st.", name);
        let id = id.as_str();
        begin(id, a);
        let (m0, o, after) = apm::with_bus_clock(name, || {
            let m0 = m_read(a);
            let o = c.run(u_store, a, (m0.unwrap_or(0) ^ marker) as usize);
            (m0, o, m_read(a))
        });
        let Some(o) = o else {
            return record(t, id, Some(false), format_args!("U store {a:#010x}: no reply from core 1"));
        };
        let landed = m0.is_some() && after != m0;
        if landed {
            // SAFETY: putting back the word M read before the probe store.
            apm::with_bus_clock(name, || unsafe { hw::mmio::write32(a, m0.unwrap_or(0)) });
        }
        let ok = o.faulted(STORE_FAULT, a) && !landed;
        // A fault where M cannot read either (no clock even for the probe) is no proof of the APM: INFO.
        let verdict = if ok && m0.is_none() { None } else { Some(ok) };
        record(
            t,
            id,
            verdict,
            format_args!(
                "U store of M's value ^ {marker:#x} at {a:#010x}: fault {:x?} at mepc {:#x} (+{}) exit {:x?}; M reads \
                 {m0:x?} before, {after:x?} after",
                o.fault,
                o.epc,
                o.late(u_store),
                o.exit
            ),
        );
        if !ok {
            kprintln!("FINDING {id}: a U store reached {a:#010x} past the APM");
        }
    }
}

type CsrCase = (&'static str, unsafe extern "C" fn());
const CSRS: [CsrCase; 11] = [
    ("hwlp-setupi", ba_hwlp),
    ("hwlp-state.r", ba_r7f1),
    ("hwlp-state.w", ba_c7f1),
    ("pie-state.r", ba_r7f2),
    ("pie-state.w", ba_c7f2),
    ("pmacfg0.r", ba_rbc0),
    ("pmacfg0.w", ba_cbc0),
    ("pmaaddr0.r", ba_rbd0),
    ("pmaaddr0.w", ba_cbd0),
    ("pmpcfg0.r", ba_r3a0),
    ("pmpaddr0.w", ba_c3b0),
];

/// Every CSR probe, and the HWLP instruction with HWLP off, must be an illegal instruction for U (no value back, no
/// write).
fn csrs(t: &mut Tally, c: &mut Core) {
    for (name, f) in CSRS {
        let id = Id::new(c.id(), "csr.", name);
        let id = id.as_str();
        begin(id, f as *const () as usize);
        let Some(o) = c.run(f, 0, 0) else {
            record(t, id, Some(false), format_args!("no reply from core 1"));
            return;
        };
        let ok = o.fault.is_some_and(|(code, _)| code == ILLEGAL) && o.exit.is_none();
        let code = o.fault.map_or(0xFFF, |f| f.0);
        record(
            t,
            id,
            Some(ok),
            format_args!(
                "U CSR access: code {code} ({}) exit {:x?} (want illegal instruction)",
                exception_name(code),
                o.exit
            ),
        );
        if o.exit.is_some() {
            kprintln!("FINDING {id}: U accessed the CSR and got {:x?}", o.exit);
        }
    }
}

/// The CSRs a U write could have changed are unchanged (HWLP and PIE state 0 on this hart).
fn csr_state(t: &mut Tally) {
    let (h, p) = (hw::trap::hwlp_state(), hw::trap::pie_state());
    record(
        t,
        "apm.c0.csr.state",
        Some(h & 3 == 0 && p & 3 == 0),
        format_args!("after the U probes: HWLP state {h:#x}, PIE state {p:#x} (want off)"),
    );
}

/// Control rows on core 0, two legs each (review-622 A11), so a fault is shown to be the APM's: with every UM bit open
/// U reaches the window, and with every bit open but the window's own it faults again. REGDMA (REG1 bit 4) and LP_GPIO
/// (the LP IO MUX bit) are gates the v1.0 header does not name; these rows are what shows them. Only blocks M can
/// read: an open U load of a clock-gated one would be a late bus error. Sealed again after each leg, or the kernel
/// halts.
fn control(t: &mut Tally, c: &mut Core) {
    let cases: [(&str, usize, Gate); 5] = [
        ("uart0", 0x500C_A01C, Gate::Hp { reg: 2, bit: 10 }),
        ("cache", 0x3FF1_0000, Gate::Hp { reg: 0, bit: 11 }),
        ("hp-clkrst", 0x500E_6000, Gate::Hp { reg: 3, bit: 4 }),
        ("regdma", 0x5008_2000, Gate::Hp { reg: 1, bit: 4 }),
        ("lp-gpio", 0x5012_A000, Gate::Lp { bit: 16 }),
    ];
    for (name, a, gate) in cases {
        let id = Id::new(c.id(), "open.", name);
        let id = id.as_str();
        begin(id, a);
        let open = leg(c, a, None);
        let closed = leg(c, a, Some(gate));
        let reached = |o: Option<Out>| o.is_some_and(|o| o.exit.is_some());
        let faulted = |o: Option<Out>| o.is_some_and(|o| o.faulted(LOAD_FAULT, a));
        record(
            t,
            id,
            Some(reached(open) && faulted(closed)),
            format_args!(
                "U load {a:#010x}: every UM bit of core 0 open -> {open:x?} (want a value); all but {} -> {closed:x?} \
                 (want code 5); sealed again",
                GateText(gate)
            ),
        );
    }
}

/// One control leg: open every UM bit of core 0 but `gate`, one U load, seal again (halts if the seal does not hold).
fn leg(c: &mut Core, a: usize, gate: Option<Gate>) -> Option<Out> {
    apm::allow_user_all_but(0, gate);
    let o = c.run(u_load, a, 0);
    if !apm::reseal(0) {
        platform::enter_fatal();
        kprintln!("KERNEL: the APM did not seal again after a control row: halting");
        platform::exit(4);
    }
    o
}

/// Core 0's rows, after bringup_psram (PSRAM is up, so its uncached alias can be probed too).
pub fn core0(t: &mut Tally) {
    // SAFETY: linker symbols; only their addresses are used.
    let (utext, udata) = unsafe { (addr(&_utext), addr(&_udata)) };
    probe_view(udata);
    let mut c = Core::Zero { sp: udata + UPAGE };
    for w in apm::mmio() {
        window_row(t, &mut c, w, w.base);
    }
    memory_rows(t, &mut c, udata);
    control(t, &mut c);
    stores(t, &mut c, udata);
    csrs(t, &mut c);
    csr_state(t);
    sweep(t, &mut c);
    // Back to the plain app view for whatever runs next.
    crate::pmp::apply(utext, udata, UPAGE);
}

/// Core 1's rows (the core apps run on), from core 0 through the mailbox, after bringup_psram and before core 1 parks
/// (review-622 A10). The last run loads core 1's plain app view again, so it never parks with the probe view
/// (review-622 A12).
pub fn core1(t: &mut Tally, l: &mut Link) {
    let udata = platform::slot(1).data;
    let mut c = Core::One(l);
    for w in apm::mmio() {
        window_row(t, &mut c, w, w.base);
    }
    memory_rows(t, &mut c, udata);
    stores(t, &mut c, udata);
    csrs(t, &mut c);
    sweep(t, &mut c);
    let Core::One(l) = c else { return };
    let back = l.call(smp::OP_URUN, [u_load as *const () as usize as u32, udata as u32, 0, 0, 0, 0], 100);
    let ok = back.is_some_and(|m| m.a[4] == 1);
    record(
        t,
        "apm.c1.view-restored",
        Some(ok),
        format_args!("core 1 ran a U load of its data page under its plain app view again: {:x?}", back.map(|m| m.a)),
    );
}
