//! The app heap: `linked_list_allocator` (Apache-2.0 OR MIT) over memory taken from the kernel with SBRK. The heap
//! starts empty and grows in `STEP` chunks when an allocation does not fit; the kernel's heap_max (the manifest, cut to
//! the origin's ceiling) is the limit, and SBRK refusing is an allocation failure, never a crash of the allocator.
//!
//! One thread per app, so no lock: `AppHeap` is `Sync` on that promise (the ABI has no threads), and the allocator is
//! not reentrant (an allocation never allocates).
use crate::os::{Os, Result, Sys};
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use linked_list_allocator::Heap;

/// Growth granularity. The first allocation of an app takes one step, so a small app holds 4 KB of heap.
pub const STEP: usize = 4096;

/// Where the heap's memory comes from.
pub trait Brk {
    /// Moves the break by `incr` bytes; returns the old break.
    fn sbrk(&mut self, incr: isize) -> Result<usize>;
}

/// SBRK of an `Os`.
pub struct SysBrk<O: Os = Sys>(pub O);

impl<O: Os> Brk for SysBrk<O> {
    fn sbrk(&mut self, incr: isize) -> Result<usize> {
        self.0.sbrk(incr)
    }
}

/// The growing heap, over any break.
pub struct GrowHeap<B: Brk> {
    heap: Heap,
    brk: B,
    started: bool,
}

const fn round_up(n: usize, to: usize) -> usize {
    n.div_ceil(to) * to
}

impl<B: Brk> GrowHeap<B> {
    pub const fn new(brk: B) -> Self {
        GrowHeap { heap: Heap::empty(), brk, started: false }
    }
    /// Bytes the heap owns (free and used).
    pub fn size(&self) -> usize {
        self.heap.size()
    }
    pub fn used(&self) -> usize {
        self.heap.used()
    }

    /// Takes at least `want` more bytes from the kernel; false when it refuses or the memory is not contiguous with
    /// the heap's top (something else moved the break), in which case the heap is left as it was.
    fn grow(&mut self, want: usize) -> bool {
        let by = round_up(want, STEP);
        let Ok(by_signed) = isize::try_from(by) else { return false };
        let Ok(old) = self.brk.sbrk(by_signed) else { return false };
        if !self.started {
            // The first chunk may start unaligned: skip to 16, the allocator's own alignment need being 8.
            let start = round_up(old, 16);
            let usable = by - (start - old);
            if usable < STEP / 2 {
                let _ = self.brk.sbrk(-by_signed);
                return false;
            }
            // SAFETY: [start, start + usable) was just given to this process by SBRK, is used by nothing else and
            // stays ours for the life of the app (the heap never shrinks).
            unsafe { self.heap.init(start as *mut u8, usable) };
            self.started = true;
            return true;
        }
        if old != self.heap.top() as usize {
            let _ = self.brk.sbrk(-by_signed);
            return false;
        }
        // SAFETY: the new memory is contiguous with the heap's top (checked above) and ours.
        unsafe { self.heap.extend(by) };
        true
    }

    pub fn alloc(&mut self, layout: Layout) -> *mut u8 {
        if let Ok(p) = self.heap.allocate_first_fit(layout) {
            return p.as_ptr();
        }
        // room for the block, its alignment padding and the allocator's bookkeeping
        let need = layout.size() + layout.align() + 4 * core::mem::size_of::<usize>();
        if !self.grow(need.max(STEP)) {
            return ptr::null_mut();
        }
        self.heap.allocate_first_fit(layout).map_or(ptr::null_mut(), |p| p.as_ptr())
    }

    /// # Safety
    /// `p` came from `alloc` with the same `layout` and is not used again.
    pub unsafe fn dealloc(&mut self, p: *mut u8, layout: Layout) {
        if let Some(nn) = ptr::NonNull::new(p) {
            // SAFETY: the caller's contract.
            unsafe { self.heap.deallocate(nn, layout) };
        }
    }
}

/// The `#[global_allocator]` of an app on the target.
pub struct AppHeap(UnsafeCell<GrowHeap<SysBrk>>);

// SAFETY: an app is one thread (the ABI has no threads and the allocator is never entered from a trap handler), so
// the cell is never accessed concurrently.
unsafe impl Sync for AppHeap {}

impl AppHeap {
    pub const fn new() -> Self {
        AppHeap(UnsafeCell::new(GrowHeap::new(SysBrk(Sys))))
    }
}

impl Default for AppHeap {
    fn default() -> Self {
        Self::new()
    }
}

unsafe impl GlobalAlloc for AppHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: single thread, see the Sync impl.
        unsafe { (*self.0.get()).alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: single thread; the caller's contract holds `p` and `layout`.
        unsafe { (*self.0.get()).dealloc(p, layout) }
    }
}

#[cfg(all(target_arch = "riscv32", target_os = "none"))]
#[global_allocator]
static HEAP: AppHeap = AppHeap::new();

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockOs;
    use std::vec::Vec;

    fn heap(limit: usize) -> (MockOs, usize) {
        (MockOs::new().with_heap(limit), limit)
    }

    #[test]
    fn it_grows_on_demand_and_reuses_freed_blocks() {
        let (os, _) = heap(64 * 1024);
        let mut h = GrowHeap::new(SysBrk(&os));
        assert_eq!(h.size(), 0, "nothing taken before the first allocation");
        let l = Layout::from_size_align(100, 8).unwrap();
        let a = h.alloc(l);
        assert!(!a.is_null());
        assert_eq!(h.size(), STEP);
        let big = Layout::from_size_align(10_000, 16).unwrap();
        let b = h.alloc(big);
        assert!(!b.is_null() && (b as usize).is_multiple_of(16));
        assert!(h.size() >= 10_000 + STEP - 100, "grown contiguously");
        // memory is really usable and distinct
        unsafe {
            a.write_bytes(0xAA, 100);
            b.write_bytes(0xBB, 10_000);
            assert_eq!(*a.add(99), 0xAA);
            h.dealloc(b, big);
        }
        let size = h.size();
        let c = h.alloc(big);
        assert_eq!(c, b, "the freed block is reused");
        assert_eq!(h.size(), size, "without growing");
    }

    #[test]
    fn the_kernels_limit_is_an_allocation_failure_not_a_crash() {
        let (os, _) = heap(3 * STEP);
        let mut h = GrowHeap::new(SysBrk(&os));
        let l = Layout::from_size_align(1000, 8).unwrap();
        let mut got = Vec::new();
        loop {
            let p = h.alloc(l);
            if p.is_null() {
                break;
            }
            got.push(p);
            assert!(got.len() < 100);
        }
        assert!(got.len() >= 8, "most of the 12 KB was usable, got {}", got.len());
        assert!(h.size() <= 3 * STEP);
        // after the refusal the heap still works: free one and allocate again
        let first = got.pop().unwrap();
        unsafe { h.dealloc(first, l) };
        assert!(!h.alloc(l).is_null());
        // a request that can never fit stays null
        assert!(h.alloc(Layout::from_size_align(100_000, 8).unwrap()).is_null());
    }

    #[test]
    fn a_moved_break_is_refused_and_given_back() {
        struct Skewed<'a>(SysBrk<&'a MockOs>, bool);
        impl Brk for Skewed<'_> {
            fn sbrk(&mut self, incr: isize) -> Result<usize> {
                if self.1 && incr > 0 {
                    // someone else took 16 bytes first: the new memory is not contiguous with the heap's top
                    self.0.sbrk(16)?;
                }
                self.0.sbrk(incr)
            }
        }
        let (os, _) = heap(64 * 1024);
        let mut h = GrowHeap::new(Skewed(SysBrk(&os), false));
        let l = Layout::from_size_align(3000, 8).unwrap();
        assert!(!h.alloc(l).is_null());
        h.brk.1 = true;
        assert!(h.alloc(l).is_null(), "non-contiguous growth is refused, not stitched in");
    }

    #[test]
    fn a_request_beyond_isize_is_refused_without_moving_the_break() {
        let (os, _) = heap(64 * 1024);
        let mut h = GrowHeap::new(SysBrk(&os));
        assert!(h.alloc(Layout::from_size_align(isize::MAX as usize - 64, 8).unwrap()).is_null());
        assert_eq!(os.syscalls().iter().filter(|&&n| n == crate::abi::sys::SBRK).count(), 0);
    }

    #[test]
    fn a_zero_limit_gives_null() {
        let (os, _) = heap(0);
        let mut h = GrowHeap::new(SysBrk(&os));
        assert!(h.alloc(Layout::from_size_align(8, 8).unwrap()).is_null());
    }
}
