//! #622 bench rows, default build: the boot lockdown (`hw::apm::lockdown`: every UM allow bit of both cores cleared
//! and read back, the MM bits kept, no pad routed to or from the dedicated-GPIO bundle, which U can write through CSRs
//! 0x803/0x805, #609 row 5) and the DMA buffer policy against the kernel's own map (`crate::dma`). `boot` runs before
//! the first U entry and the run ends there if it fails (fail closed); the U entries refuse on their own too while
//! `hw::apm::sealed_at_boot()` is false (review-622 A8).
//!
//! The rows that prove the APM by opening it to U live in `bringup_apm_probe` (feature probe-622, bench only).
use crate::platform::{self, hw};
use crate::{kcheck, kprintln};
use hw::apm;
use hw::dma::DmaError;
use lichen_kcore::check::{Tally, Verdict};

pub(crate) fn begin(id: &str, a: usize) {
    kprintln!("BEGIN {id} {a:#010x}");
    platform::flush();
}
pub(crate) fn record(t: &mut Tally, id: &str, ok: Option<bool>, detail: core::fmt::Arguments) {
    let v = match ok {
        Some(true) => Verdict::Pass,
        Some(false) => Verdict::Fail,
        None => Verdict::Info,
    };
    t.record(v);
    kcheck!(id, v, "{detail}");
}

/// A CHECK id built on the stack: `apm.c<core>.<name>` (ids are at most 48 bytes, kcore check).
pub(crate) struct Id {
    buf: [u8; 48],
    len: usize,
}
impl Id {
    pub(crate) fn new(core: usize, kind: &str, name: &str) -> Self {
        let mut buf = [0u8; 48];
        let mut len = 0;
        let c = [b'0' + core as u8];
        let parts = [b"apm.c".as_slice(), &c, b".", kind.as_bytes(), name.as_bytes()];
        for b in parts.iter().flat_map(|p| p.iter()).take(48) {
            buf[len] = *b;
            len += 1;
        }
        Self { buf, len }
    }
    pub(crate) fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("apm.bad-id")
    }
}

/// Before the first U entry: `hw::apm::lockdown` (the boot policy every boot path runs), reported. False ends the run.
pub fn boot(t: &mut Tally) -> bool {
    begin("apm.seal", apm::HP_PERI_PMS);
    let l = apm::lockdown();
    for core in 0..2 {
        let (b, a, mm) = (l.before[core], l.after[core], l.mm[core]);
        let id = Id::new(core, "", "seal");
        record(
            t,
            id.as_str(),
            Some(l.sealed(core)),
            format_args!(
                "UM words hp {:#x?} lp {:#x} region {:#x} -> hp {:#x?} lp {:#x} region {:#x} (want the whole UM \
                 words 0 and this core's region bits clear); MM words {mm:#x?} (want all allowed: the kernel keeps its \
                 access)",
                b.hp, b.lp, b.region, a.hp, a.lp, a.region
            ),
        );
    }
    let routes = l.routes;
    record(
        t,
        "gpio.core-gpio",
        Some(routes.none()),
        format_args!(
            "pads driven by CORE_GPIO 214-241: {:#x}, CORE_GPIO inputs 214-245 fed by a pad: {:#x} (want 0 and 0: U \
             can write the bundle CSRs 0x803/0x805, #609 row 5)",
            routes.out_pads, routes.in_sigs
        ),
    );
    l.ok()
}

/// The DMA buffer policy against the kernel's one map (`crate::dma::map`): its own memory is a buffer; the U stub
/// page, both app slots, the PSRAM arena, an uncached alias and MMIO are not.
fn dma_policy(t: &mut Tally) {
    begin("dma.policy", 0);
    let m = crate::dma::map();
    let (lo, hi) = crate::dma::image();
    let utext = crate::dma::utext();
    let buf = |a: usize| m.buf(a as u32, 64, 8).map(|b| b.addr());
    let k = (hi & !0xFFF) - 0x100;
    let cases = [
        ("kernel bss", k, Ok(k as u32)),
        ("U stub page", utext, Err(DmaError::ProcessMemory)),
        ("slot 0 data", platform::slot(0).data, Err(DmaError::ProcessMemory)),
        ("slot 1 data", platform::slot(1).data, Err(DmaError::ProcessMemory)),
        ("slot 1 text", platform::slot(1).text, Err(DmaError::ProcessMemory)),
        ("uncached kernel", k + 0x4000_0000, Err(DmaError::NotKernel)),
        ("PSRAM arena", 0x4828_0000, Err(DmaError::ProcessMemory)), // the exec arena's base (#748)
        // #684: the generic path refuses the display framebuffer; only `dma::scanout` (the capability) returns it.
        ("display fb", hw::mem::DISPLAY_FB_CACHED, Err(DmaError::ProcessMemory)),
        ("display fb end", hw::mem::DISPLAY_FB_CACHED + hw::mem::FB_BYTES - 64, Err(DmaError::ProcessMemory)),
        ("display fb1", hw::mem::DISPLAY_FB1_CACHED, Err(DmaError::ProcessMemory)), // #632
        ("AXI-DMA MMIO", 0x5008_A000, Err(DmaError::NotKernel)),
        // #939: the scan-out ring (internal SRAM since #917) is a kernel buffer; `dma::scanout` checks it whole.
        ("scan-out ring", hw::dma::ring_base() as usize, Ok(hw::dma::ring_base())),
    ];
    let ring = m.ring().map(|b| b.addr());
    let bad = cases.iter().filter(|(_, a, want)| buf(*a) != *want).count() + usize::from(ring.is_err());
    if let Err(e) = ring {
        kprintln!("FINDING dma.policy: the whole scan-out ring -> {e:x?} (want a kernel buffer)");
    }
    for (what, a, want) in cases.iter().filter(|(_, a, want)| buf(*a) != *want) {
        kprintln!("FINDING dma.policy: {what} {a:#010x} -> {:x?} (want {want:x?})", buf(*a));
    }
    record(
        t,
        "dma.policy",
        Some(bad == 0),
        format_args!(
            "{} cases (kernel bss, U stub page {utext:#x}, slots 0/1, uncached alias, PSRAM arena, display fb 0/1, MMIO, scan-out ring), {bad} \
             wrong; kernel image {lo:#x}..{hi:#x}; DMA_PMS is not relied on (APM-560/885)",
            cases.len()
        ),
    );
}

/// Core 0's rows after bringup_psram: the probe rows (bench image only), then the DMA policy.
pub fn core0(t: &mut Tally) {
    #[cfg(feature = "probe-622")]
    crate::bringup_apm_probe::core0(t);
    dma_policy(t);
}
