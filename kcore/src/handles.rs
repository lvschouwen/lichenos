//! The handle table (#624 decision 4; #625 badges and `remove` for the object references): one table of `PER_APP` entries per process, each holding the kind, the rights
//! and the kernel object a handle names. A handle's value is gen << 8 | index, meaningful only in the process that
//! holds it: its kind and rights live here, never in the number, so an app cannot forge rights by changing bits.
//! Closing a handle, or its owner's end, moves the entry's generation on, so stale copies fail.
//!
//! Each process's table is its own, so 32 handles per process fit every process at once (the shared 40-entry table
//! before #624 needed SLOTS >= MAX_PROCS * PER_APP, which 32 per app would put past the 8-bit index). How many a
//! process may hold is its quota (`set_limit`, from `manifest::effective_limits`), at most PER_APP.
use lichen_abi::err;
use lichen_abi::rights::{self, Kind};
use lichen_abi::wire::WireEnum;

/// Entries per process: the most any manifest may ask for (`manifest::HANDLES_MAX`).
pub const PER_APP: usize = lichen_abi::manifest::HANDLES_MAX as usize;
const _: () = assert!(PER_APP <= 256, "the index must fit a handle's low 8 bits");

/// What a valid handle names: checked against the call's needs before anything else (`syscall::gate`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obj {
    pub kind: Kind,
    pub rights: u32,
    /// The kernel object's index in its kind's pool (0 for a Legacy handle).
    pub object: u16,
    /// An endpoint handle's connection id (#625): kernel-assigned, never reused during a boot; 0 for other kinds.
    pub badge: u32,
}

/// 12 bytes: two harts carry MAX_PROCS * PER_APP of these.
#[derive(Clone, Copy)]
struct Entry {
    gen_no: u16,
    /// `Kind` as its wire number; 0 = free.
    kind: u8,
    rights: u16,
    object: u16,
    badge: u32,
}
const FREE: Entry = Entry { gen_no: 1, kind: 0, rights: 0, object: 0, badge: 0 };

/// The handle tables of `N` processes (one hart's).
pub struct Handles<const N: usize> {
    t: [[Entry; PER_APP]; N],
    /// Each process's quota (0 until its loader sets it: a process nobody gave a quota holds nothing).
    limit: [u8; N],
}

impl<const N: usize> Handles<N> {
    pub const fn new() -> Self {
        Self { t: [[FREE; PER_APP]; N], limit: [0; N] }
    }

    /// `new()` written straight into `p`, one process's table at a time: the kernel's tables (2.5 KB per hart) are
    /// never built on a stack (rev-624d H1).
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it. What it held is overwritten, not
    /// dropped (nothing here needs a drop).
    pub unsafe fn init_at(p: *mut Self) {
        unsafe {
            let t = core::ptr::addr_of_mut!((*p).t).cast::<[Entry; PER_APP]>();
            for o in 0..N {
                // SAFETY: o < N rows of the array `t` points at (caller's contract for `p`).
                t.add(o).write([FREE; PER_APP]);
            }
            // SAFETY: as above.
            core::ptr::addr_of_mut!((*p).limit).write([0; N]);
        }
    }

    /// `owner` may hold at most `n` handles (cut to PER_APP). Set at load, before the process runs.
    pub fn set_limit(&mut self, owner: usize, n: usize) {
        if let Some(l) = self.limit.get_mut(owner) {
            *l = n.min(PER_APP) as u8;
        }
    }

    #[cfg(test)]
    fn gen_of(&self, owner: usize, i: u8) -> usize {
        self.t[owner][i as usize].gen_no as usize
    }

    pub fn count(&self, owner: usize) -> usize {
        self.t.get(owner).map_or(0, |t| t.iter().filter(|e| e.kind != 0).count())
    }

    /// A new handle for `owner` naming `object` of `kind` with `rights` (cut to what `kind` can hold), or EMFILE when
    /// the owner is at its quota.
    pub fn create(&mut self, owner: usize, kind: Kind, rights: u32, object: u16) -> isize {
        self.create_badged(owner, kind, rights, object, 0)
    }

    /// `create` with an endpoint handle's connection id (`Obj::badge`).
    pub fn create_badged(&mut self, owner: usize, kind: Kind, rights: u32, object: u16, badge: u32) -> isize {
        if owner >= N || self.count(owner) >= self.limit[owner] as usize {
            return err::EMFILE;
        }
        let t = &mut self.t[owner];
        match t.iter().position(|e| e.kind == 0) {
            Some(i) => {
                let e = &mut t[i];
                (e.kind, e.rights, e.object, e.badge) = (kind as u8, (rights & kind.valid()) as u16, object, badge);
                ((e.gen_no as usize) << 8 | i) as isize
            }
            None => err::EMFILE,
        }
    }

    /// v1's HANDLE_OPEN: a Legacy handle (no object, no rights).
    pub fn open(&mut self, owner: usize) -> isize {
        self.create(owner, Kind::Legacy, rights::NONE, 0)
    }

    fn index(&self, owner: usize, h: usize) -> Option<usize> {
        let (i, gen_no) = (h & 0xFF, h >> 8);
        let e = self.t.get(owner)?.get(i)?;
        (e.kind != 0 && gen_no == e.gen_no as usize).then_some(i)
    }

    /// What `owner`'s handle `h` names; None for a value that is not one of its live handles.
    pub fn get(&self, owner: usize, h: usize) -> Option<Obj> {
        let e = self.t.get(owner)?[self.index(owner, h)?];
        Some(Obj { kind: Kind::from_u8(e.kind)?, rights: e.rights as u32, object: e.object, badge: e.badge })
    }

    /// The check every handle argument gets (`calls::HandleArg`): EBADF unless `h` is a live handle of `owner` of
    /// `kind` (None: any), then EPERM unless it holds all of `needs`.
    pub fn check(&self, owner: usize, h: usize, kind: Option<Kind>, needs: u32) -> Result<Obj, isize> {
        let o = self.get(owner, h).ok_or(err::EBADF)?;
        if kind.is_some_and(|k| k != o.kind) {
            return Err(err::EBADF);
        }
        if !rights::allows(o.rights, needs) {
            return Err(err::EPERM);
        }
        Ok(o)
    }

    pub fn close(&mut self, owner: usize, h: usize) -> isize {
        match self.remove(owner, h) {
            Some(_) => 0,
            None => err::EBADF,
        }
    }

    /// Retire `owner`'s handle `h` and return what it named (the caller drops its reference, `objects`); None for a
    /// value that is not one of its live handles.
    pub fn remove(&mut self, owner: usize, h: usize) -> Option<Obj> {
        let o = self.get(owner, h)?;
        let i = self.index(owner, h)?;
        retire(&mut self.t[owner][i]);
        Some(o)
    }

    /// The owner ended: every handle it held goes, and its quota with it.
    pub fn release_owner(&mut self, owner: usize) {
        self.release_owner_with(owner, |_| {});
    }

    /// `release_owner`, handing `each` what every live handle named before it is retired (its object reference).
    pub fn release_owner_with(&mut self, owner: usize, mut each: impl FnMut(Obj)) {
        let Some(t) = self.t.get_mut(owner) else { return };
        for e in t.iter_mut().filter(|e| e.kind != 0) {
            if let Some(kind) = Kind::from_u8(e.kind) {
                each(Obj { kind, rights: e.rights as u32, object: e.object, badge: e.badge });
            }
            retire(e);
        }
        self.limit[owner] = 0;
    }

    pub fn first_of(&self, owner: usize) -> Option<usize> {
        let t = self.t.get(owner)?;
        t.iter().position(|e| e.kind != 0 && e.kind != RESERVED).map(|i| (t[i].gen_no as usize) << 8 | i)
    }

    /// What every live handle of `owner` names (leak checks: each is one reference).
    pub fn entries(&self, owner: usize) -> impl Iterator<Item = Obj> + '_ {
        self.t.get(owner).into_iter().flatten().filter_map(|e| {
            Some(Obj { kind: Kind::from_u8(e.kind)?, rights: e.rights as u32, object: e.object, badge: e.badge })
        })
    }

    // ---- reservations (#625 group b): an IPC commit can never fail for want of a slot ----

    /// Take a free entry of `owner` for a handle that may arrive later (a receive's, or a connection's): counted
    /// against the quota, never a handle (`get` answers None for it). None when the owner is at its quota.
    pub fn reserve(&mut self, owner: usize) -> Option<u8> {
        if owner >= N || self.count(owner) >= self.limit[owner] as usize {
            return None;
        }
        let i = self.t[owner].iter().position(|e| e.kind == 0)?;
        self.t[owner][i].kind = RESERVED;
        Some(i as u8)
    }

    /// Lend `owner`'s handle `h` to an IPC move: what it names comes back, and its entry turns into a reservation that
    /// keeps its generation. While lent the value is no handle (`get` answers None for a reservation); if the move is
    /// refused the handle comes back into the same slot with the same value (`fill`), the one the app still holds; if
    /// it is consumed the reservation goes (`unreserve`) and the generation moves on.
    pub fn lend(&mut self, owner: usize, h: usize) -> Option<(Obj, u8)> {
        let o = self.get(owner, h)?;
        let i = self.index(owner, h)?;
        self.t[owner][i].kind = RESERVED;
        Some((o, i as u8))
    }

    /// Turn `owner`'s reservation `i` into a handle: its value, or EBADF if `i` is not a reservation of `owner`.
    pub fn fill(&mut self, owner: usize, i: u8, kind: Kind, rights: u32, object: u16, badge: u32) -> isize {
        let Some(e) = self.t.get_mut(owner).and_then(|t| t.get_mut(i as usize)) else { return err::EBADF };
        if e.kind != RESERVED {
            return err::EBADF;
        }
        (e.kind, e.rights, e.object, e.badge) = (kind as u8, (rights & kind.valid()) as u16, object, badge);
        ((e.gen_no as usize) << 8 | i as usize) as isize
    }

    /// Give `owner`'s reservation `i` back (nothing came for it).
    pub fn unreserve(&mut self, owner: usize, i: u8) {
        if let Some(e) = self.t.get_mut(owner).and_then(|t| t.get_mut(i as usize))
            && e.kind == RESERVED
        {
            retire(e);
        }
    }

    pub fn is_reserved(&self, owner: usize, i: u8) -> bool {
        self.t.get(owner).and_then(|t| t.get(i as usize)).is_some_and(|e| e.kind == RESERVED)
    }
}

/// An entry held for a handle that may arrive (`reserve`, `lend`): not free, not a handle.
const RESERVED: u8 = u8::MAX;

/// Free the entry and move its generation on (never 0), so every copy of the old value fails.
fn retire(e: &mut Entry) {
    *e = Entry { gen_no: e.gen_no.wrapping_add(1).max(1), ..FREE };
}

impl<const N: usize> Default for Handles<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use lichen_abi::rights::{DUP, SEND, SIGNAL, WAIT};
    use proptest::prelude::*;

    fn table() -> Handles<4> {
        let mut h = Handles::new();
        (0..4).for_each(|o| h.set_limit(o, PER_APP));
        h
    }

    #[test]
    fn open_check_close() {
        let mut h = table();
        let a = h.open(0) as usize;
        assert!(h.check(0, a, Some(Kind::Legacy), 0).is_ok());
        assert_eq!(h.check(1, a, None, 0), Err(err::EBADF), "another owner cannot use it");
        assert_eq!(h.close(0, a), 0);
        assert_eq!(h.check(0, a, None, 0), Err(err::EBADF), "stale after close");
        assert_eq!(h.close(0, a), err::EBADF);
    }

    #[test]
    fn entries_hold_kind_rights_and_object() {
        let mut h = table();
        let n = h.create(2, Kind::Notify, SIGNAL | WAIT | SEND, 7) as usize;
        // SEND is not a Notify right: never stored
        assert_eq!(h.get(2, n), Some(Obj { kind: Kind::Notify, rights: SIGNAL | WAIT, object: 7, badge: 0 }));
        let e = h.create_badged(2, Kind::Endpoint, SEND, 3, 99) as usize;
        assert_eq!(h.get(2, e).map(|o| o.badge), Some(99));
        assert_eq!(h.remove(2, e).map(|o| (o.kind, o.object)), Some((Kind::Endpoint, 3)));
        assert_eq!(h.remove(2, e), None, "removed once");
        assert!(h.check(2, n, Some(Kind::Notify), SIGNAL).is_ok());
        assert_eq!(h.check(2, n, Some(Kind::Endpoint), 0), Err(err::EBADF), "wrong kind");
        assert_eq!(h.check(2, n, None, DUP), Err(err::EPERM), "missing right");
        assert_eq!(h.check(2, n, None, SIGNAL | DUP), Err(err::EPERM), "needs all of them");
    }

    /// #624 decision 4: 32 per process, every process at once.
    #[test]
    fn thirty_two_each_for_every_process() {
        let mut h = table();
        for o in 0..4 {
            for _ in 0..PER_APP {
                assert!(h.open(o) > 0);
            }
            assert_eq!(h.open(o), err::EMFILE);
        }
        assert_eq!(PER_APP, 32);
        assert_eq!(h.open(4), err::EMFILE, "no such owner");
    }

    #[test]
    fn the_quota_is_the_limit() {
        let mut h: Handles<2> = Handles::new();
        assert_eq!(h.open(0), err::EMFILE, "no quota set: nothing");
        h.set_limit(0, 16);
        for _ in 0..16 {
            assert!(h.open(0) > 0);
        }
        assert_eq!(h.open(0), err::EMFILE);
        h.set_limit(1, 1000);
        assert_eq!((0..40).filter(|_| h.open(1) > 0).count(), PER_APP, "cut to PER_APP");
        h.release_owner(0);
        assert_eq!(h.open(0), err::EMFILE, "the quota goes with the owner");
    }

    #[test]
    fn init_at_is_new() {
        let mut h = table();
        let a = h.open(1) as usize;
        // SAFETY: `h` is a valid, exclusive table.
        unsafe { Handles::init_at(&mut h) };
        assert_eq!(h.check(1, a, None, 0), Err(err::EBADF));
        assert_eq!(h.open(1), err::EMFILE, "quotas back to none");
        let mut m = core::mem::MaybeUninit::<Handles<4>>::uninit();
        // SAFETY: the MaybeUninit's storage is valid for writes; it is initialised afterwards.
        let mut fresh = unsafe {
            Handles::init_at(m.as_mut_ptr());
            m.assume_init()
        };
        fresh.set_limit(2, 1);
        assert_eq!(fresh.open(2), 1 << 8, "generation 1, index 0, as `new`");
        assert_eq!(fresh.count(0), 0);
    }

    /// #625 group b: a reservation is counted, is never a handle, and turns into one only through `fill`.
    #[test]
    fn reservations_hold_a_slot() {
        let mut h: Handles<2> = Handles::new();
        h.set_limit(0, 2);
        let a = h.open(0) as usize;
        let r = h.reserve(0).unwrap();
        assert_eq!(h.reserve(0), None, "at the quota: the reservation counts");
        assert_eq!(h.open(0), err::EMFILE);
        assert_eq!(h.first_of(0), Some(a), "a reservation is not a handle");
        let v = h.gen_of(0, r) << 8 | r as usize;
        assert_eq!(h.get(0, v), None);
        assert_eq!(h.close(0, v), err::EBADF);
        let f = h.fill(0, r, Kind::Notify, SIGNAL, 3, 0);
        assert!(f > 0 && h.check(0, f as usize, Some(Kind::Notify), SIGNAL).is_ok());
        assert_eq!(h.fill(0, r, Kind::Notify, SIGNAL, 3, 0), err::EBADF, "filled once");
        // lend: no handle while lent, the slot stays held, and a refused move gives back the very same value
        let (o, i) = h.lend(0, a).unwrap();
        assert_eq!(o.kind, Kind::Legacy);
        assert_eq!(h.get(0, a), None);
        assert_eq!(h.close(0, a), err::EBADF, "not closable while lent");
        assert_eq!(h.open(0), err::EMFILE, "the lent slot still counts");
        let back = h.fill(0, i, o.kind, o.rights, o.object, o.badge);
        assert_eq!(back as usize, a, "the value the app still holds");
        // consumed: the reservation goes and the old value is stale for good
        let (_, i) = h.lend(0, a).unwrap();
        h.unreserve(0, i);
        assert_eq!(h.get(0, a), None);
        let again = h.open(0);
        assert!(again > 0 && again as usize != a, "a new value for the slot");
        h.close(0, again as usize);
        let back = h.open(0);
        let r2 = {
            h.close(0, back as usize);
            h.reserve(0).unwrap()
        };
        h.unreserve(0, r2);
        assert!(!h.is_reserved(0, r2));
        assert!(h.open(0) > 0);
        h.release_owner(0);
        assert_eq!(h.count(0), 0);
    }

    #[test]
    fn release_owner_invalidates_copies() {
        let mut h = table();
        let a = h.open(3) as usize;
        h.create(3, Kind::Notify, SIGNAL, 4);
        let mut seen = std::vec::Vec::new();
        h.release_owner_with(3, |o| seen.push((o.kind, o.object)));
        assert_eq!(seen, [(Kind::Legacy, 0), (Kind::Notify, 4)], "every live handle, once");
        assert_eq!(h.check(3, a, None, 0), Err(err::EBADF));
        assert_eq!(h.first_of(3), None);
    }

    #[test]
    fn forged_values_fail() {
        let h = table();
        for v in [0usize, 0xFF, 0x0100_0000, usize::MAX] {
            assert_eq!(h.check(0, v, None, 0), Err(err::EBADF));
        }
        // an owner past the table is nobody, never a panic
        let mut h = table();
        let a = h.open(0) as usize;
        for o in [4, usize::MAX] {
            assert_eq!(h.get(o, a), None);
            assert_eq!(h.check(o, a, None, 0), Err(err::EBADF));
            assert_eq!(h.close(o, a), err::EBADF);
            h.release_owner(o);
            h.set_limit(o, 1);
            assert_eq!(h.count(o), 0);
        }
    }

    proptest! {
        /// Whatever an app passes, only a value `create` returned to that owner, not closed since, is a handle.
        #[test]
        fn only_live_handles_check(ops in prop::collection::vec((0usize..3, 0u8..3, any::<u32>()), 1..80)) {
            let mut h: Handles<3> = Handles::new();
            (0..3).for_each(|o| h.set_limit(o, 8));
            let mut live: std::vec::Vec<(usize, usize)> = std::vec::Vec::new();
            for (owner, op, v) in ops {
                match op {
                    0 => {
                        let r = h.create(owner, Kind::Shm, v, 1);
                        if r > 0 {
                            live.push((owner, r as usize));
                        } else {
                            prop_assert_eq!(r, err::EMFILE);
                            prop_assert_eq!(h.count(owner), 8);
                        }
                    }
                    1 if !live.is_empty() => {
                        let (o, x) = live.remove(v as usize % live.len());
                        prop_assert_eq!(h.close(o, x), 0);
                        prop_assert_eq!(h.check(o, x, None, 0), Err(err::EBADF));
                    }
                    _ => {
                        let ok = h.check(owner, v as usize, None, 0).is_ok();
                        prop_assert_eq!(ok, live.contains(&(owner, v as usize)));
                    }
                }
            }
            for &(o, x) in &live {
                prop_assert!(h.get(o, x).unwrap().rights & !Kind::Shm.valid() == 0);
            }
        }
    }
}
