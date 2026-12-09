use super::*;
use crate::palloc::{FB_PAGE, KERNEL_PSRAM};
use crate::pmp::PlanError;
use crate::pmp::{plan, Region, GRAN_P4, R, W, X};
use crate::view::View;
use proptest::prelude::*;

fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fn range(r: &Region) -> (u64, u64) {
    (r.base as u64, r.end)
}

fn buffer(b: usize) -> (u64, u64) {
    let base = CACHED_BASE as u64 + BUFFERS[b].0 as u64;
    (base, base + BUFFERS[b].1 as u64)
}

/// A service view's four base entries (text, data, stack, heap). The blocks sit in SRAM here: a PSRAM base view needs
/// palloc's grants, which the window does not depend on (it adds only the frame).
fn view() -> View {
    let blk = |b: u32, perm| Region { base: b, end: b as u64 + 0x1_0000, perm };
    let blocks = [blk(0x4FF4_0000, R | X), blk(0x4FF5_0000, R | W), blk(0x4FF6_0000, R | W), blk(0x4FF7_0000, R | W)];
    View::new(plan(&blocks, GRAN_P4).unwrap().cleared_windows(), GRAN_P4).unwrap()
}

#[test]
fn the_window_is_the_back_frame_and_nothing_else() {
    for front in 0..2 {
        let r = back_region(front, false).unwrap();
        assert_eq!(r.perm, R | W);
        assert_eq!(r.end - r.base as u64, FB_BYTES as u64, "the frame, not the region: the ring slack stays out");
        assert!(buffer(1 - front).0 <= r.base as u64 && r.end <= buffer(1 - front).1);
        assert!(!overlaps(range(&r), buffer(front)), "never the buffer on the glass");
        // the first slack byte after the frame is not in it
        assert!(r.end < buffer(1 - front).1);
        // the K0 guard page below FB0 and the page between the buffers are not in it either
        assert!(r.base as u64 >= buffer(1 - front).0 && FB_PAGE > 0);
        assert!(is_window(&r));
    }
    assert_eq!(back_region(2, false), None);
}

#[test]
fn no_window_while_a_flip_is_pending() {
    for front in 0..2 {
        assert_eq!(back_region(front, true), None);
    }
}

#[test]
fn the_view_refuses_any_other_region_for_the_pair() {
    let mut v = view();
    for r in [
        Region {
            base: (CACHED_BASE + DISPLAY_FB.0) as u32,
            end: (CACHED_BASE + DISPLAY_FB.0 + DISPLAY_FB.1) as u64,
            perm: R | W,
        },
        Region {
            base: (CACHED_BASE + DISPLAY_FB.0) as u32,
            end: (CACHED_BASE + DISPLAY_FB.0 + FB_BYTES) as u64,
            perm: R,
        },
        Region {
            base: (CACHED_BASE + KERNEL_PSRAM.0) as u32,
            end: (CACHED_BASE + KERNEL_PSRAM.0 + FB_PAGE) as u64,
            perm: R | W,
        },
        Region {
            base: (CACHED_BASE + DISPLAY_FB.0 + FB_PAGE) as u32,
            end: (CACHED_BASE + DISPLAY_FB.0 + FB_PAGE + FB_BYTES) as u64,
            perm: R | W,
        },
    ] {
        assert!(!is_window(&r), "{r:?}");
        assert_eq!(v.set_fb_window(Some(r)), Err(PlanError::BadRange), "{r:?}");
    }
}

#[test]
fn the_flip_request_names_a_bounded_row_span_in_whole_cache_lines() {
    assert_eq!(span_bytes(0, 720), Some((0, FB_BYTES)));
    for (first, rows) in [(719u32, 1u32), (0, 1), (100, 7), (700, 20), (333, 1)] {
        let (off, len) = span_bytes(first, rows).unwrap();
        // covers every byte of its rows, in whole lines, inside the frame
        assert!(off <= first as usize * ROW_BYTES && off + len >= (first + rows) as usize * ROW_BYTES);
        assert!(off % LINE == 0 && (len % LINE == 0 || off + len == FB_BYTES) && off + len <= FB_BYTES);
    }
    for (first, rows) in [(0, 0), (720, 1), (719, 2), (u32::MAX, 2), (1, u32::MAX), (0, 721)] {
        assert_eq!(span_bytes(first, rows), None, "{first} {rows}");
    }
    proptest!(|(first in 0u32..2000, rows in 0u32..2000)| {
        if let Some((off, len)) = span_bytes(first, rows) {
            prop_assert!(len > 0 && off + len <= FB_BYTES);
            prop_assert!(off <= first as usize * ROW_BYTES && off + len >= (first + rows) as usize * ROW_BYTES);
        }
    });
}

#[test]
fn window_region_names_the_same_windows_as_back_region() {
    for front in 0..2 {
        assert_eq!(back_buffer(front, false), Some(front ^ 1));
        assert_eq!(back_buffer(front, true), None);
    }
    for front in 0..2 {
        assert_eq!(window_region(front ^ 1), back_region(front, false));
    }
    assert_eq!(window_region(2), None);
}
