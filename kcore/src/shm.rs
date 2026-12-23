//! Shared-memory objects and their windows (#626). Pure logic: the kernel (`kernel/src/shm.rs`) supplies the memory
//! (`Backing`), applies each process's windows to its PMP view (`take_dirty`, `windows_of`), and reaps dead objects.
//!
//! - **An object** is one naturally aligned block (a power of two of at least `PAGE`: one NAPOT entry) behind `Kind::Shm`
//!   handles. Every handle is one reference. The creator's handle holds REVOKE and never moves (`rights::derive`).
//! - **A window** is one of a process's four free PMP entries (`pmp::WINDOW_FIRST..`), taken by SHM_MAP and given back by
//!   SHM_UNMAP, by closing or transferring the handle it was mapped through, by revocation, and by the process's end.
//!   A process maps an object once (EBUSY), and a fifth window is ENOSPC.
//! - **Revocation** (SHM_REVOKE, or the end or close of the REVOKE handle) removes every window of the object at once.
//!   Handles and tables are per hart, so every holder is on the hart that runs the call: the kernel reloads the current
//!   process's PMP view before it returns to U (`take_dirty`), and a holder that is not running loads its view without
//!   the window at its next switch. Its handle then answers EREVOKED on SHM_MAP until closed.
//! - **Memory** goes back only when the last handle is gone (`Dead`) and the backing says nothing can reach it
//!   (`Backing::free`); until then the creator stays charged, and `reap` retries.
//! - **Quota:** the bytes of the objects a process created (rounded up to the block: the NAPOT size, not the length it
//!   asked for, which is kept as `logical`), against `Limits::shm_max`, and the same bytes in a system-wide total against
//!   `SYSTEM_MAX` (#792). Both are charged when the create begins and given back when the memory is.
//! - **A create is two steps** (#792): palloc is core 0's, so the memory comes back later than the call. `create_begin`
//!   checks, charges and reserves the object slot and the handle; `create_finish` takes the block or undoes it all. A
//!   creator that ends in between leaves an `Orphan`: its block is handed back at once when it arrives.
use crate::handles::{Handles, Obj};
use crate::pmp::{Region, R, W, WINDOWS};
use lichen_abi::calls::{prot, shm_map_needs};
use lichen_abi::err;
use lichen_abi::rights::{self, Kind};

/// Smallest block (the PMP granule at 128 B is finer; a page keeps the zeroing and the pool simple).
pub const PAGE: u32 = 4096;
/// The largest object: 16 MiB (a power of two the PMP takes as one NAPOT entry).
pub const OBJECT_MAX: u32 = 1 << 24;
/// All SHM bytes at once on one hart's objects (rounded sizes): room for a 1 MiB full-screen surface per graphical app
/// and gfx's own (#792), well inside the data arena; the last `RESERVE_BYTES` are the System's.
pub const SYSTEM_MAX: u32 = 8 << 20;
/// Objects per hart. A full table answers ENOSPC.
pub const OBJECTS: usize = 16;
/// Objects and bytes kept for System-origin creators (gfx, services, core apps): an SD or user create that would eat
/// into them fails (ENOSPC, ENOMEM) however many SD processes ask, so the system's own surfaces can always be made. The
/// bytes are capped at a quarter of the system total (`create_begin`).
pub const RESERVE_OBJECTS: usize = 4;
pub const RESERVE_BYTES: u32 = 2 << 20;
/// The largest block a System-origin process may create: bounds how long one block is being cleared (its total is its
/// grant).
pub const SYSTEM_PROC_MAX: u32 = 2 << 20;
// palloc's kernel blocks (the SHM objects' blocks) must cover the table and a few kernel blocks of the kernel's own
const _: () =
    assert!(crate::palloc::KERNEL_BLOCKS >= OBJECTS + 4, "the reserved objects could be left without a block");
/// Objects one process may create: a quarter of the table, so one app cannot take it from every other process. ENOSPC
/// past it.
pub const PER_PROC_OBJECTS: usize = 4;
const NOBODY: u8 = u8::MAX;
const NO_OBJ: u8 = u8::MAX;

/// Where the memory comes from: the kernel's pool today, palloc once SHM calls reach core 0 (#625 group b path).
pub trait Backing {
    /// A zeroed block of exactly `len` bytes (a power of two, at least `PAGE`), aligned to `len`: (token, address).
    fn alloc(&mut self, len: u32) -> Option<(u32, u32)>;
    /// Give the block (as `alloc` returned it: its token and U address, `len` bytes) back, zeroed. False: something may
    /// still reach it (or the request cannot be queued now); nothing was freed, `reap` asks again.
    fn free(&mut self, token: u32, base: u32, len: u32) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    Live,
    /// A create is in flight (core 0 has the block's allocation): charged, with its handle, but no block yet.
    Pending,
    /// The creator ended while its create was in flight: the block, when it arrives, goes straight back.
    Orphan,
    /// Revoked: no window, no new map; handles stay until closed.
    Revoked,
    /// No handle left; the block waits for `Backing::free`.
    Dead,
}

#[derive(Clone, Copy, Debug)]
struct Object {
    state: State,
    refs: u16,
    creator: u8,
    /// The NAPOT block size (what is charged) and the length the creator asked for.
    len: u32,
    logical: u32,
    base: u32,
    token: u32,
    /// While `Pending` or `Orphan`: the creator's handle value for this object.
    handle: u32,
}
const FREE: Object =
    Object { state: State::Free, refs: 0, creator: NOBODY, len: 0, logical: 0, base: 0, token: 0, handle: 0 };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Win {
    obj: u8,
    /// The handle value the window was mapped through: closing or moving that handle ends it.
    handle: u32,
    write: bool,
}
const NO_WIN: Win = Win { obj: NO_OBJ, handle: 0, write: false };

/// What a process holds, for MEMINFO and the tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Objects it created that still hold memory, and their bytes (charged against `shm_max`).
    pub objects: u8,
    pub bytes: u32,
    /// Windows it has mapped and their bytes.
    pub windows: u8,
    pub mapped: u32,
}

/// Where a process's SHM objects come from, by what the image has and the hart the call runs on (#792 rev-792c L1): hart
/// 1's are palloc's (asked of core 0) when the image has that path, hart 0's are the static pool when the image has one,
/// and everything else is unsupported (ENOSYS). The pool is hart 0's alone: hart 1 never touches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Palloc,
    Pool,
    Unsupported,
}

pub const fn source(palloc_built: bool, pool_built: bool, hart: usize) -> Source {
    if palloc_built && hart == 1 {
        Source::Palloc
    } else if pool_built && hart == 0 {
        Source::Pool
    } else {
        Source::Unsupported
    }
}

/// What core 1 does with an SHM_CREATE answer (#792 rev-792c L2): `creating` a create of that place is in flight,
/// `matched` is `Calls::finish`'s verdict (`Some(live)`: its sequence matched, a live caller or an ended one's lent
/// slot), `res` the answer's result (0: a block came).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answered {
    /// Finish the create (the caller is `live`, or ended).
    Finish { live: bool },
    /// A stale reply for another call: counted, nothing finished, no block in it.
    Stale,
    /// A block came for no create (a late answer, or one whose sequence is not the create's): give it back.
    Stray,
}

pub const fn answered(creating: bool, matched: Option<bool>, res: isize) -> Answered {
    match (creating, matched) {
        (true, Some(live)) => Answered::Finish { live },
        _ if res == 0 => Answered::Stray,
        _ => Answered::Stale,
    }
}

/// A create that passed its checks (`Shm::create_begin`): the block size to get (a power of two, aligned to itself),
/// and the creator's handle, which `create_finish` returns when the block arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Begun {
    pub size: u32,
    pub handle: isize,
}

/// What `Shm::create_finish` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// The object lives; the handle value to return to the creator.
    Created(isize),
    /// No block: the errno for the creator (handle and charge undone).
    Failed(isize),
    /// The creator ended first: its block, if one came, is a dead object now and the normal reap gives it back.
    Gone,
    /// An answer for a create nobody waits for (cannot happen): the block must go back at once.
    Stray(u32),
}

/// One hart's shared-memory objects and the windows of its `P` processes.
pub struct Shm<const P: usize> {
    obj: [Object; OBJECTS],
    win: [[Win; WINDOWS]; P],
    /// Bytes charged to each creator.
    charged: [u32; P],
    /// Bytes charged to every object that still holds (or awaits) memory.
    total: u32,
    /// Processes whose windows changed since `take_dirty` (bit p).
    dirty: u32,
}

impl<const P: usize> Default for Shm<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const P: usize> Shm<P> {
    const _FITS: () = assert!(P <= 32 && P < NOBODY as usize, "the dirty mask is 32 bits, NOBODY is 255");

    pub const fn new() -> Self {
        Self { obj: [FREE; OBJECTS], win: [[NO_WIN; WINDOWS]; P], charged: [0; P], total: 0, dirty: 0 }
    }

    /// `new()` written into `p` field by field (no table on a stack, as `Objects::init_at`).
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it.
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut as at;
        // SAFETY: every write goes to one field or one element of an array field of `*p` (caller's contract).
        unsafe {
            let o = at!((*p).obj).cast::<Object>();
            (0..OBJECTS).for_each(|i| o.add(i).write(FREE));
            let w = at!((*p).win).cast::<[Win; WINDOWS]>();
            (0..P).for_each(|i| w.add(i).write([NO_WIN; WINDOWS]));
            let c = at!((*p).charged).cast::<u32>();
            (0..P).for_each(|i| c.add(i).write(0));
            at!((*p).total).write(0);
            at!((*p).dirty).write(0);
        }
    }

    /// SHM_CREATE(len) for `owner`, whose quota is `max` bytes, in one step: `create_begin`, the backing's block,
    /// `create_finish`. For a backing that answers at once (the host tests, qemu-virt's static pool).
    pub fn create(&mut self, owner: usize, len: u32, max: u32, b: &mut impl Backing, h: &mut Handles<P>) -> isize {
        let begun = match self.create_begin(owner, len, max, SYSTEM_MAX, true, h) {
            Ok(x) => x,
            Err(e) => return e,
        };
        let got = b.alloc(begun.size).ok_or(err::ENOMEM);
        match self.create_finish(owner, got, h) {
            Finish::Created(v) => v,
            Finish::Failed(e) => e,
            // the creator cannot end between two lines of one call
            Finish::Gone | Finish::Stray(_) => err::EINVAL,
        }
    }

    /// The first half of SHM_CREATE: EINVAL for an empty or absurd length (past `OBJECT_MAX`), ENOMEM past the creator's
    /// quota `max` or the system total `sys_max` (both on the rounded block size), ENOSPC when the object table or
    /// the creator's share of it is full, EMFILE when the handle table is. On success the object is `Pending`, charged,
    /// with its handle (a call in flight returns it only at `create_finish`); on any error nothing is left.
    pub fn create_begin(
        &mut self,
        owner: usize,
        len: u32,
        max: u32,
        sys_max: u32,
        system: bool,
        h: &mut Handles<P>,
    ) -> Result<Begun, isize> {
        if owner >= P || len == 0 || len > OBJECT_MAX {
            return Err(err::EINVAL);
        }
        // everyone is held to its grant; a System-origin creator's blocks also to its ceiling (bounds one block's
        // inline zeroing, not the total: gfx makes a surface per core app); only the System may eat into what it keeps
        // (`RESERVE_*`)
        if system && len.next_power_of_two().max(PAGE) > SYSTEM_PROC_MAX {
            return Err(err::ENOMEM);
        }
        let (room, slots) = if system {
            (sys_max, OBJECTS)
        } else {
            (sys_max - RESERVE_BYTES.min(sys_max / 4), OBJECTS - RESERVE_OBJECTS)
        };
        if self.creating(owner).is_some() {
            // one create in flight per process: its call blocks the caller, so this cannot happen
            return Err(err::EBUSY);
        }
        let size = len.next_power_of_two().max(PAGE);
        if self.charged[owner].saturating_add(size) > max || self.total.saturating_add(size) > room {
            return Err(err::ENOMEM);
        }
        if self.obj.iter().filter(|o| o.state != State::Free && o.creator as usize == owner).count() >= PER_PROC_OBJECTS
        {
            return Err(err::ENOSPC);
        }
        if self.live() >= slots {
            return Err(err::ENOSPC);
        }
        let Some(i) = self.obj.iter().position(|o| o.state == State::Free) else { return Err(err::ENOSPC) };
        let v = h.create(owner, Kind::Shm, Kind::Shm.create(), i as u16);
        if v < 0 {
            return Err(v);
        }
        self.obj[i] = Object {
            state: State::Pending,
            refs: 1,
            creator: owner as u8,
            len: size,
            logical: len,
            base: 0,
            token: 0,
            handle: v as u32,
        };
        self.charged[owner] += size;
        self.total += size;
        Ok(Begun { size, handle: v })
    }

    /// The object `owner` has a create in flight for (`Pending` or `Orphan`).
    pub fn creating(&self, owner: usize) -> Option<usize> {
        self.obj.iter().position(|o| matches!(o.state, State::Pending | State::Orphan) && o.creator as usize == owner)
    }

    /// The second half: the backing's answer for `owner`'s create. `Ok((token, base))` is the block (`size` bytes,
    /// aligned to it, zeroed), an `Err` is why there is none. A live creator gets its handle (`Created`) or the error
    /// with everything undone (`Failed`); an ended creator's block must be given back by the caller (`Orphaned`).
    pub fn create_finish(&mut self, owner: usize, got: Result<(u32, u32), isize>, h: &mut Handles<P>) -> Finish {
        let Some(i) = self.creating(owner) else {
            // no create is waiting for this answer: a block, if any, goes back
            return match got {
                Ok((token, _)) => Finish::Stray(token),
                Err(e) => Finish::Failed(e),
            };
        };
        let o = self.obj[i];
        // The creator's charge comes off only while the creator is the process that made the object (`Pending`): an
        // `Orphan`'s creator ended, `release_proc` zeroed its charge, and the place may hold a new process by now, whose
        // charge must not be touched. Only the system total follows an orphan's block.
        let undo = |s: &mut Self, own: bool| {
            if own {
                s.charged[owner] = s.charged[owner].saturating_sub(o.len);
            }
            s.total = s.total.saturating_sub(o.len);
            s.obj[i] = FREE;
        };
        match (o.state, got) {
            (State::Pending, Ok((token, base))) => {
                self.obj[i].state = State::Live;
                self.obj[i].token = token;
                self.obj[i].base = base;
                self.obj[i].handle = 0;
                Finish::Created(o.handle as isize)
            }
            (State::Pending, Err(e)) => {
                // the handle was made by `create_begin`: it goes (its reference with it)
                h.remove(owner, o.handle as usize);
                undo(self, true);
                Finish::Failed(e)
            }
            (_, Ok((token, base))) => {
                // The creator's handle went with its process: nobody holds the object, so it is dead at once. It keeps
                // its place in the system total until the memory is back (`reap`), like any object whose last handle
                // closed, and it belongs to nobody: no process's charge follows it.
                let d = &mut self.obj[i];
                (d.state, d.creator, d.token, d.base, d.handle) = (State::Dead, NOBODY, token, base, 0);
                Finish::Gone
            }
            (_, Err(_)) => {
                undo(self, false);
                Finish::Gone
            }
        }
    }

    /// One more handle names object `i` (a dup, or a transfer's new handle).
    pub fn acquire(&mut self, i: u16) {
        if let Some(o) = self.obj.get_mut(i as usize) {
            o.refs += 1;
        }
    }

    /// A handle naming `o` is gone (its window was taken by `handle_gone`). The REVOKE handle going revokes the object
    /// for everyone; the last handle makes the block ready to be given back.
    pub fn release(&mut self, o: Obj) {
        let i = o.object as usize;
        if i >= OBJECTS {
            return;
        }
        if o.rights & rights::REVOKE != 0 {
            self.revoke_idx(i);
        }
        let s = &mut self.obj[i];
        s.refs = s.refs.saturating_sub(1);
        if s.refs == 0 && s.state == State::Pending {
            // the creator's end closed the handle of a create still in flight
            s.state = State::Orphan;
        } else if s.refs == 0 && !matches!(s.state, State::Free | State::Orphan) {
            s.state = State::Dead;
        }
    }

    /// `owner`'s handle `hv` is closed or moved: a window mapped through it goes.
    pub fn handle_gone(&mut self, owner: usize, hv: u32) {
        if let Some(w) = self.win.get_mut(owner).and_then(|w| w.iter_mut().find(|w| w.obj != NO_OBJ && w.handle == hv))
        {
            *w = NO_WIN;
            self.dirty |= 1 << owner;
        }
    }

    /// SHM_MAP(h, prot): the address of the window. `o` is the checked handle (MAP and READ), `hv` its value.
    /// EINVAL for a bad prot, EPERM when WRITE is asked without the right, EREVOKED for a revoked object, EBUSY when
    /// `owner` already maps the object, ENOSPC when all four windows are taken.
    pub fn map(&mut self, owner: usize, o: Obj, hv: u32, p: u32) -> isize {
        let need = match shm_map_needs(p) {
            Ok(n) => n,
            Err(e) => return e,
        };
        if !rights::allows(o.rights, need) {
            return err::EPERM;
        }
        let Some(s) = self.obj.get(o.object as usize) else { return err::EBADF };
        match s.state {
            State::Live => {}
            State::Revoked => return err::EREVOKED,
            _ => return err::EBADF,
        }
        let Some(wins) = self.win.get_mut(owner) else { return err::EINVAL };
        if wins.iter().any(|w| w.obj as u16 == o.object) {
            return err::EBUSY;
        }
        let Some(slot) = wins.iter_mut().find(|w| w.obj == NO_OBJ) else { return err::ENOSPC };
        *slot = Win { obj: o.object as u8, handle: hv, write: p & prot::WRITE != 0 };
        self.dirty |= 1 << owner;
        s.base as isize
    }

    /// References on object `i` (one per handle or message in flight), for the leak checks.
    pub fn refs(&self, i: u16) -> u16 {
        self.obj.get(i as usize).map_or(0, |o| o.refs)
    }

    /// The mapped length of the object `o` names (SHM_MAP's a1: the whole block, which the window covers), 0 for a stale one.
    pub fn len_of(&self, o: Obj) -> u32 {
        self.obj.get(o.object as usize).map_or(0, |s| s.len)
    }

    /// The length the creator asked for (at most `len_of`), 0 for a stale object.
    pub fn logical_of(&self, o: Obj) -> u32 {
        self.obj.get(o.object as usize).map_or(0, |s| s.logical)
    }

    /// Bytes charged to every object that holds or awaits memory (the system total).
    pub const fn total(&self) -> u32 {
        self.total
    }

    /// SHM_UNMAP: EINVAL when `owner` has no window on the object.
    pub fn unmap(&mut self, owner: usize, o: Obj) -> isize {
        let Some(w) = self.win.get_mut(owner).and_then(|w| w.iter_mut().find(|w| w.obj as u16 == o.object)) else {
            return err::EINVAL;
        };
        *w = NO_WIN;
        self.dirty |= 1 << owner;
        0
    }

    /// SHM_REVOKE: every window of the object goes now, in every process; later maps answer EREVOKED. Idempotent.
    pub fn revoke(&mut self, o: Obj) -> isize {
        self.revoke_idx(o.object as usize);
        0
    }

    fn revoke_idx(&mut self, i: usize) {
        let Some(s) = self.obj.get_mut(i) else { return };
        if s.state == State::Live {
            s.state = State::Revoked;
        }
        for (p, wins) in self.win.iter_mut().enumerate() {
            for w in wins.iter_mut().filter(|w| w.obj as usize == i) {
                *w = NO_WIN;
                self.dirty |= 1 << p;
            }
        }
    }

    /// Process `p` ended (after its handles were released): no window, no charge. What it created stays until the
    /// last handle goes, charged to nobody, because the place's next process must start from zero.
    pub fn release_proc(&mut self, p: usize) {
        let Some(wins) = self.win.get_mut(p) else { return };
        // a process without windows has no view to rebuild: its end costs the PMP planner nothing (bench: +10 us)
        if wins.iter().any(|w| w.obj != NO_OBJ) {
            *wins = [NO_WIN; WINDOWS];
            self.dirty |= 1 << p;
        }
        self.charged[p] = 0;
        // (a create in flight keeps its creator: its answer is matched to it, and the place is lent until then)
        let ended = |o: &&mut Object| o.creator as usize == p && !matches!(o.state, State::Pending | State::Orphan);
        self.obj.iter_mut().filter(ended).for_each(|o| o.creator = NOBODY);
    }

    /// The processes whose windows changed since the last call (bit p): the kernel rebuilds their views.
    pub fn take_dirty(&mut self) -> u32 {
        core::mem::take(&mut self.dirty)
    }

    /// Process `p`'s windows as PMP regions (entries 4-7, by window slot).
    pub fn windows_of(&self, p: usize) -> [Option<Region>; WINDOWS] {
        let mut out = [None; WINDOWS];
        let Some(wins) = self.win.get(p) else { return out };
        for (r, w) in out.iter_mut().zip(wins) {
            if let Some(o) = self.obj.get(w.obj as usize).filter(|o| w.obj != NO_OBJ && o.state == State::Live) {
                *r = Some(Region {
                    base: o.base,
                    end: o.base as u64 + o.len as u64,
                    perm: if w.write { R | W } else { R },
                });
            }
        }
        out
    }

    /// Dead objects are waiting for their memory to be given back.
    pub fn pending(&self) -> bool {
        self.obj.iter().any(|o| o.state == State::Dead)
    }

    /// Give back every dead object the backing can free now; the creator's charge ends with the memory. Returns how
    /// many were freed.
    pub fn reap(&mut self, b: &mut impl Backing) -> usize {
        let mut n = 0;
        for o in self.obj.iter_mut().filter(|o| o.state == State::Dead) {
            if b.free(o.token, o.base, o.len) {
                if let Some(c) = self.charged.get_mut(o.creator as usize) {
                    *c = c.saturating_sub(o.len);
                }
                self.total = self.total.saturating_sub(o.len);
                *o = FREE;
                n += 1;
            }
        }
        n
    }

    pub fn usage(&self, p: usize) -> Usage {
        let mut u = Usage::default();
        for o in self.obj.iter().filter(|o| o.state != State::Free && o.creator as usize == p) {
            (u.objects, u.bytes) = (u.objects + 1, u.bytes + o.len);
        }
        for w in self.win.get(p).into_iter().flatten().filter(|w| w.obj != NO_OBJ) {
            (u.windows, u.mapped) = (u.windows + 1, u.mapped + self.obj[w.obj as usize].len);
        }
        u
    }

    /// Objects not free, for the leak checks.
    pub fn live(&self) -> usize {
        self.obj.iter().filter(|o| o.state != State::Free).count()
    }
}

/// A naturally aligned power-of-two block allocator over `pages` pages at `base` (a multiple of the pool's size),
/// pure bookkeeping: the kernel's `Backing` zeroes. First fit by size class, `pages` at most 32.
#[derive(Clone, Copy, Debug)]
pub struct Pool {
    base: u32,
    pages: u32,
    used: u32,
}

impl Pool {
    /// `pages` pages from `base`. None unless `pages` is a power of two up to 32 and `base` is aligned to the pool.
    pub const fn new(base: u32, pages: u32) -> Option<Pool> {
        if pages == 0 || pages > 32 || !pages.is_power_of_two() || !base.is_multiple_of(pages * PAGE) {
            return None;
        }
        Some(Pool { base, pages, used: 0 })
    }
    /// A block of `len` bytes: its address, or None (not a power of two of at least a page, too big, or no room).
    pub fn alloc(&mut self, len: u32) -> Option<u32> {
        if !len.is_power_of_two() || len < PAGE || len / PAGE > self.pages {
            return None;
        }
        let n = len / PAGE;
        let mask = if n == 32 { u32::MAX } else { (1u32 << n) - 1 };
        let at = (0..self.pages).step_by(n as usize).find(|&p| self.used & (mask << p) == 0)?;
        self.used |= mask << at;
        Some(self.base + at * PAGE)
    }
    /// Return the block at `addr` of `len` bytes (as `alloc` gave it).
    pub fn free(&mut self, addr: u32, len: u32) {
        let (n, at) = (len / PAGE, addr.wrapping_sub(self.base) / PAGE);
        if len.is_power_of_two() && len >= PAGE && at + n <= self.pages {
            self.used &= !(if n == 32 { u32::MAX } else { ((1u32 << n) - 1) << at });
        }
    }
    pub fn free_bytes(&self) -> u32 {
        (self.pages - self.used.count_ones()) * PAGE
    }
}

#[cfg(test)]
mod tests;
