//! The one SDMMC host (#722) and its two users: slot 0 is the SD card (`prod::blkdrv`), slot 1 the C6 (`c6::wire`). It
//! is claimed once per boot, by whichever asks first, on the descriptor table here.
//!
//! Sharing rule: core 0's serve loop only, outside any trap. A user takes the host for whole transactions inside its own
//! pass step and returns before the other runs, so the slots never overlap; the host core applies each slot's clock and
//! width at the start of its transaction. A failed transaction is recovered (bounded) before it returns; only a host
//! whose own reset fails is dead (`Host::is_dead`), which both users then see.
use crate::global::Global;
use crate::platform::hw::sdmmc;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

#[repr(C, align(64))]
struct Table([u8; sdmmc::TABLE_BYTES as usize]);
const _: () = assert!(sdmmc::DMA_ALIGN == 64);

/// The IDMAC descriptor table, in the kernel's .bss (checked by the DMA map).
static TABLE: Global<Table> = Global::new(Table([0; sdmmc::TABLE_BYTES as usize]));
static HOST: Global<Option<sdmmc::Host<sdmmc::Mmio>>> = Global::new(None);
/// Why the claim failed, 0 while none did.
static FAILED: AtomicU32 = AtomicU32::new(0);

/// Why there is no host: a small number for the log (1 DMA buffer, 2 host init, 3 claimed elsewhere).
pub type Why = u32;

/// The host, claimed at the first call. A claim that failed is not tried again.
pub fn host() -> Result<&'static mut sdmmc::Host<sdmmc::Mmio>, Why> {
    // SAFETY: core 0's serve loop only (see the module doc); no user keeps the reference past its own pass step.
    let host = unsafe { HOST.get() };
    if host.is_none() && FAILED.load(Relaxed) == 0 {
        match claim() {
            Ok(h) => *host = Some(h),
            Err(why) => FAILED.store(why, Relaxed),
        }
    }
    host.as_mut().ok_or_else(|| FAILED.load(Relaxed))
}

fn claim() -> Result<sdmmc::Host<sdmmc::Mmio>, Why> {
    // SAFETY: only the static's address is taken; the DMA map checks it lies in kernel RAM outside every process.
    let addr = unsafe { TABLE.get() } as *mut Table as u32;
    let table = crate::dma::map().buf(addr, sdmmc::TABLE_BYTES, sdmmc::DMA_ALIGN).map_err(|_| 1u32)?;
    // SAFETY: core 0's serve loop, outside any trap handler; this is the only claim in the kernel.
    match unsafe { sdmmc::claim(table) } {
        Some(Ok(h)) => Ok(h),
        Some(Err(_)) => Err(2),
        None => Err(3),
    }
}
