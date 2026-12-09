//! The gfx system service's framebuffer window (#790, ADR-001 Q5, rev-632a L2). Pure logic: which buffer gfx may
//! write, as a U region, from the flip state alone; the kernel's display glue only applies it.
//!
//! - **Exactly one buffer, exactly its frame.** The window is the back buffer's `FB_BYTES` on the cached alias, never
//!   the whole `DISPLAY_FB*` region: the scan-out ring items sit in FB0's slack after the frame, and U must not write
//!   the engine's source list.
//! - **By flip state only.** `back_buffer` is the one function the display service asks (`DispSvc::back`), with the
//!   front buffer and whether a flip is pending, and the windows are named through `DISPLAY_FB`/`DISPLAY_FB1` here. There is no way to pass it
//!   another address, so the window cannot follow anything but the flip.
//! - **Off while a flip is pending.** From the flip request until the engine is seen reading the new buffer, neither
//!   buffer may be drawn into (the old front is still on the glass, the new one is being picked up): no window.
//! - **Only gfx.** The window reaches a view only through `dispsvc::WindowCell::apply_for`, which compares the process's
//!   pid with the gfx service's, so `u.deny.fb-*` stays true for every other process.
//! - **No DMA, no copy by gfx.** gfx renders and asks the kernel to flip; the flip request carries the rows it drew
//!   (`span_bytes`), and the kernel, not gfx, writes those rows back out of the cache before pointing the ring at them.
use crate::palloc::{CACHED_BASE, DISPLAY_FB, DISPLAY_FB1, FB_BYTES, FB_HEIGHT, FB_WIDTH};
use crate::pmp::{Region, R, W};

const BUFFERS: [(usize, usize); 2] = [DISPLAY_FB, DISPLAY_FB1];
/// Bytes of one physical row of the frame (the panel's scan order, `lichen-gfx` `to_phys`).
pub const ROW_BYTES: usize = FB_WIDTH * 2;
// The wire's constants (`svc::display`) are the same buffers: a drift would point gfx at the wrong memory.
const _: () = assert!(
    lichen_abi::svc::display::FRAME_ADDR[0] as usize == CACHED_BASE + DISPLAY_FB.0
        && lichen_abi::svc::display::FRAME_ADDR[1] as usize == CACHED_BASE + DISPLAY_FB1.0
        && lichen_abi::svc::display::FRAME_BYTES as usize == FB_BYTES
        && lichen_abi::svc::display::ROWS as usize == FB_HEIGHT
);
const _: () = assert!(FB_WIDTH == FB_HEIGHT && ROW_BYTES * FB_HEIGHT == FB_BYTES);

/// The window of buffer `b` (0 or 1): its frame on the cached alias, R+W.
const fn region_of(b: usize) -> Region {
    let base = CACHED_BASE as u64 + BUFFERS[b].0 as u64;
    Region { base: base as u32, end: base + FB_BYTES as u64, perm: R | W }
}

/// The buffer gfx may draw: the one that is not on the glass, with no flip pending. None while a flip is pending or for
/// a front that is not 0 or 1. The display service opens gfx's window only onto what this names (rev-632a L2: the
/// buffer follows the flip state and nothing else).
pub fn back_buffer(front: usize, flip_pending: bool) -> Option<usize> {
    (front <= 1 && !flip_pending).then(|| 1 - front)
}

/// `back_buffer` as the region gfx may write.
pub fn back_region(front: usize, flip_pending: bool) -> Option<Region> {
    back_buffer(front, flip_pending).map(region_of)
}

/// The window onto buffer `b` itself (what the display service opens for `back_region`'s answer); None for a
/// buffer that is not 0 or 1.
pub fn window_region(b: usize) -> Option<Region> {
    (b <= 1).then(|| region_of(b))
}

/// Is `r` one of the two windows `back_region` can return? The view code takes nothing else.
pub fn is_window(r: &Region) -> bool {
    (0..2).any(|b| *r == region_of(b))
}

/// Write-back granule: the largest cache line (the framebuffer's DMA alignment).
pub const LINE: usize = 128;

/// The bytes of the rows `first..first + rows` of a frame, as (offset in the frame, length): what the kernel writes
/// back before the flip, rounded out to whole cache lines and cut at the frame. None for no rows or rows past the
/// frame.
pub fn span_bytes(first: u32, rows: u32) -> Option<(usize, usize)> {
    let end = first.checked_add(rows)? as usize;
    if rows == 0 || end > FB_HEIGHT {
        return None;
    }
    let lo = first as usize * ROW_BYTES / LINE * LINE;
    let hi = (end * ROW_BYTES).div_ceil(LINE) * LINE;
    Some((lo, hi.min(FB_BYTES) - lo))
}

#[cfg(test)]
mod tests;
