//! XIP (#735, owner decision 2A): the kernel's flash-window segments mapped through the MMU and the L1 cache, in IDF's
//! order (bootloader_utility.c `set_cache_and_start_app`, `bootloader_flash_cs_timing_config`; hal/esp32c6
//! `mmu_ll.h`, `cache_ll.h`). The plan itself is `boot_core::c6xip` (host-tested); this file only writes registers
//! and calls the ROM. The C6 never writes its own flash while the kernel runs (the P4 installs it through the ROM
//! loader with the C6 held in download mode), so the cache stays on from here to the next reset. The kernel enforces
//! that with a locked no-access PMP entry over SPI1 (`lichen_c6_sched::guard::SPI1`, rev-735x M1).
use crate::hw::{rd, rwdt_feed, wr};
use boot_core::c6xip::{self, XipSeg, ENTRIES, VALID};

/// SPI0 (the cache's port, DR_REG_SPI0_BASE): SPI_MEM_CTRL2_REG, SPI_MEM_USER_REG, the MMU table window.
const SPI0: usize = 0x6000_2000;
const SPI0_CTRL2: usize = SPI0 + 0x10;
const SPI0_USER: usize = SPI0 + 0x18;
const MMU_ITEM_CONTENT: usize = SPI0 + 0x37C;
const MMU_ITEM_INDEX: usize = SPI0 + 0x380;
const MMU_POWER_CTRL: usize = SPI0 + 0x384;
/// EXTMEM_L1_CACHE_CTRL_REG (DR_REG_EXTMEM_BASE 0x600C_8000 + 4): bit 0 SHUT_IBUS, bit 1 SHUT_DBUS.
const L1_CACHE_CTRL: usize = 0x600C_8004;
const SHUT_BUSES: u32 = 0b11;
/// SPI_MEM_CS_HOLD (bit 6) and SPI_MEM_CS_SETUP (bit 7) of USER; CS_SETUP_TIME (4:0) and CS_HOLD_TIME (9:5) of CTRL2.
const CS_HOLD_SETUP: u32 = (1 << 6) | (1 << 7);
const CS_TIMES: u32 = 0x3FF;

// esp32c6.rom.ld
const ROM_CACHE_DISABLE: usize = 0x4000_0690; // uint32_t Cache_Disable_ICache(void): the autoload state it had
const ROM_CACHE_ENABLE: usize = 0x4000_0694; // void Cache_Enable_ICache(uint32_t autoload)
const ROM_CACHE_INVALIDATE_ALL: usize = 0x4000_064C; // void Cache_Invalidate_ICache_All(void)

#[derive(Debug, Clone, Copy)]
pub enum MapError {
    /// MMU entry `entry` read back `read` instead of what was written.
    Readback { entry: usize, read: u32 },
}

/// SPI0's CS setup and hold as IDF's bootloader sets them before the first cached fetch (bootloader_flash_cs_timing_config):
/// both enabled, both times 0 cycles. The stage's own reads go through SPI1, which the ROM configured.
fn cs_timing() {
    // SAFETY: read-modify-write of two SPI0 configuration registers while nothing fetches through the cache.
    unsafe {
        wr(SPI0_USER, rd(SPI0_USER) | CS_HOLD_SETUP);
        wr(SPI0_CTRL2, rd(SPI0_CTRL2) & !CS_TIMES);
    }
}

fn cache_disable() -> u32 {
    // SAFETY: ROM function; the stage runs from SRAM and reads flash through SPI1 only, so nothing needs the cache.
    unsafe { core::mem::transmute::<usize, extern "C" fn() -> u32>(ROM_CACHE_DISABLE)() }
}

fn cache_enable(autoload: u32) {
    // SAFETY: ROM function, called with the state Cache_Disable_ICache returned.
    unsafe { core::mem::transmute::<usize, extern "C" fn(u32)>(ROM_CACHE_ENABLE)(autoload) }
}

fn cache_invalidate() {
    // SAFETY: ROM function; drops every cached line (the mapping changed underneath them).
    unsafe { core::mem::transmute::<usize, extern "C" fn()>(ROM_CACHE_INVALIDATE_ALL)() }
}

fn write_entry(i: usize, v: u32) -> u32 {
    // SAFETY: the MMU table's index/content pair, with the cache disabled.
    unsafe {
        wr(MMU_ITEM_INDEX, i as u32);
        wr(MMU_ITEM_CONTENT, v);
        wr(MMU_ITEM_INDEX, i as u32);
        rd(MMU_ITEM_CONTENT)
    }
}

/// Map `table` (from `c6xip::plan`): cache off, 64 KB pages, every entry written (0 = invalid) and read back, the
/// I and D buses opened, every line dropped, cache on. Callable again after a read-mode change.
pub fn map(table: &[u32; ENTRIES]) -> Result<(), MapError> {
    cs_timing();
    let autoload = cache_disable();
    // SAFETY: the page-size field only (c6xip::page_size_64k keeps MMU_MEM_FORCE_PU), cache disabled.
    unsafe { wr(MMU_POWER_CTRL, c6xip::page_size_64k(rd(MMU_POWER_CTRL))) };
    for (i, &v) in table.iter().enumerate() {
        let read = write_entry(i, v);
        // an invalid entry may read back with stale page bits; only the valid bit and a valid entry's page matter
        let ok = if v == 0 { read & VALID == 0 } else { read & (VALID | c6xip::PAGE_MASK) == v };
        if !ok {
            unmap_with(autoload);
            return Err(MapError::Readback { entry: i, read });
        }
    }
    // SAFETY: clears SHUT_IBUS and SHUT_DBUS only (cache_ll_l1_enable_bus).
    unsafe { wr(L1_CACHE_CTRL, rd(L1_CACHE_CTRL) & !SHUT_BUSES) };
    cache_invalidate();
    cache_enable(autoload);
    Ok(())
}

fn unmap_with(autoload: u32) {
    for i in 0..ENTRIES {
        write_entry(i, 0);
    }
    cache_invalidate();
    cache_enable(autoload);
}

/// Every entry invalid again (a failed check: nothing may run from a mapping that read wrong).
pub fn unmap() {
    let autoload = cache_disable();
    unmap_with(autoload);
}

/// The CRC-32 of a mapped segment read through the window, in 4 KB steps that feed the RWDT.
pub fn window_crc(s: &XipSeg) -> u32 {
    let mut crc = 0;
    let mut at = s.vaddr;
    let end = s.vaddr + s.len;
    while at < end {
        let n = (end - at).min(4096);
        // SAFETY: [at, at + n) lies in a segment `map` just mapped (c6xip::plan covers every page it touches), and the
        // cache is on; the bytes are only read.
        let bytes = unsafe { core::slice::from_raw_parts(at as *const u8, n as usize) };
        crc = boot_core::crc::crc32_le(crc, bytes);
        at += n;
        rwdt_feed();
    }
    crc
}

/// The first segment whose window CRC differs from the one the verified read gave, if any.
pub fn first_mismatch(segs: &[XipSeg], crcs: &[u32]) -> Option<usize> {
    segs.iter().zip(crcs).position(|(s, &c)| window_crc(s) != c)
}
