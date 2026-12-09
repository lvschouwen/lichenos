//! The allocator's books (#742): where every usable byte is, no budgets. The chip splits into `usable` (the two
//! arenas), `hole` (the excluded range) and `reserved` (the rest: the kernel's own PSRAM); the usable bytes split into
//! the four domains, `free` and `guard`, always:
//! `kernel + apps + shm + hw + free + guard == usable`.
use super::{Block, Palloc, Purpose, GUARD, HOLE_END, HOLE_START, OWNERS, PAGE, PSRAM_BYTES};

/// One snapshot, all in bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stats {
    /// The chip.
    pub detected: usize,
    /// The two arenas together.
    pub usable: usize,
    /// Chip bytes outside the arenas and the hole (`KERNEL_PSRAM`).
    pub reserved: usize,
    pub hole: usize,
    /// Live blocks by domain: the kernel's (data, text, bench), processes' (text, data, stack, heap), shared memory,
    /// and hardware buffers (framebuffer, DMA). A block counts whole, alignment waste included.
    pub kernel: usize,
    pub apps: usize,
    pub shm: usize,
    pub hw: usize,
    /// Unused pages no live block's guard covers.
    pub free: usize,
    /// The largest block a first-fit `alloc` would find now, over both arenas (quotas and slots aside).
    pub largest_free: usize,
    /// `sum(len - req)` over the live blocks.
    pub align_waste: usize,
    /// Unused pages next to a used one: they belong to no one.
    pub guard_bytes: usize,
    /// The most bytes ever held at once (all blocks, the kernel's, each process) since `configure`.
    pub peak_total: usize,
    pub peak_kernel: usize,
    pub peak_owner: [usize; OWNERS],
}

impl Stats {
    /// The identity every snapshot keeps.
    pub fn balanced(&self) -> bool {
        self.kernel + self.apps + self.shm + self.hw + self.free + self.guard_bytes == self.usable
            && self.usable + self.reserved + self.hole == self.detected
    }
}

fn domain(s: &mut Stats, b: &Block) {
    let d = match b.purpose {
        Purpose::AppText | Purpose::AppData | Purpose::AppStack | Purpose::AppHeap => &mut s.apps,
        Purpose::Shm | Purpose::ShmObject => &mut s.shm,
        Purpose::Framebuffer | Purpose::DmaBuf => &mut s.hw,
        Purpose::KernelData | Purpose::KernelText | Purpose::Bench => &mut s.kernel,
    };
    *d += b.len;
    s.align_waste += b.len - b.req;
}

impl Palloc {
    pub fn stats(&self) -> Stats {
        let mut s = Stats { detected: PSRAM_BYTES, hole: HOLE_END - HOLE_START, ..Stats::default() };
        for b in self.blocks() {
            domain(&mut s, &b);
        }
        let g = GUARD / PAGE;
        for a in &self.arenas {
            s.usable += a.pages * PAGE;
            for p in (0..a.pages).filter(|&p| !a.used.get(p)) {
                let near = a.used.any(p.saturating_sub(g), (p + g + 1).min(a.pages) - p.saturating_sub(g));
                *if near { &mut s.guard_bytes } else { &mut s.free } += PAGE;
            }
            let largest =
                (0..).map(|k| PAGE << k).take_while(|&l| l <= a.pages * PAGE).filter(|l| a.find(l / PAGE).is_some());
            s.largest_free = s.largest_free.max(largest.last().unwrap_or(0));
        }
        s.reserved = s.detected - s.usable - s.hole;
        (s.peak_total, s.peak_kernel, s.peak_owner) = (self.peak_total, self.peak_kernel, self.peak_owner);
        debug_assert!(s.balanced());
        s
    }
}
