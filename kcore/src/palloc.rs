//! PSRAM app memory (#621): a page allocator over physical PSRAM offsets, metadata only. Pure logic; the kernel's
//! `psram` module supplies the zeroing (`Scrub`) and turns a block into a PMP region (`u_region`).
//!
//! Rules, each one a host proptest below:
//! - **Blocks** are a power of two of at least one page and aligned to their size, so a grant is one NAPOT entry
//!   (an app's view has 8 dynamic entries, and text, data, stack and heap already want four).
//! - **X/W split:** an exec arena and a data arena on disjoint physical ranges, fixed at `configure`. A page never
//!   changes arena, so a page an app could once write can never be granted executable to anyone, and the reverse.
//! - **Guards:** no two live blocks are closer than `GUARD` bytes. Guard pages belong to no one and are never granted,
//!   so a run off the end of a block faults in the PMP instead of reaching a neighbour. Arenas are configured at
//!   least `GUARD` apart, so the rule holds across them too.
//! - **Fixed places (#659):** `alloc_at` gives the block at the offset an app image is linked for, under every other
//!   rule here; a place still held (or within `GUARD` of a live block) is refused, so an image runs once at a time.
//! - **Quotas:** bytes per owner; an allocation past the quota is refused, `release_owner` frees all of an owner's.
//! - **Zeroing:** a block is zeroed when it is freed (one larger than `SCRUB_CHUNK` later, in budgeted passes:
//!   `scrub_some`, #750 L3), and any page that was not zeroed since its last use (boot
//!   included: load-ram leaves old PSRAM contents) is zeroed before it is granted. A page is never granted dirty.
//!   Zeroing is lazy: only the pages an allocation takes, never the whole chip at boot.
//! - **Reap fence (#664):** a block is freed (and its pages zeroed for reuse) only when no PMP view on either hart,
//!   loaded or saved, can still reach it. Each `grant` names the hart whose view will carry the block and gets a
//!   sequence number; a block that was ever granted is freed only after it is revoked (no further grant) and every
//!   hart it was granted to has acknowledged dropping the owner's views up to that grant *and* reloading its PMP
//!   since (`fence`). A grant that was never acknowledged keeps the block: missing hooks fail closed.
//! - **Aliases:** the only U address of a block is its cached-alias one (`u_region`). The uncached alias of the same
//!   bytes (0x8800_0000 and up) is never in a U region (`u_region_ok`), and the excluded range (#620) never in an arena.
//!
//! - **Kernel blocks (#742):** the kernel is owner `KERNEL` (never a process): no quota, `KERNEL_BLOCKS` slots of its own
//!   (apps never starve them), and a page bitmap of every page they hold. `grant` and `view` refuse any region touching
//!   one, a second line behind the guards. Kernel blocks are never in a PMP view, so they are freed without a fence.
//! - **Books (#742):** each block keeps what was asked (`req`) next to what it got (`len`), why (`Purpose`) and how long
//!   (`Life`); `stats()` adds them up (`stats.rs`).
//!
//! Single context: the kernel owns one `Palloc` and calls it from core 0 only.
//!
//! "Physical" offsets here and in `heap` are the PSRAM controller's addresses behind the MMU, the cache side's. Since
//! the MSPI ECC (#917) the controller converts them to chip addresses (16 data bytes stored as 18), so an offset is no
//! longer a chip cell's: a chip landmark sits at about 7/8 of its chip offset here (`docs/v3-memory-map.md`).
use crate::pmp::{Region, R, W, X};
pub use fence::{Acks, Drops, Tag, HARTS};

pub mod fence;
mod scrub;
pub mod stats;
mod views;
pub use scrub::{DEFERRED, SCRUB_CHUNK, SCRUB_PASS};

pub const PAGE: usize = 4096;
pub const GUARD: usize = PAGE;
/// What the kernel addresses of the 32 MB chip (platform `map::MAPPED_BYTES`): 28 MB, since the MSPI ECC (#917) stores 16
/// data bytes as 18 and leaves 7/8 of the chip to the cache side. Offsets here are that side's (logical) addresses.
pub const PSRAM_BYTES: usize = 28 << 20;
pub const MAX_PAGES: usize = PSRAM_BYTES / PAGE;
/// The cached alias (platform `map::CACHED_BASE`): the only window U may be granted.
pub const CACHED_BASE: usize = 0x4800_0000;
/// The uncached alias of the same bytes (platform `map::CACHED_BASE + UNCACHED_OFFSET`): kernel only.
pub const UNCACHED_BASE: usize = 0x8800_0000;
/// The excluded range (#620, platform `map::EXCLUDED_START/END`): unmapped, never in an arena. It was laid out over chip
/// cells; since the ECC address conversion (#917) the same offsets reach other cells (the old ones sit near
/// 0x49_8000..0x51_4000), and ECC corrects a single flip anyway. Kept in place for the owner's decision (#741, #917).
pub const HOLE_START: usize = 0x54_0000;
pub const HOLE_END: usize = 0x5C_0000;
/// Owners (process ids) with a quota (#659: at least 8 resident processes, and room to spare).
pub const OWNERS: usize = 16;
/// The kernel's owner id (#742): one past the last process, so it is never a process and never has a quota.
pub const KERNEL: usize = OWNERS;
/// Live kernel blocks at most. They are never in a view, so this is a table bound only, not a PMP one.
pub const KERNEL_BLOCKS: usize = 24;
/// Live blocks per owner at most: each is one NAPOT entry of the owner's PMP view, whose dynamic window holds 8 and
/// already carries the app's text and data. Past it a view could not be planned and the kernel would halt (review M5).
pub const OWNER_BLOCKS: usize = 4;
/// The kernel's own PSRAM (physical `(offset, bytes)`), the static-first map (#748, #741 "Revised map (A)"): the chip's
/// bottom 2.5 MB, holding the K0 guard page, the display framebuffers, the kernel spare and kcold (#743). No arena may
/// overlap it (`configure`), no U region touch it (`u_region_ok`), and no link place is in or within `GUARD` of it
/// (`image::psram_place` refuses that whatever arenas it is given). The exec arena abuts its top: a first-fit block
/// may start at 0x28_0000, right above kcold, with no guard page between (U never reaches kcold either way). The one
/// link place with the same abutment is system place S0 (`SYS_TABLE`, #789, a const-assert exception); app places keep
/// the strict rule.
pub const KERNEL_PSRAM: (usize, usize) = (0, 0x28_0000);
/// The ESP32-P4 arenas (physical): code between kernel PSRAM and the excluded range, stacks and heaps above it.
pub const EXEC_ARENA: (usize, usize) = (0x28_0000, 0x2C_0000);
pub const DATA_ARENA: (usize, usize) = (HOLE_END, PSRAM_BYTES - HOLE_END);
const _: () = assert!(KERNEL_PSRAM.0 + KERNEL_PSRAM.1 == EXEC_ARENA.0, "kernel PSRAM, then the exec arena");
const _: () = assert!(EXEC_ARENA.0 + EXEC_ARENA.1 == HOLE_START, "the exec arena ends at the #620 hole");
/// The display framebuffers (#684, #632): 720x720 RGB565, scanned out by the display DMA. Physical `(offset, bytes)`,
/// 16 whole 64 KB MMU pages each inside `KERNEL_PSRAM`. FB0 sits one page above the chip's base (the K0 guard: a
/// kernel write that ran off its start lands in no buffer), FB1 one page above FB0. No arena, grant, view or link place
/// ever covers them (`configure` and `u_region_ok` refuse `KERNEL_PSRAM`); only the kernel's display service names
/// them, through the platform's `DisplayFb` capability (`docs/v3-memory-map.md`).
pub const FB_WIDTH: usize = 720;
pub const FB_HEIGHT: usize = 720;
pub const FB_BYTES_PER_PIXEL: usize = 2;
pub const FB_BYTES: usize = FB_WIDTH * FB_HEIGHT * FB_BYTES_PER_PIXEL;
/// The MMU page (platform `map::PAGE_BYTES`): the regions' alignment and the guard page below each.
pub const FB_PAGE: usize = 0x1_0000;
pub const DISPLAY_FB: (usize, usize) = (KERNEL_PSRAM.0 + FB_PAGE, 0x10_0000);
/// The second framebuffer (#632 double buffering): the compositor image flips scan-out between it and FB0.
pub const DISPLAY_FB1: (usize, usize) = (DISPLAY_FB.0 + DISPLAY_FB.1 + FB_PAGE, 0x10_0000);
/// Kernel PSRAM no service owns, below `KCOLD`: the bring-up's targets live here (the `map.nc-store`
/// scratch word, the hostile `kpsram` rows), so they never hit a framebuffer, an arena or kcold.
pub const KERNEL_SPARE: (usize, usize) = (0x22_0000, 0x2_0000);
const fn fb_ok(fb: (usize, usize)) -> bool {
    fb.1 >= FB_BYTES && fb.0.is_multiple_of(FB_PAGE) && fb.1.is_multiple_of(FB_PAGE)
}
const _: () = assert!(fb_ok(DISPLAY_FB) && fb_ok(DISPLAY_FB1), "a framebuffer does not fit its whole MMU pages");
const _: () = assert!(DISPLAY_FB.0 >= KERNEL_PSRAM.0 + FB_PAGE, "no K0 guard page below FB0");
const _: () = assert!(DISPLAY_FB1.0 >= DISPLAY_FB.0 + DISPLAY_FB.1 + FB_PAGE, "no guard page between FB0 and FB1");
const _: () = assert!(KERNEL_SPARE.0 >= DISPLAY_FB1.0 + DISPLAY_FB1.1, "the spare overlaps FB1");
/// kcold (#743, #741 O2): the kernel's cold code, one NAPOT M-mode PMA entry, R+X and never W (`pma::kcold_entry`).
pub const KCOLD: (usize, usize) = (0x24_0000, 0x4_0000);
const _: () = assert!(KCOLD.1.is_power_of_two() && KCOLD.0.is_multiple_of(KCOLD.1), "kcold is not one NAPOT region");
const _: () = assert!(KERNEL_SPARE.0 + KERNEL_SPARE.1 <= KCOLD.0, "the spare runs into kcold");
const _: () = assert!(
    KCOLD.0 >= KERNEL_PSRAM.0 && KCOLD.0 + KCOLD.1 <= KERNEL_PSRAM.0 + KERNEL_PSRAM.1,
    "kcold is not kernel PSRAM"
);
const _: () = assert!(KCOLD.0 + KCOLD.1 <= EXEC_ARENA.0, "kcold runs into the exec arena");
const _: () = assert!(KERNEL_SPARE.0 + KERNEL_SPARE.1 <= KERNEL_PSRAM.0 + KERNEL_PSRAM.1, "outside kernel PSRAM");
/// The link windows (#659, review-659-2b M2), physical `(offset, bytes)`: where app images are linked (`alloc_at`,
/// `image::psram_place`). First-fit `alloc` never places a block in a window or within `GUARD` of one, so a heap or
/// stack can never sit on an image's link address and the start order never decides whether an image can start.
/// 16 places of up to 64 KB text and 64 KB data at a 128 KB stride (the gap keeps the guards). Both windows start
/// 1 MB-aligned (#741 (A): a later group of 8 places is one NAPOT block). DATA_LINK ends with its last place, so its
/// guard stays clear of 0x80_0000, the first 8 MB NAPOT slot of the first-fit data band.
pub const EXEC_LINK: (usize, usize) = (0x30_0000, 0x20_0000);
pub const DATA_LINK: (usize, usize) = (0x60_0000, 0x1F_0000);
/// The stride and largest region of the link places in each window.
pub const LINK_STRIDE: usize = 0x2_0000;
pub const LINK_REGION: usize = 0x1_0000;
/// Link places in each window (kcore `life::PLACES`, v3/build.sh `PLACES`).
pub const LINK_PLACES: usize = 16;
/// The system link ranges (ADR-001 Q2, #782, amended by #789), physical `(offset, bytes)`: where table images (services)
/// are linked. Reserved like the app windows (`LINKS`): first-fit never places a block in one or within `GUARD` of it,
/// so a heap or stack can never sit on a service's link address (rev-782a H1). `SYS_EXEC` and `SYS_DATA` are the owner's
/// Q2 window at the two arena bases below the app windows; `SYS_TAIL` is the one place outside it (#789, owner decision
/// 2026-12-08): net's 128 KiB text in the exec tail, `GUARD` clear of the app windows' last 1 MB group block (which ends
/// at `EXEC_LINK`'s end, 0x50_0000) and abutting the #620 hole. The rest of the tail stays unassigned, so net can grow.
pub const SYS_EXEC: (usize, usize) = (0x28_0000, 0x8_0000);
pub const SYS_DATA: (usize, usize) = (0x5C_0000, 0x4_0000);
pub const SYS_TAIL: (usize, usize) = (0x52_0000, 0x2_0000);
/// One system place: a text region (R+X) and a data region (R+W), each a size class of its own, physical `(offset,
/// bytes)`. A service's data region carries `.data` and `.bss` only: its heap and stack come from grants (`heap_max`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysPlace {
    pub text: (usize, usize),
    pub data: (usize, usize),
}
/// The six system places (#789, redrawn by #960), by size class: S0 fs (256 KiB text), S1 gfx (64 KiB), S2 rng (32
/// KiB), S3 and S4 (16 KiB, the bench's echo and rogue), S5 net (128 KiB, in the exec tail). fs with its card check
/// is over 128 KiB; the next size class took the room of a 64 KiB and a 16 KiB place that nothing used. Data is 128
/// KiB for S0 (both engines' state, about 45 KiB, and a stack bounded at about 25 KiB with nothing but that state
/// below it), 32 KiB for S1, 8 KiB for the rest; no other aligned region of 8 KiB is left that keeps its guards.
/// Every region is a power of two aligned to its size (one NAPOT entry) and at least `GUARD` from every other
/// region (`sys_table_ok`, a const assert).
pub const SYS_TABLE: [SysPlace; 6] = [
    SysPlace { text: (0x28_0000, 0x4_0000), data: (0x5C_0000, 0x2_0000) },
    SysPlace { text: (0x2D_0000, 0x1_0000), data: (0x5E_8000, 0x8000) },
    SysPlace { text: (0x2E_8000, 0x8000), data: (0x5E_2000, 0x2000) },
    SysPlace { text: (0x2C_4000, 0x4000), data: (0x5F_2000, 0x2000) },
    SysPlace { text: (0x2F_4000, 0x4000), data: (0x5F_6000, 0x2000) },
    SysPlace { text: (0x52_0000, 0x2_0000), data: (0x5F_A000, 0x2000) },
];
pub const SYS_PLACES: usize = SYS_TABLE.len();
/// Every range first-fit keeps clear of: the app windows and the system ranges.
const LINKS: [(usize, usize); 5] = [EXEC_LINK, DATA_LINK, SYS_EXEC, SYS_DATA, SYS_TAIL];

const fn napot(r: (usize, usize)) -> bool {
    r.1.is_power_of_two() && r.0.is_multiple_of(r.1)
}
const fn inside(r: (usize, usize), w: (usize, usize)) -> bool {
    r.0 >= w.0 && r.0 + r.1 <= w.0 + w.1
}
/// Are `a` and `b` closer than `GUARD` (overlapping included)?
const fn near(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.0 + b.1 + GUARD && b.0 < a.0 + a.1 + GUARD
}
/// The table's rules, as one const fn so the assert below fails to compile on any breach: every region is NAPOT, inside
/// its range (text in `SYS_EXEC` or `SYS_TAIL`, data in `SYS_DATA`) and the exec arena or data arena, a data region is
/// bigger than the stack reserve, and no two regions (any pair, text or data) nor a region and an app window are within
/// `GUARD`. The one exception: S0's text starts exactly at the top of `KERNEL_PSRAM` (it abuts kcold), the same abutment
/// first-fit exec blocks have (the exec arena's base): U never reaches kcold, which no view maps, so the missing guard
/// page below S0 cannot be crossed by a U access; every other region is `GUARD` from kernel PSRAM.
const fn sys_table_ok() -> bool {
    table_ok(&SYS_TABLE)
}
/// `sys_table_ok` for any table (the host tests feed it broken ones).
pub const fn table_ok(table: &[SysPlace]) -> bool {
    let n = table.len();
    let mut i = 0;
    while i < n {
        let (t, d) = (table[i].text, table[i].data);
        if !napot(t) || !napot(d) || d.1 <= crate::image::STACK_RESERVE {
            return false;
        }
        if !(inside(t, SYS_EXEC) || inside(t, SYS_TAIL)) || !inside(t, EXEC_ARENA) || !inside(d, SYS_DATA) {
            return false;
        }
        if near(t, EXEC_LINK) || near(d, DATA_LINK) || near(d, KERNEL_PSRAM) {
            return false;
        }
        if near(t, KERNEL_PSRAM) && !(i == 0 && t.0 == KERNEL_PSRAM.0 + KERNEL_PSRAM.1) {
            return false;
        }
        let mut j = i + 1;
        while j < n {
            let (u, e) = (table[j].text, table[j].data);
            if near(t, u) || near(d, e) {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}
const _: () = assert!(sys_table_ok(), "the system place table breaks its rules (NAPOT, windows, GUARD)");
const _: () = assert!(
    SYS_EXEC.0 >= EXEC_ARENA.0
        && SYS_EXEC.0 + SYS_EXEC.1 <= EXEC_LINK.0
        && inside(SYS_TAIL, EXEC_ARENA)
        && SYS_TAIL.0 >= EXEC_LINK.0 + EXEC_LINK.1 + GUARD
        && SYS_DATA.0 >= DATA_ARENA.0
        && SYS_DATA.0 + SYS_DATA.1 <= DATA_LINK.0,
    "a system range is outside its arena or touches an app window"
);
const _: () = assert!(
    EXEC_LINK.0 >= EXEC_ARENA.0
        && EXEC_LINK.0 + EXEC_LINK.1 <= EXEC_ARENA.0 + EXEC_ARENA.1
        && DATA_LINK.0 >= DATA_ARENA.0
        && DATA_LINK.0 + DATA_LINK.1 <= DATA_ARENA.0 + DATA_ARENA.1
);
const _: () = assert!(
    (LINK_PLACES - 1) * LINK_STRIDE + LINK_REGION <= EXEC_LINK.1
        && (LINK_PLACES - 1) * LINK_STRIDE + LINK_REGION <= DATA_LINK.1,
    "a window does not hold its places"
);
const _: () = assert!(
    LINK_STRIDE >= LINK_REGION + GUARD
        && EXEC_LINK.0.is_multiple_of(0x10_0000)
        && DATA_LINK.0.is_multiple_of(0x10_0000)
);
const _: () = assert!(DATA_LINK.0 + DATA_LINK.1 + GUARD <= 0x80_0000, "DATA_LINK's guard reaches the 8 MB slot");
/// A slot whose generation reaches this is retired, never reused: an old handle can never match again (review L1).
const GEN_MAX: u32 = 0xFF_FFFF;
/// App blocks at most: every owner can hold its `OWNER_BLOCKS` (review-659-2b L1). They take slots `0..APP_BLOCKS`.
pub const APP_BLOCKS: usize = OWNERS * OWNER_BLOCKS;
/// Every slot: the apps' first, then the kernel's.
pub const BLOCKS: usize = APP_BLOCKS + KERNEL_BLOCKS;
// A handle keeps the slot index in its low 8 bits.
const _: () = assert!(BLOCKS <= 256);

const WORDS: usize = MAX_PAGES / 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Code: U gets R+X, never W.
    Exec = 0,
    /// Stacks and heaps: U gets R+W, never X.
    Data = 1,
}

/// What a block is for (#742). Decides its domain in `stats()`; the kernel's purposes are never an app's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Purpose {
    AppText,
    AppData,
    AppStack,
    AppHeap,
    Shm,
    Framebuffer,
    DmaBuf,
    KernelData,
    KernelText,
    Bench,
    /// An SHM object's block (#792): a kernel block (no process owns it, so `release_owner` never frees it under a
    /// recipient), charged to its creator and to the system total by the SHM layer. It is in recipients' PMP windows,
    /// never in a palloc view, so the kernel frees it only after its own hart-local check (`kernel/src/shm.rs`).
    ShmObject,
}
impl Purpose {
    /// The purpose an allocation without one gets.
    pub const fn of_kind(k: Kind) -> Purpose {
        match k {
            Kind::Exec => Purpose::AppText,
            Kind::Data => Purpose::AppData,
        }
    }
    /// May a process own a block of this purpose?
    pub const fn for_apps(self) -> bool {
        matches!(self, Purpose::AppText | Purpose::AppData | Purpose::AppStack | Purpose::AppHeap | Purpose::Shm)
    }
    /// Code goes in the exec arena, everything else in the data arena.
    pub const fn fits(self, k: Kind) -> bool {
        matches!(
            (self, k),
            (Purpose::AppText | Purpose::KernelText, Kind::Exec)
                | (
                    Purpose::AppData
                        | Purpose::AppStack
                        | Purpose::AppHeap
                        | Purpose::Shm
                        | Purpose::Framebuffer
                        | Purpose::DmaBuf
                        | Purpose::KernelData
                        | Purpose::ShmObject
                        | Purpose::Bench,
                    Kind::Data
                )
        )
    }
}

/// How long a block is meant to live (#742): with its process, with a service, or to the next boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Life {
    Process,
    Service,
    Boot,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Block {
    /// Physical PSRAM offset.
    pub off: usize,
    /// The block's size: `req` rounded up to a power of two of at least one page.
    pub len: usize,
    pub kind: Kind,
    /// A process id, or `KERNEL`.
    pub owner: usize,
    /// The bytes asked for; `len - req` is alignment waste.
    pub req: usize,
    pub purpose: Purpose,
    pub life: Life,
}

/// What an allocation asks for, once the caller's size is rounded (`owner`, `req` and `len` are checked by `admit`).
#[derive(Clone, Copy)]
struct Want {
    owner: usize,
    kind: Kind,
    req: usize,
    len: usize,
    purpose: Purpose,
    life: Life,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// `configure`: an arena that is unaligned, empty, outside the chip, in the excluded range or `KERNEL_PSRAM`, or too
    /// close to the other.
    BadArena,
    /// Not configured yet.
    NotReady,
    BadOwner,
    /// Not a power of two of at least one page, or larger than the arena.
    BadSize,
    Quota,
    /// The owner holds `OWNER_BLOCKS` blocks already.
    BlockLimit,
    NoSpace,
    /// The block table is full.
    NoSlot,
    /// The zeroing reported a failure: nothing was granted, the pages stay marked dirty.
    Scrub,
    /// A handle that is stale, never issued, or another owner's.
    BadHandle,
    /// The block is revoked (its owner is being reaped): no new grant, no code load.
    Revoked,
    /// `grant`: no such hart.
    BadHart,
    /// `grant`: the grant sequence ran out (2^32 grants since boot). Nothing is granted any more: a wrapped number
    /// would let an old acknowledgement cover a new grant.
    SeqExhausted,
    /// A view may still reach the block (#664): granted to a hart that has not acknowledged dropping it. Nothing was
    /// freed.
    InView,
    /// The kernel's own check (not the allocator's): a hart's loaded PMP view, per its shadow, still reaches the
    /// block. Nothing was freed.
    Visible,
    /// `view` (#670): the owner already has a live PSRAM view on that hart, and it was not handed in to be replaced
    /// (or the one handed in is not it). The live view is one not yet dropped and acknowledged.
    ViewLive,
    /// `view`: the grants or the plan do not make a safe view (mixed harts or owners, PSRAM no grant covers, a grant
    /// whose block is gone or revoked).
    BadView,
    /// `alloc_at`: the offset is not a multiple of the length (a block is one NAPOT entry).
    Misaligned,
    /// `alloc_at`: the range is not inside the arena of its kind.
    OutOfArena,
    /// The purpose does not go with the owner (a process asked for a kernel purpose) or the arena (code outside exec).
    BadPurpose,
    /// `grant` or `view`: the block touches a kernel page (#742). Never happens by construction; this is the bitmap.
    KernelPage,
    /// `alloc_at`: another instance of the image linked there is live (a live, unrevoked block within `GUARD` of
    /// the range). First-fit `alloc` never places a block in or next to a link window, so inside a window only
    /// `alloc_at` blocks, i.e. images, can be in the way. A place only an ended instance's revoked blocks are near gets
    /// `InView` instead: retry once they are reaped.
    Busy,
    /// `alloc_scrubbed` (#750 L3): the block's range holds more dirty pages than one call may zero. It is queued for
    /// `scrub_some`; nothing was taken. Retry after a few passes.
    Dirty,
}

/// Zeroes physical PSRAM. `zero` returns false when the bytes may not have reached the memory (a cache sync failed).
/// For `Kind::Exec` it must also drop the range from every instruction cache: stale code of the previous owner must
/// not run in the next owner's block.
pub trait Scrub {
    fn zero(&mut self, off: usize, len: usize, kind: Kind) -> bool;
}

/// One grant (#664): the block's U region, for a view on one hart, with its sequence number. Only `Palloc::grant`
/// builds one, so a view built from grants (`Palloc::view`) carries the hart, owner and sequence number the
/// allocator issued, never ones a caller made up. It is Copy and may outlive its block: `Palloc::view` refuses a
/// grant whose block was freed or revoked since.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Grant {
    region: Region,
    block: Block,
    handle: Handle,
    tag: Tag,
}
impl Grant {
    pub fn region(&self) -> Region {
        self.region
    }
    pub fn block(&self) -> Block {
        self.block
    }
    pub fn tag(&self) -> Tag {
        self.tag
    }
}

/// A block handle: generation << 8 | index. Stale after `free`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handle(pub u32);

#[derive(Clone, Copy)]
struct Bits([u32; WORDS]);
impl Bits {
    const ZERO: Bits = Bits([0; WORDS]);
    fn get(&self, p: usize) -> bool {
        self.0[p / 32] & (1 << (p % 32)) != 0
    }
    fn set(&mut self, from: usize, n: usize, on: bool) {
        for p in from..from + n {
            if on {
                self.0[p / 32] |= 1 << (p % 32);
            } else {
                self.0[p / 32] &= !(1 << (p % 32));
            }
        }
    }
    fn any(&self, from: usize, n: usize) -> bool {
        (from..from + n).any(|p| self.get(p))
    }
}

/// One arena: pages `base / PAGE ..` of the chip. `used`: inside a live block. `clean`: zeroed since its last use.
#[derive(Clone, Copy)]
struct Arena {
    base: usize,
    pages: usize,
    used: Bits,
    clean: Bits,
}
impl Arena {
    const EMPTY: Arena = Arena { base: 0, pages: 0, used: Bits::ZERO, clean: Bits::ZERO };

    /// The first size-aligned run of `n` pages with no used page within `GUARD` on either side, and none in or within
    /// `GUARD` of a link window (those are `alloc_at`'s alone).
    fn find(&self, n: usize) -> Option<usize> {
        self.find_in(n, (0, PSRAM_BYTES))
    }

    /// `find`, only among runs that lie wholly inside the physical range `[within.0, within.1)` (#755: a heap block's
    /// half of the band). The guard rule still looks past the range's edges.
    fn find_in(&self, n: usize, within: (usize, usize)) -> Option<usize> {
        let first = (self.base / PAGE).next_multiple_of(n) - self.base / PAGE;
        let off = |p: usize| self.base + p * PAGE;
        let linked = |p: usize| LINKS.iter().any(|&(w, wl)| off(p) < w + wl + GUARD && w < off(p) + n * PAGE + GUARD);
        let inside = |p: usize| off(p) >= within.0 && off(p) + n * PAGE <= within.1;
        (first..self.pages)
            .step_by(n)
            .take_while(|p| p + n <= self.pages)
            .find(|&p| inside(p) && !linked(p) && self.room(p, n))
    }

    /// Pages `p .. p + n` (inside the arena) and `GUARD` on either side hold no used page.
    fn room(&self, p: usize, n: usize) -> bool {
        let lo = p.saturating_sub(GUARD / PAGE);
        !self.used.any(lo, (p + n + GUARD / PAGE).min(self.pages) - lo)
    }
}

/// `live` instead of an `Option<Block>`: None's niche is a non-zero Kind byte, which would move `EMPTY` out of bss.
#[derive(Clone, Copy)]
struct Slot {
    block: Block,
    live: bool,
    retired: bool,
    /// No further grant or code load: the block waits for its harts' acknowledgements (#664).
    revoked: bool,
    gen_no: u32,
    /// Per hart: the tag of the newest view built with this block for it (`view`, #670), 0 = in no view there. A
    /// grant that never went into a view exposes nothing.
    exposed: [u32; HARTS],
}
impl Slot {
    fn get(&self) -> Option<Block> {
        self.live.then_some(self.block)
    }
}

pub struct Palloc {
    arenas: [Arena; 2],
    slots: [Slot; BLOCKS],
    quota: [usize; OWNERS],
    /// Bytes held per owner; the last entry is `KERNEL`'s.
    usage: [usize; OWNERS + 1],
    /// Pages (chip-wide index) of live kernel blocks (#742).
    kernel: Bits,
    /// Highest bytes held at once, all blocks, the kernel's, and per process (#742). Reset by `configure` only.
    peak_total: usize,
    peak_kernel: usize,
    peak_owner: [usize; OWNERS],
    ready: bool,
    /// A block was granted since `configure` (#939, review-917b L8): from then on a page may be dirty though no block
    /// holds it, so `mark_scrubbed` refuses.
    taken: bool,
    /// The last grant sequence number issued. Never reset (not even by `configure`): an acknowledgement from an
    /// earlier life must never cover a later grant.
    seq: u32,
    /// Per owner and hart, the tag sequence number of the last PSRAM view built (`view`); it is live until that hart
    /// acknowledges it. 0 = none.
    live: [[u32; HARTS]; OWNERS],
    /// Freed ranges whose zeroing waits for `scrub_some` (#750 L3).
    pending: [scrub::Pending; DEFERRED],
    /// `scrub_counts`: large ranges the full queue could not take, and zeroing passes that failed (rev-750 L4, L6).
    scrub_fallbacks: u32,
    scrub_failures: u32,
}

const fn overlaps(a: usize, alen: usize, b: usize, blen: usize) -> bool {
    a < b + blen && b < a + alen
}

impl Palloc {
    /// All zero: a `static` of it lands in bss (NOLOAD L2MEM, nothing against the loaded-image limit).
    pub const EMPTY: Palloc = Palloc {
        arenas: [Arena::EMPTY; 2],
        slots: [Slot {
            block: Block {
                off: 0,
                len: 0,
                kind: Kind::Exec,
                owner: 0,
                req: 0,
                purpose: Purpose::AppText,
                life: Life::Process,
            },
            live: false,
            retired: false,
            revoked: false,
            gen_no: 0,
            exposed: [0; HARTS],
        }; BLOCKS],
        quota: [0; OWNERS],
        usage: [0; OWNERS + 1],
        kernel: Bits::ZERO,
        peak_total: 0,
        peak_kernel: 0,
        peak_owner: [0; OWNERS],
        ready: false,
        taken: false,
        seq: 0,
        live: [[0; HARTS]; OWNERS],
        pending: [scrub::Pending::NONE; DEFERRED],
        scrub_fallbacks: 0,
        scrub_failures: 0,
    };

    /// Set the two arenas (physical `(offset, bytes)`) and drop every block. Every page starts dirty.
    pub fn configure(&mut self, exec: (usize, usize), data: (usize, usize)) -> Result<(), Error> {
        let ok = |(b, l): (usize, usize)| {
            l > 0
                && b % PAGE == 0
                && l % PAGE == 0
                && b.checked_add(l).is_some_and(|e| e <= PSRAM_BYTES)
                && !overlaps(b, l, HOLE_START, HOLE_END - HOLE_START)
                && !overlaps(b, l, KERNEL_PSRAM.0, KERNEL_PSRAM.1)
        };
        if !ok(exec) || !ok(data) || overlaps(exec.0, exec.1 + GUARD, data.0, data.1 + GUARD) {
            return Err(Error::BadArena);
        }
        // Reconfiguring drops every block, so none may still be in a view (review-664 F8; boot-time only, once).
        debug_assert!(
            self.slots.iter().all(|s| !s.live || s.exposed == [0; HARTS]),
            "configure with a granted block still live"
        );
        // In place, field by field: `*self = EMPTY` may build the ~5 KB value on the kernel stack first (review L2).
        for (a, (b, l)) in self.arenas.iter_mut().zip([exec, data]) {
            (a.base, a.pages, a.used, a.clean) = (b, l / PAGE, Bits::ZERO, Bits::ZERO);
        }
        for s in self.slots.iter_mut() {
            (s.live, s.retired, s.gen_no) = (false, false, 0);
        }
        (self.quota, self.usage) = ([0; OWNERS], [0; OWNERS + 1]);
        self.pending = [scrub::Pending::NONE; DEFERRED];
        (self.peak_total, self.peak_kernel, self.peak_owner) = (0, 0, [0; OWNERS]);
        self.kernel = Bits::ZERO;
        (self.ready, self.taken) = (true, false);
        Ok(())
    }

    /// The caller zeroed every arena page itself and wrote it back, after `configure` and before any block (#940: the
    /// kernel's boot ECC scrub, which also left no PSRAM code in either core's ICache, so an exec page needs no ICache
    /// drop either). Every page then counts as clean, and the first grants skip their zeroing. Refused once any block
    /// was granted since `configure`, even one freed again (#939): a page used since is not the scrub's.
    pub fn mark_scrubbed(&mut self) -> Result<(), Error> {
        if !self.ready || self.taken {
            return Err(Error::BadArena);
        }
        for a in self.arenas.iter_mut() {
            a.clean.set(0, a.pages, true);
        }
        Ok(())
    }

    pub fn set_quota(&mut self, owner: usize, bytes: usize) -> Result<(), Error> {
        *self.quota.get_mut(owner).ok_or(Error::BadOwner)? = bytes;
        Ok(())
    }

    pub fn usage(&self, owner: usize) -> usize {
        self.usage.get(owner).copied().unwrap_or(0)
    }

    /// A zeroed block of `len` bytes for `owner`, wherever it fits first. Dirty pages in it are zeroed first; on a
    /// zeroing failure nothing is granted.
    pub fn alloc(&mut self, owner: usize, kind: Kind, len: usize, s: &mut dyn Scrub) -> Result<(Handle, Block), Error> {
        self.app_owner(owner)?;
        let w = Want { owner, kind, req: len, len, purpose: Purpose::of_kind(kind), life: Life::Process };
        self.alloc_want(w, s)
    }

    /// `alloc` for a process, asking for `req` bytes (rounded up to a block) with a purpose and a life (#742).
    pub fn alloc_with(
        &mut self,
        owner: usize,
        kind: Kind,
        req: usize,
        purpose: Purpose,
        life: Life,
        s: &mut dyn Scrub,
    ) -> Result<(Handle, Block), Error> {
        self.app_owner(owner)?;
        let w = self.rounded(owner, kind, req, purpose, life)?;
        self.alloc_want(w, s)
    }

    /// A zeroed kernel block (#742): no quota, and a slot of the kernel's own. Never in a view (`grant` refuses it).
    pub fn alloc_kernel(
        &mut self,
        kind: Kind,
        req: usize,
        purpose: Purpose,
        life: Life,
        s: &mut dyn Scrub,
    ) -> Result<(Handle, Block), Error> {
        let w = self.rounded(KERNEL, kind, req, purpose, life)?;
        self.alloc_want(w, s)
    }

    /// `alloc_kernel` at a fixed place (#742, the kernel's `alloc_at`): `off` NAPOT-aligned, inside `kind`'s arena,
    /// `GUARD` clear of every live block.
    pub fn reserve(
        &mut self,
        kind: Kind,
        off: usize,
        req: usize,
        purpose: Purpose,
        life: Life,
        s: &mut dyn Scrub,
    ) -> Result<(Handle, Block), Error> {
        let w = self.rounded(KERNEL, kind, req, purpose, life)?;
        self.place_at(w, off, s)
    }

    /// Give a kernel block back, zeroed. No fence: no view ever held it. Returns whether the zeroing succeeded.
    pub fn free_kernel(&mut self, h: Handle, s: &mut dyn Scrub) -> Result<bool, Error> {
        let i = self.kernel_slot(h).ok_or(Error::BadHandle)?;
        Ok(self.drop_slot(i, s))
    }

    /// Give an SHM object's block back, zeroed (#792): only a live kernel block of this generation that was made for SHM
    /// (`Purpose::ShmObject`). Any other handle (stale, an app's, a bench block, one made for something else) is
    /// `BadHandle` and nothing changes, so a wrong or repeated notice from the holder hart can never free anything.
    pub fn free_shm(&mut self, h: Handle, s: &mut dyn Scrub) -> Result<bool, Error> {
        match self.kernel_block(h) {
            Some(b) if b.purpose == Purpose::ShmObject => self.free_kernel(h, s),
            _ => Err(Error::BadHandle),
        }
    }

    /// The live kernel block `h`.
    pub fn kernel_block(&self, h: Handle) -> Option<Block> {
        self.kernel_slot(h).and_then(|i| self.slots[i].get())
    }

    fn kernel_slot(&self, h: Handle) -> Option<usize> {
        let i = (h.0 & 0xFF) as usize;
        let s = self.slots.get(i)?;
        (i >= APP_BLOCKS && s.gen_no == h.0 >> 8 && s.get().is_some()).then_some(i)
    }

    /// `owner` must be a process: the kernel's blocks come from `alloc_kernel` and `reserve` only.
    fn app_owner(&self, owner: usize) -> Result<(), Error> {
        match (self.ready, owner < OWNERS) {
            (false, _) => Err(Error::NotReady),
            (_, false) => Err(Error::BadOwner),
            _ => Ok(()),
        }
    }

    /// Round `req` up to a block and check the purpose against owner and arena.
    fn rounded(&self, owner: usize, kind: Kind, req: usize, purpose: Purpose, life: Life) -> Result<Want, Error> {
        if req == 0 || req > PSRAM_BYTES {
            return Err(Error::BadSize);
        }
        if !purpose.fits(kind) || (owner < OWNERS && !purpose.for_apps()) || (owner == KERNEL && purpose.for_apps()) {
            return Err(Error::BadPurpose);
        }
        Ok(Want { owner, kind, req, len: req.next_power_of_two().max(PAGE), purpose, life })
    }

    fn alloc_want(&mut self, w: Want, s: &mut dyn Scrub) -> Result<(Handle, Block), Error> {
        let i = self.admit(w.owner, w.kind, w.len)?;
        let p = self.arenas[w.kind as usize].find(w.len / PAGE).ok_or(Error::NoSpace)?;
        self.take(i, p, w, s)
    }

    /// The zeroed block of `len` bytes at physical offset `off` for `owner` (#659: an app image linked at a fixed
    /// address; no relocation, so one live instance per image). Every rule of `alloc` holds: only the place is
    /// chosen by the caller, and it must be NAPOT-aligned, inside `kind`'s arena and `GUARD` away from every live
    /// block. While another instance of the image is live the place gets `Busy`; while only an ended instance's
    /// revoked blocks are near it (views not yet acknowledged), `InView`. Inside a link window nothing else can hold
    /// the place: first-fit `alloc` stays out of the windows.
    pub fn alloc_at(
        &mut self,
        owner: usize,
        kind: Kind,
        off: usize,
        len: usize,
        s: &mut dyn Scrub,
    ) -> Result<(Handle, Block), Error> {
        self.app_owner(owner)?;
        let w = Want { owner, kind, req: len, len, purpose: Purpose::of_kind(kind), life: Life::Process };
        self.place_at(w, off, s)
    }

    fn place_at(&mut self, w: Want, off: usize, s: &mut dyn Scrub) -> Result<(Handle, Block), Error> {
        let Want { owner, kind, len, .. } = w;
        let i = self.admit(owner, kind, len)?;
        if !off.is_multiple_of(len) {
            return Err(Error::Misaligned);
        }
        let a = &self.arenas[kind as usize];
        let n = len / PAGE;
        let p = off.checked_sub(a.base).map(|d| d / PAGE).filter(|p| p + n <= a.pages).ok_or(Error::OutOfArena)?;
        if !a.room(p, n) {
            let near = |b: &Block| b.kind == kind && b.off < off + len + GUARD && off < b.off + b.len + GUARD;
            let busy = self.slots.iter().any(|x| !x.revoked && x.get().is_some_and(|b| near(&b)));
            return Err(if busy { Error::Busy } else { Error::InView });
        }
        self.take(i, p, w, s)
    }

    /// The checks every allocation passes before its place is looked at; returns the free slot.
    fn admit(&self, owner: usize, kind: Kind, len: usize) -> Result<usize, Error> {
        if !self.ready {
            return Err(Error::NotReady);
        }
        if owner > KERNEL {
            return Err(Error::BadOwner);
        }
        let a = &self.arenas[kind as usize];
        if !len.is_power_of_two() || len < PAGE || len > a.pages * PAGE {
            return Err(Error::BadSize);
        }
        if owner < OWNERS && self.usage[owner] + len > self.quota[owner] {
            return Err(Error::Quota);
        }
        // The owner's earlier life is still being reaped (review-664 F4): a new block now would be revoked with the old
        // ones by the retried release, and the owner id would mix two lives.
        if self.slots.iter().any(|s| s.revoked && s.get().is_some_and(|b| b.owner == owner)) {
            return Err(Error::Revoked);
        }
        let limit = if owner == KERNEL { KERNEL_BLOCKS } else { OWNER_BLOCKS };
        if self.blocks().filter(|b| b.owner == owner).count() >= limit {
            return Err(Error::BlockLimit);
        }
        let range = if owner == KERNEL { APP_BLOCKS..BLOCKS } else { 0..APP_BLOCKS };
        range.into_iter().find(|&i| !self.slots[i].live && !self.slots[i].retired).ok_or(Error::NoSlot)
    }

    /// Zero the dirty pages of `p .. p + len / PAGE` in `kind`'s arena and give them to `owner` in slot `i`.
    fn take(&mut self, i: usize, p: usize, w: Want, s: &mut dyn Scrub) -> Result<(Handle, Block), Error> {
        let Want { owner, kind, req, len, purpose, life } = w;
        let n = len / PAGE;
        let a = &mut self.arenas[kind as usize];
        let mut q = p;
        while q < p + n {
            if a.clean.get(q) {
                q += 1;
                continue;
            }
            let run = (q..p + n).take_while(|&r| !a.clean.get(r)).count();
            if !s.zero(a.base + q * PAGE, run * PAGE, kind) {
                return Err(Error::Scrub);
            }
            a.clean.set(q, run, true);
            q += run;
        }
        // `clean` of a used page is never read: `drop_slot` sets it from the zeroing's result when the block is freed.
        a.used.set(p, n, true);
        self.taken = true;
        let b = Block { off: a.base + p * PAGE, len, kind, owner, req, purpose, life };
        if owner == KERNEL {
            self.kernel.set(b.off / PAGE, n, true);
        }
        self.usage[owner] += len;
        self.note_peaks(owner);
        let slot = &mut self.slots[i];
        (slot.block, slot.live, slot.revoked, slot.exposed) = (b, true, false, [0; HARTS]);
        Ok((Handle(self.slots[i].gen_no << 8 | i as u32), b))
    }

    /// Raise the peaks after `owner` took memory.
    fn note_peaks(&mut self, owner: usize) {
        self.peak_total = self.peak_total.max(self.usage.iter().sum());
        if owner == KERNEL {
            self.peak_kernel = self.peak_kernel.max(self.usage[KERNEL]);
        } else {
            self.peak_owner[owner] = self.peak_owner[owner].max(self.usage[owner]);
        }
    }

    /// Does `b` touch a kernel page?
    fn touches_kernel(&self, b: &Block) -> bool {
        self.kernel.any(b.off / PAGE, b.len / PAGE)
    }

    /// An app's block only: the kernel's go through `kernel_slot`, so no app call can reach them.
    fn lookup(&self, owner: usize, h: Handle) -> Option<usize> {
        let i = (h.0 & 0xFF) as usize;
        let s = self.slots.get(i)?;
        (owner < OWNERS && s.gen_no == h.0 >> 8 && s.get().is_some_and(|b| b.owner == owner)).then_some(i)
    }

    /// `owner`'s live, unrevoked block `h`, or None for a stale, never issued, revoked or another owner's handle. The
    /// kernel loads code only through this, never from a `Block` value it was handed (review H1).
    pub fn block(&self, owner: usize, h: Handle) -> Option<Block> {
        self.lookup(owner, h).filter(|&i| !self.slots[i].revoked).and_then(|i| self.slots[i].get())
    }

    /// Grant `owner`'s block `h` to a view that `hart` will load: its U region (`u_region`; refused with `BadHandle`
    /// if `u_region_ok` refuses it) tagged with hart, owner and a fresh sequence number. The grant exposes nothing by
    /// itself: the block is exposed once `view` builds a view with it, and dropping that view acknowledges it
    /// (`fence`). Refused for a revoked block, so once revoked, no new view can reach it.
    pub fn grant(&mut self, owner: usize, h: Handle, hart: usize) -> Result<Grant, Error> {
        let i = self.lookup(owner, h).ok_or(Error::BadHandle)?;
        if self.slots[i].revoked {
            return Err(Error::Revoked);
        }
        let block = self.slots[i].block;
        if self.touches_kernel(&block) {
            return Err(Error::KernelPage);
        }
        let region = u_region(&block);
        if !u_region_ok(&region) {
            return Err(Error::BadHandle);
        }
        if hart >= HARTS {
            return Err(Error::BadHart);
        }
        let seq = self.seq.checked_add(1).ok_or(Error::SeqExhausted)?;
        self.seq = seq;
        Ok(Grant { region, block, handle: h, tag: Tag { hart: hart as u8, owner: owner as u8, seq } })
    }

    /// The last grant sequence number issued (0: none yet).
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// May slot `i` be freed? In no view: no view holds it. In a view: only once revoked and every hart a view with
    /// it was built for acknowledged dropping the owner's views up to the tag of the newest such view, then reloading
    /// its PMP.
    fn unreachable(&self, i: usize, acks: &dyn Acks) -> bool {
        let s = &self.slots[i];
        (0..HARTS).all(|h| s.exposed[h] == 0 || (s.revoked && acks.dropped(h, s.block.owner) >= s.exposed[h]))
    }

    /// Free `owner`'s block `h` and zero it, once no view can reach it (`InView` otherwise: the block stays, revoked).
    /// The pages are free either way; if the zeroing failed they stay dirty and are zeroed before anyone gets them
    /// again. Returns whether the zeroing succeeded.
    pub fn free(&mut self, owner: usize, h: Handle, acks: &dyn Acks, s: &mut dyn Scrub) -> Result<bool, Error> {
        let i = self.lookup(owner, h).ok_or(Error::BadHandle)?;
        self.slots[i].revoked = true;
        if !self.unreachable(i, acks) {
            return Err(Error::InView);
        }
        Ok(self.drop_slot(i, s))
    }

    fn drop_slot(&mut self, i: usize, s: &mut dyn Scrub) -> bool {
        let Some(b) = self.slots[i].get() else { return true };
        self.slots[i].live = false;
        self.slots[i].gen_no += 1;
        self.slots[i].retired = self.slots[i].gen_no >= GEN_MAX;
        self.usage[b.owner] -= b.len;
        // A large block is never zeroed here (#750 L3, rev-750 L4: up to 134 ms of core 0): it waits for `scrub_some`,
        // or with the queue full stays dirty (a fallback, counted) until a start queues it or `take` zeroes it.
        let later = b.len > SCRUB_CHUNK;
        if later && !self.defer(b.off, b.len, b.kind) {
            self.scrub_fallbacks = self.scrub_fallbacks.saturating_add(1);
        }
        let a = &mut self.arenas[b.kind as usize];
        let (p, n) = ((b.off - a.base) / PAGE, b.len / PAGE);
        a.used.set(p, n, false);
        if b.owner == KERNEL {
            self.kernel.set(b.off / PAGE, n, false);
        }
        let zeroed = later || s.zero(b.off, b.len, b.kind);
        a.clean.set(p, n, zeroed && !later);
        zeroed
    }

    /// Revoke every block of `owner` (its process ended): no new grant reaches them. Idempotent.
    pub fn revoke(&mut self, owner: usize) {
        // The kernel's blocks are never revoked: nothing reaps them but `free_kernel`.
        if owner >= OWNERS {
            return;
        }
        for s in self.slots.iter_mut().filter(|s| s.get().is_some_and(|b| b.owner == owner)) {
            s.revoked = true;
        }
    }

    /// Revoke and free every block of `owner`, all or nothing: `InView` (nothing freed, all revoked) while any view
    /// may still reach one of them. Returns whether all zeroing succeeded.
    pub fn release_owner(&mut self, owner: usize, acks: &dyn Acks, s: &mut dyn Scrub) -> Result<bool, Error> {
        if owner >= OWNERS {
            return Err(Error::BadOwner);
        }
        self.revoke(owner);
        let mine = |p: &Palloc, i: usize| p.slots[i].get().is_some_and(|b| b.owner == owner);
        if (0..BLOCKS).any(|i| mine(self, i) && !self.unreachable(i, acks)) {
            return Err(Error::InView);
        }
        let mut ok = true;
        for i in 0..BLOCKS {
            if mine(self, i) {
                ok &= self.drop_slot(i, s);
            }
        }
        // The owner id is reused by the next process in the place: its peak starts from zero (#742 review L3).
        self.peak_owner[owner] = 0;
        Ok(ok)
    }

    /// The live blocks.
    pub fn blocks(&self) -> impl Iterator<Item = Block> + '_ {
        self.slots.iter().filter_map(Slot::get)
    }

    /// Whether `at` lies just below a data block of `owner`. Its stack is the lowest thing in such a block (#978), so that
    /// is where a stack that runs over goes. Any block counts, also one without a stack: `sched::in_frame` tells those apart.
    pub fn below_data(&self, owner: usize, at: usize) -> bool {
        self.blocks().any(|b| {
            b.owner == owner
                && b.kind == Kind::Data
                && (CACHED_BASE + b.off).wrapping_sub(at).wrapping_sub(1) < STACK_STEP
        })
    }

    /// Do the `len` bytes at the cached address `addr` lie wholly inside one data block that process `owner` holds for
    /// itself? Not shared memory, not code, and never the kernel's (#874: a service names memory for the kernel to read).
    pub fn owns_data(&self, owner: usize, addr: usize, len: usize) -> bool {
        let Some(off) = addr.checked_sub(CACHED_BASE) else { return false };
        let Some(end) = off.checked_add(len) else { return false };
        let own = |b: &Block| b.owner == owner && b.owner != KERNEL && b.purpose == Purpose::AppData;
        len != 0 && self.blocks().any(|b| own(&b) && b.off <= off && end <= b.off + b.len)
    }
}
/// The furthest a stack is taken to step below its block at once: twice the largest frame of the core apps (Logs, 14 KiB).
pub const STACK_STEP: usize = 32 * 1024;

/// The U region of a block: its cached-alias address, R+X for code, R+W for data. Never the uncached alias.
pub fn u_region(b: &Block) -> Region {
    let base = CACHED_BASE + b.off;
    Region { base: base as u32, end: (base + b.len) as u64, perm: if b.kind == Kind::Exec { R | X } else { R | W } }
}

/// May a U view carry `r` as PSRAM memory? Only inside the cached alias, outside the excluded range and the kernel's
/// own PSRAM (`KERNEL_PSRAM`, the display framebuffer with it, #684), and W^X; a region touching the uncached alias
/// never.
pub fn u_region_ok(r: &Region) -> bool {
    let (b, e) = (r.base as u64, r.end);
    let cached = (CACHED_BASE as u64, (CACHED_BASE + PSRAM_BYTES) as u64);
    let hole = ((CACHED_BASE + HOLE_START) as u64, (CACHED_BASE + HOLE_END) as u64);
    let uncached = (UNCACHED_BASE as u64, (UNCACHED_BASE + PSRAM_BYTES) as u64);
    let kernel = ((CACHED_BASE + KERNEL_PSRAM.0) as u64, (CACHED_BASE + KERNEL_PSRAM.0 + KERNEL_PSRAM.1) as u64);
    b < e
        && b >= cached.0
        && e <= cached.1
        && !(b < hole.1 && hole.0 < e)
        && !(b < kernel.1 && kernel.0 < e)
        && !(b < uncached.1 && uncached.0 < e)
        && r.perm & (W | X) != (W | X)
}

#[cfg(test)]
mod tests;
