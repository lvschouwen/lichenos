//! The kernel's one DMA map (#622, review-622 A4): every DMA buffer the kernel hands an engine comes from
//! `map().buf(..)`, checked against the kernel image and NOLOAD memory minus the U stub page, and against every range
//! a process can be granted (the U stub page, a check image's two app slots, both PSRAM arenas). The SD host, the
//! C6 link and the sound output (#874) take their buffers here.
//!
//! The display framebuffer (#684) is the one PSRAM range a DMA engine may read: `buf` still refuses it, `scanout`
//! claims the once-per-boot `DisplayFb` capability on core 0 and returns it as a `ScanoutBuf` (the scan-out source
//! address, nothing else). `fb_writeback` makes the CPU's pixels visible to that DMA. DMA_PMS stays as the ROM left it
//! and is never counted as a fence (platform `dma.rs`): the fence is that only this core-0 kernel code programs the
//! scan-out engine, and U has no MMIO.
use crate::platform::hw;
use hw::dma::{DisplayFb, DmaError, DmaMap, ScanoutBuf, Span};
use hw::psram::map::DisplaySync;
use lichen_kcore::palloc;
#[cfg(feature = "check")]
use lichen_kcore::slots;

unsafe extern "C" {
    static _load_start: u8;
    static _noload_end: u8;
    static _utext: u8;
    static _eutext: u8;
}

/// The kernel's image through its NOLOAD end.
pub fn image() -> (usize, usize) {
    // SAFETY: linker symbols; only their addresses are used.
    unsafe { (&_load_start as *const u8 as usize, &_noload_end as *const u8 as usize) }
}
/// The U stub page (inside the image).
pub fn utext() -> usize {
    // SAFETY: a linker symbol; only its address is used.
    unsafe { &_utext as *const u8 as usize }
}

// #632: the platform's two framebuffers are kcore's (the check images assert it again in bringup_map).
const _: () = assert!(
    hw::mem::PSRAM_DISPLAY_FB.0 == palloc::DISPLAY_FB.0
        && hw::mem::PSRAM_DISPLAY_FB1.0 == palloc::DISPLAY_FB1.0
        && hw::mem::PSRAM_DISPLAY_FB1.1 == palloc::DISPLAY_FB1.1
);

/// The app slots as the DMA map refuses them: only a check image has them (#852). Elsewhere that L2MEM is kernel bss
/// and stacks (a kernel buffer there must be allowed) and no process is ever granted it.
fn slots_span() -> Span {
    #[cfg(feature = "check")]
    {
        let end = slots::SLOT_DATA + slots::SLOTS * slots::SLOT_LEN;
        Span::new(slots::SLOT_TEXT as u32, end as u32)
    }
    #[cfg(not(feature = "check"))]
    Span::new(0, 0)
}

pub fn map() -> DmaMap {
    let (lo, hi) = image();
    // SAFETY: a linker symbol; only its address is used.
    let eutext = unsafe { &_eutext as *const u8 as usize };
    let arena = hw::psram::map::CACHED_BASE;
    let cached = |(off, len): (usize, usize)| Span::new((arena + off) as u32, (arena + off + len) as u32);
    DmaMap::new(
        Span::new(lo as u32, hi as u32),
        Span::new(utext() as u32, eutext as u32),
        slots_span(),
        Span::new(arena as u32, (arena + hw::psram::map::MAPPED_BYTES) as u32),
        cached(palloc::EXEC_ARENA),
        cached(palloc::DATA_ARENA),
        [cached(palloc::DISPLAY_FB), cached(palloc::DISPLAY_FB1)],
    )
}

/// The two display framebuffers as scan-out sources (#684, #632): claims the `DisplayFb` capability (core 0, once per
/// boot; the platform reads the hart itself) and checks both through the map. None on any other core or on a second
/// call. `ScanoutBuf::len` is one frame, the transfer length; `region_len` the whole region. The scan-out ring, which
/// the engine reads too, must pass the map first (#939): an error here keeps the display off.
#[allow(dead_code)] // prod's display service is its caller; the check images have none
pub fn scanout() -> Option<Result<[ScanoutBuf; 2], DmaError>> {
    let cap = DisplayFb::claim()?;
    let m = map();
    Some(m.ring().and_then(|_| m.display(cap)))
}

/// Write the framebuffer bytes `[off, off + len)` back to PSRAM before the scan-out DMA may show them (#684). Core 0
/// outside any trap handler only (halts otherwise: the sync registers take one caller). An error means the display
/// must stop (a timeout is display-local and leaves palloc's syncs alone).
#[allow(dead_code)] // the display driver lane (#684) is its caller
pub fn fb_writeback(fb: &ScanoutBuf, off: u32, len: u32) -> Result<(), DisplaySync> {
    if crate::smp::hartid() != 0 || crate::global::in_trap() {
        crate::platform::enter_fatal();
        crate::kprintln!("KERNEL: framebuffer write-back off core 0 or from a trap: halting");
        crate::platform::exit(4);
    }
    // SAFETY: core 0 outside any trap handler (checked above); the controller's other caller (palloc's scrub) runs
    // there too, never concurrently.
    unsafe { hw::psram::map::display_writeback(fb, off, len) }
}

/// The write-back behind a `FrameMut`: the framebuffer's `fb_writeback`.
pub struct FbWriteBack<'a>(&'a ScanoutBuf);
impl lichen_gfx::WriteBack for FbWriteBack<'_> {
    fn write_back(&mut self, off: u32, len: u32) -> bool {
        fb_writeback(self.0, off, len).is_ok()
    }
}

/// The only way to draw into the framebuffer while it is scanned out (#689 audit L3): a `Frame` over its one frame
/// that writes back exactly the rows drawn into, on commit or drop (lichen-gfx `FrameMut`, host-tested). The `&mut`
/// makes it one at a time. None only if lichen-gfx refused the geometry.
#[allow(dead_code)] // the status screen (prod, #684 stage 6) is its caller
pub fn frame_mut(fb: &mut ScanoutBuf) -> Option<lichen_gfx::FrameMut<'_, FbWriteBack<'_>>> {
    // SAFETY: the ScanoutBuf is the kernel's framebuffer region, claimed once on core 0 after PSRAM came up; the
    // `&mut` borrow makes these the only views for the guard's lifetime, and the guard writes back what it draws.
    let (px, fb) = unsafe { fb.draw_parts() };
    let frame = lichen_gfx::Frame::new(px, lichen_gfx::WIDTH as usize)?;
    Some(lichen_gfx::FrameMut::new(frame, FbWriteBack(fb)))
}
