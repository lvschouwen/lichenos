//! The reap fence (#664, #670) against a model of both harts: interleavings of alloc, grant, building views from any
//! subset of an owner's grants (new or replacing), drop, the three steps of a PMP reload (pick + take, write,
//! publish), revoke, free, release and a U scribble through whatever view a hart has loaded. Views are real `View`s
//! built by `Palloc::view` (one live view per owner and hart, a replacement consumes the old one); the scheduler may
//! still misbehave by picking another hart's view, which `fence::may_load` refuses (the kernel halts: the run ends,
//! which is safe).
//!
//! The oracle never reads the allocator's bookkeeping: every view remembers which allocations it was built from, and
//! (1) a block the allocator frees is in no saved, half-loaded or loaded view on either hart, (2) a view is only ever
//! loaded while its allocations are live, and (3) a page the allocator grants reads zero. Deliberately broken
//! protocols (publish without a reload, an ack without a sequence number, no hart check, several live views per owner
//! and hart: #670) show the oracle catches what it is meant to.
use super::*;
use crate::pmp::{plan, GRAN_P4};
use crate::view::View;
use std::format;
use std::string::String;
use std::vec;

/// What the model knows of a view: its tag and the blocks (with their allocation index) it reaches.
#[derive(Clone, Debug)]
struct Meta {
    tag: Tag,
    blocks: Vec<(Block, usize)>,
}

struct Saved {
    view: View,
    meta: Meta,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    /// Picked a view (None = a view with no PSRAM) and took the pending drops.
    Begun,
    /// Wrote the PMP: the picked view is loaded.
    Written,
}

struct HartM {
    /// Grants core 0 issued for this hart, with their allocation index: the stuff views are built from.
    grants: Vec<(Grant, usize)>,
    saved: Vec<Saved>,
    loaded: Option<Meta>,
    picked: Option<Meta>,
    phase: Phase,
    drops: Drops,
    taken: Drops,
}
impl HartM {
    fn new() -> HartM {
        HartM {
            grants: Vec::new(),
            saved: Vec::new(),
            loaded: None,
            picked: None,
            phase: Phase::Idle,
            drops: Drops::EMPTY,
            taken: Drops::EMPTY,
        }
    }
    fn metas(&self) -> impl Iterator<Item = &Meta> {
        self.saved.iter().map(|s| &s.meta).chain(self.loaded.iter()).chain(self.picked.iter())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mutant {
    None,
    /// The hart publishes a drop at once, without waiting for a reload.
    PublishOnDrop,
    /// Acks carry no sequence number: any drop of an owner covers every grant.
    NoSeq,
    /// The reload skips `may_load`'s hart check: another hart's view can be loaded (#664 F1).
    NoHartCheck,
    /// Views are built past `Palloc::view` (#670 before the fix): several live views per owner and hart, each tagged
    /// with its newest grant.
    MultiView,
}

struct Published([[u32; OWNERS]; HARTS], Mutant);
impl Acks for Published {
    fn dropped(&self, hart: usize, owner: usize) -> u32 {
        match (self.1, self.0[hart][owner]) {
            (Mutant::NoSeq, 0) => 0,
            (Mutant::NoSeq, _) => u32::MAX,
            (_, v) => v,
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Alloc {
        owner: usize,
        exec: bool,
        pages_log2: u32,
    },
    /// `alloc_at` page `page` of the arena (#659): a fixed place, so it often meets a live or not yet reaped block.
    AllocAt {
        owner: usize,
        exec: bool,
        pages_log2: u32,
        page: usize,
    },
    Grant {
        pick: usize,
        hart: usize,
    },
    /// Build a view of `owner` on `hart` from the grants `mask` picks; `replace` hands in its current view.
    Build {
        hart: usize,
        owner: usize,
        mask: u8,
        replace: bool,
    },
    /// The end of a process: every view of `owner` leaves the hart's PCBs, each one's drop recorded.
    Drop {
        hart: usize,
        owner: usize,
    },
    /// One saved view (any owner) leaves the hart's PCBs, its drop recorded (with one view per owner and hart, the
    /// same as `Drop`; with several, #670's case).
    DropOne {
        hart: usize,
        pick: usize,
    },
    /// Pick a view (from this hart's PCBs, or with `other` from the other hart's: a bug), take the drops.
    Begin {
        hart: usize,
        pick: usize,
        other: bool,
    },
    Write {
        hart: usize,
    },
    Publish {
        hart: usize,
    },
    /// Begin, Write and Publish back to back (a whole switch), so long runs reach reaps often enough.
    Reload {
        hart: usize,
        pick: usize,
    },
    Revoke {
        owner: usize,
    },
    Free {
        pick: usize,
    },
    Release {
        owner: usize,
    },
    Scribble {
        hart: usize,
    },
    FailNextZero,
}

const MOWNERS: usize = 2;

fn op() -> impl Strategy<Value = Op> {
    op_with(Mix::ALL)
}

/// Op weights. `ALL` is the general mix; `MULTI_VIEW` leans on what the #670 flaw needs (two views of one owner on
/// one hart, one of them dropped, a reload, a free) so the random search reaches it, not only the hand-written case.
struct Mix {
    alloc: u32,
    grant: u32,
    build: u32,
    /// All of an owner's views on a hart.
    drop: u32,
    /// A single view (the rest of the owner's views stay).
    drop_one: u32,
    /// Begin, Write, Publish one by one.
    phase: u32,
    reload: u32,
    free: u32,
    /// Revoke, Release, AllocAt, Scribble, FailNextZero.
    other: u32,
}
impl Mix {
    const ALL: Mix = Mix { alloc: 4, grant: 4, build: 4, drop: 4, drop_one: 1, phase: 3, reload: 4, free: 2, other: 2 };
    const MULTI_VIEW: Mix =
        Mix { alloc: 10, grant: 10, build: 10, drop: 1, drop_one: 8, phase: 1, reload: 6, free: 8, other: 1 };
}

fn op_with(m: Mix) -> impl Strategy<Value = Op> {
    let h = 0..HARTS;
    prop_oneof![
        m.alloc => (0..MOWNERS, any::<bool>(), 0u32..3).prop_map(|(owner, exec, pages_log2)| Op::Alloc { owner, exec, pages_log2 }),
        m.other => (0..MOWNERS, any::<bool>(), 0u32..3, 0usize..8).prop_map(|(owner, exec, pages_log2, page)| Op::AllocAt { owner, exec, pages_log2, page }),
        m.grant => (any::<usize>(), h.clone()).prop_map(|(pick, hart)| Op::Grant { pick, hart }),
        m.build => (h.clone(), 0..MOWNERS, 1u8..16, proptest::bool::weighted(0.5)).prop_map(|(hart, owner, mask, replace)| Op::Build { hart, owner, mask, replace }),
        m.drop => (h.clone(), 0..MOWNERS).prop_map(|(hart, owner)| Op::Drop { hart, owner }),
        m.drop_one => (h.clone(), any::<usize>()).prop_map(|(hart, pick)| Op::DropOne { hart, pick }),
        m.phase => (h.clone(), any::<usize>(), proptest::bool::weighted(0.1)).prop_map(|(hart, pick, other)| Op::Begin { hart, pick, other }),
        m.phase => h.clone().prop_map(|hart| Op::Write { hart }),
        m.phase => h.clone().prop_map(|hart| Op::Publish { hart }),
        m.reload => (h.clone(), any::<usize>()).prop_map(|(hart, pick)| Op::Reload { hart, pick }),
        (m.other / 2).max(1) => (0..MOWNERS).prop_map(|owner| Op::Revoke { owner }),
        m.free => any::<usize>().prop_map(|pick| Op::Free { pick }),
        m.other => (0..MOWNERS).prop_map(|owner| Op::Release { owner }),
        m.other => h.prop_map(|hart| Op::Scribble { hart }),
        (m.other / 2).max(1) => Just(Op::FailNextZero),
    ]
}

struct Model {
    a: Palloc,
    mem: Mem,
    harts: [HartM; HARTS],
    acks: Published,
    /// Every allocation: handle, block, still live (the oracle's own record).
    issued: Vec<(Handle, Block, bool)>,
    /// Per allocation (same index): revoked by a revoke, a free or a release, as the model saw it (for the expected
    /// `alloc_at` refusal, review-659-2b L2).
    revoked: Vec<bool>,
    mutant: Mutant,
    /// A reload refused its view: the kernel halted, nothing runs any more.
    halted: bool,
}

impl Model {
    fn new(mutant: Mutant) -> Model {
        Model {
            a: fresh(1 << 20),
            mem: Mem::new(),
            harts: [HartM::new(), HartM::new()],
            acks: Published([[0; OWNERS]; HARTS], mutant),
            issued: Vec::new(),
            revoked: Vec::new(),
            mutant,
            halted: false,
        }
    }

    /// Mostly a live, unrevoked handle (so runs reach reaps), sometimes any handle ever issued (stale and revoked
    /// ones must be refused). Returns the allocation's index.
    fn pick(&self, pick: usize) -> Option<usize> {
        let all: Vec<usize> = (0..self.issued.len()).collect();
        let live: Vec<usize> =
            all.iter().copied().filter(|&i| self.a.block(self.issued[i].1.owner, self.issued[i].0).is_some()).collect();
        let from = if pick.is_multiple_of(4) || live.is_empty() { &all } else { &live };
        from.get((pick / 4) % from.len().max(1)).copied()
    }

    /// The allocations in `before` whose blocks the allocator no longer holds are dead now; none may be in any view.
    fn check_freed(&mut self, before: &[Block]) -> Result<(), String> {
        let now: Vec<Block> = self.a.blocks().collect();
        for b in before.iter().filter(|b| !now.contains(b)) {
            for e in self.issued.iter_mut().filter(|e| e.2 && e.1 == *b) {
                e.2 = false;
            }
            for (h, hart) in self.harts.iter().enumerate() {
                for m in hart.metas() {
                    if m.blocks.iter().any(|(x, _)| overlaps(x.off, x.len, b.off, b.len)) {
                        return Err(format!("hart {h} still holds a view {:?} over freed {b:x?}", m.tag));
                    }
                }
            }
        }
        Ok(())
    }

    /// The hart drops `v` (the kernel's `pmp::view_dropped`, which consumes it).
    fn record_drop(&mut self, hart: usize, v: View) {
        let hm = &mut self.harts[hart];
        hm.drops.dropped(&v.tag().unwrap());
        if self.mutant == Mutant::PublishOnDrop {
            let acks = &mut self.acks.0[hart];
            hm.drops.take().publish(|o, s| acks[o] = acks[o].max(s));
        }
    }

    /// What the reload on `hart` checks before it writes the PMP (the kernel's `pmp::switch`/`load_view`).
    fn may_load(&self, hart: usize, t: &Tag) -> bool {
        let hm = &self.harts[hart];
        let o = t.owner();
        let acked = hm.taken.pending(o).max(hm.drops.pending(o)).max(self.acks.0[hart][o]);
        match self.mutant {
            Mutant::NoHartCheck => fence::may_load(&Tag { hart: hart as u8, ..*t }, hart, acked),
            _ => fence::may_load(t, hart, acked),
        }
    }

    /// Build a view of `owner` on `hart` from the live grants `mask` picks (the first four of that owner). With
    /// `replace`, the hart's current view of the owner is handed in; a refused replacement keeps it where it was.
    fn build(&mut self, hart: usize, owner: usize, mask: u8, replace: bool) -> Result<(), String> {
        // Any phase: core 0 builds and replaces a hart's views while that hart is in the middle of a reload (review-670
        // L3). Grants of freed or revoked blocks are offered too: `Palloc::view` must refuse them (review-670 M1).
        // The MultiView mutant skips dead grants (review-670 L6): it is there for the ack flaw, and a view over a dead
        // grant would trip the liveness oracle instead.
        let live =
            |g: &Grant| self.mutant != Mutant::MultiView || self.a.block(g.block.owner, g.handle) == Some(g.block);
        let chosen: Vec<(Grant, usize)> = self.harts[hart]
            .grants
            .iter()
            .rev()
            .filter(|(g, _)| g.tag().owner() == owner && live(g))
            .take(4)
            .enumerate()
            .filter(|(k, _)| mask & (1 << k) != 0)
            .map(|(_, x)| *x)
            .collect();
        let regions: Vec<Region> = chosen.iter().map(|(g, _)| g.region()).collect();
        let Ok(p) = plan(&regions, GRAN_P4) else { return Ok(()) };
        let grants: Vec<Grant> = chosen.iter().map(|(g, _)| *g).collect();
        let blocks: Vec<(Block, usize)> = chosen.iter().map(|(g, i)| (g.block(), *i)).collect();
        let built = if self.mutant == Mutant::MultiView {
            // Before #670: any number of views, each exposing its blocks up to its own newest grant.
            let v = View::with_grants(p, GRAN_P4, &grants, 0);
            for g in grants.iter().filter(|_| v.is_some()) {
                if let Some(i) = self.a.lookup(g.block.owner, g.handle) {
                    self.a.slots[i].exposed[hart] = self.a.slots[i].exposed[hart].max(g.tag().seq());
                }
            }
            v
        } else {
            let hm = &mut self.harts[hart];
            let at = hm.saved.iter().position(|s| s.meta.tag.owner() == owner).filter(|_| replace);
            let old = at.map(|i| hm.saved.remove(i));
            let old_meta = old.as_ref().map(|o| o.meta.clone());
            let mut rep = old.map(|o| o.view);
            // The real acknowledgements: the NoSeq mutant breaks only the reap gate's view of them.
            let raw = Published(self.acks.0, Mutant::None);
            let r = self.a.view(p, GRAN_P4, &grants, &mut rep, &raw);
            if let (Some(view), Some(meta)) = (rep, old_meta) {
                self.harts[hart].saved.push(Saved { view, meta });
            }
            r.ok()
        };
        if let Some(v) = built {
            // Oracle (4): a view is built only over live allocations.
            if let Some((b, _)) = blocks.iter().find(|(_, i)| !self.issued[*i].2) {
                return Err(format!("hart {hart} got a view over {b:x?}, whose allocation is gone"));
            }
            let meta = Meta { tag: v.tag().unwrap(), blocks };
            self.harts[hart].saved.push(Saved { view: v, meta });
        }
        Ok(())
    }

    /// `alloc_at` with its own oracle, independent of the allocator's books: the block is where it was asked for, keeps
    /// GUARD from every allocation the model still counts live, is in no view on either hart, and reads zero; a
    /// refusal is the one the model's own record predicts (review-659-2b L2).
    fn alloc_at(&mut self, owner: usize, exec: bool, len: usize, page: usize) -> Result<(), String> {
        let kind = if exec { Kind::Exec } else { Kind::Data };
        let off = if exec { EXEC.0 } else { DATA.0 } + page * PAGE;
        let want = self.alloc_at_refusal(owner, kind, off, len);
        let fail = self.mem.fail;
        match self.a.alloc_at(owner, kind, off, len, &mut self.mem) {
            Ok((h, b)) => {
                if let Some(e) = want {
                    return Err(format!(
                        "alloc_at {off:#x}+{len:#x} for {owner} went through, the model expected {e:?}"
                    ));
                }
                if b.off != off || b.len != len || !self.mem.all(&b, 0) {
                    return Err(format!("alloc_at {off:#x}+{len:#x} gave {b:x?}, or dirty"));
                }
                let near = |x: &Block| x.off < b.off + b.len + GUARD && b.off < x.off + x.len + GUARD;
                if let Some((_, x, _)) = self.issued.iter().find(|e| e.2 && near(&e.1)) {
                    return Err(format!("alloc_at gave {b:x?} next to the live {x:x?}"));
                }
                for (hart, hm) in self.harts.iter().enumerate() {
                    if let Some(m) =
                        hm.metas().find(|m| m.blocks.iter().any(|(x, _)| overlaps(x.off, x.len, b.off, b.len)))
                    {
                        return Err(format!("alloc_at gave {b:x?}, which hart {hart}'s view {:?} reaches", m.tag));
                    }
                }
                self.issued.push((h, b, true));
                self.revoked.push(false);
            }
            Err(e) => {
                let want = want.or(fail.then_some(Error::Scrub));
                if Some(e) != want {
                    return Err(format!("alloc_at {off:#x}+{len:#x} for {owner}: {e:?}, the model expected {want:?}"));
                }
            }
        }
        Ok(())
    }

    /// The refusal `alloc_at` must give, from the model's record alone (None: it must go through, bar a failing
    /// zeroing). Quota, slots and the arena bounds cannot run out here (two owners, small blocks, pages 0..8).
    fn alloc_at_refusal(&self, owner: usize, kind: Kind, off: usize, len: usize) -> Option<Error> {
        let live: Vec<usize> = (0..self.issued.len()).filter(|&i| self.issued[i].2).collect();
        let mine = || live.iter().filter(|&&i| self.issued[i].1.owner == owner);
        let near = |b: &Block| b.kind == kind && b.off < off + len + GUARD && off < b.off + b.len + GUARD;
        let close: Vec<usize> = live.iter().copied().filter(|&i| near(&self.issued[i].1)).collect();
        if mine().any(|&i| self.revoked[i]) {
            Some(Error::Revoked)
        } else if mine().count() >= OWNER_BLOCKS {
            Some(Error::BlockLimit)
        } else if !off.is_multiple_of(len) {
            Some(Error::Misaligned)
        } else if close.iter().any(|&i| !self.revoked[i]) {
            Some(Error::Busy)
        } else if !close.is_empty() {
            Some(Error::InView)
        } else {
            None
        }
    }

    /// `release_owner`, which revokes all of `owner`'s blocks first, refused or not.
    fn release(&mut self, owner: usize) -> Result<bool, Error> {
        self.revoke_all(owner);
        self.a.release_owner(owner, &self.acks, &mut self.mem)
    }

    /// The model's record of a revoke: every live allocation of `owner`.
    fn revoke_all(&mut self, owner: usize) {
        for i in (0..self.issued.len()).filter(|&i| self.issued[i].2 && self.issued[i].1.owner == owner) {
            self.revoked[i] = true;
        }
    }

    fn step(&mut self, op: &Op) -> Result<(), String> {
        if self.halted {
            return Ok(());
        }
        let before: Vec<Block> = self.a.blocks().collect();
        match *op {
            Op::Alloc { owner, exec, pages_log2 } => {
                let kind = if exec { Kind::Exec } else { Kind::Data };
                if let Ok((h, b)) = self.a.alloc(owner, kind, PAGE << pages_log2, &mut self.mem) {
                    if !self.mem.all(&b, 0) {
                        return Err(format!("{b:x?} granted dirty"));
                    }
                    self.issued.push((h, b, true));
                    self.revoked.push(false);
                }
            }
            Op::AllocAt { owner, exec, pages_log2, page } => self.alloc_at(owner, exec, PAGE << pages_log2, page)?,
            Op::Grant { pick, hart } => {
                let Some(i) = self.pick(pick) else { return Ok(()) };
                let (h, b, live) = self.issued[i];
                match self.a.grant(b.owner, h, hart) {
                    Ok(g) => {
                        if !live || g.block() != b || g.tag().hart() != hart || g.tag().owner() != b.owner {
                            return Err(format!("granted {g:x?} for a dead or other handle"));
                        }
                        self.harts[hart].grants.push((g, i));
                    }
                    Err(Error::Revoked) | Err(Error::BadHandle) => {}
                    Err(e) => return Err(format!("grant: {e:?}")),
                }
            }
            Op::Build { hart, owner, mask, replace } => self.build(hart, owner, mask, replace)?,
            Op::Drop { hart, owner } => {
                if self.harts[hart].phase != Phase::Idle {
                    return Ok(()); // a hart is sequential: no drop in the middle of its own reload
                }
                let hm = &mut self.harts[hart];
                let (gone, keep): (Vec<Saved>, Vec<Saved>) =
                    core::mem::take(&mut hm.saved).into_iter().partition(|s| s.meta.tag.owner() == owner);
                hm.saved = keep;
                for s in gone {
                    self.record_drop(hart, s.view);
                }
            }
            Op::DropOne { hart, pick } => {
                let hm = &mut self.harts[hart];
                if hm.phase != Phase::Idle || hm.saved.is_empty() {
                    return Ok(());
                }
                let sv = hm.saved.remove(pick % hm.saved.len());
                self.record_drop(hart, sv.view);
            }
            Op::Begin { hart, pick, other } => {
                if self.harts[hart].phase != Phase::Idle {
                    return Ok(());
                }
                // One of the PCBs' views, or (the extra pick) one with no PSRAM, like the stub or another slot.
                let from = &self.harts[if other { 1 - hart } else { hart }].saved;
                let picked = from.get(pick % (from.len() + 1)).map(|s| s.meta.clone());
                let hm = &mut self.harts[hart];
                hm.taken = hm.drops.take();
                if picked.as_ref().is_some_and(|m| !self.may_load(hart, &m.tag)) {
                    self.halted = true; // the kernel halts instead of loading it
                    return Ok(());
                }
                let hm = &mut self.harts[hart];
                (hm.picked, hm.phase) = (picked, Phase::Begun);
            }
            Op::Write { hart } => {
                let hm = &mut self.harts[hart];
                if hm.phase == Phase::Begun {
                    hm.loaded = hm.picked.take();
                    hm.phase = Phase::Written;
                    if let Some(m) = hm.loaded.as_ref().filter(|m| m.blocks.iter().any(|(_, i)| !self.issued[*i].2)) {
                        return Err(format!("hart {hart} loaded {m:x?}, whose allocation is gone"));
                    }
                }
            }
            Op::Publish { hart } => {
                let hm = &mut self.harts[hart];
                if hm.phase == Phase::Written {
                    let acks = &mut self.acks.0[hart];
                    hm.taken.take().publish(|o, s| acks[o] = acks[o].max(s));
                    hm.phase = Phase::Idle;
                }
            }
            Op::Reload { hart, pick } => {
                if self.harts[hart].phase == Phase::Idle {
                    for op in [Op::Begin { hart, pick, other: false }, Op::Write { hart }, Op::Publish { hart }] {
                        self.step(&op)?;
                    }
                }
            }
            Op::Revoke { owner } => {
                self.a.revoke(owner);
                self.revoke_all(owner);
            }
            Op::Free { pick } => {
                let Some(i) = self.pick(pick) else { return Ok(()) };
                let (h, b, live) = self.issued[i];
                // `free` revokes a live block before it checks the fence.
                self.revoked[i] |= live;
                match self.a.free(b.owner, h, &self.acks, &mut self.mem) {
                    Ok(_) | Err(Error::BadHandle) => {}
                    Err(Error::InView) => {
                        if self.a.block(b.owner, h).is_some() || !self.a.blocks().any(|x| x == b) {
                            return Err(format!("InView left {b:x?} grantable or dropped it"));
                        }
                    }
                    Err(e) => return Err(format!("free: {e:?}")),
                }
            }
            Op::Release { owner } => match self.release(owner) {
                Ok(_) => {
                    if self.a.blocks().any(|b| b.owner == owner) {
                        return Err(format!("owner {owner} released but holds blocks"));
                    }
                }
                Err(Error::InView) => {
                    if self.a.blocks().count() != before.len() {
                        return Err("a refused release freed something".into());
                    }
                }
                Err(e) => return Err(format!("release: {e:?}")),
            },
            Op::Scribble { hart } => {
                // U stores through its loaded view: only data blocks are writable.
                if let Some(m) = self.harts[hart].loaded.clone() {
                    for (b, _) in m.blocks.iter().filter(|(b, _)| b.kind == Kind::Data) {
                        self.mem.write(b.off, b.len, 0xEE);
                    }
                }
            }
            Op::FailNextZero => self.mem.fail = true,
        }
        self.check_freed(&before)
    }
}

fn run(mutant: Mutant, ops: &[Op]) -> Result<(), String> {
    let mut m = Model::new(mutant);
    for (i, op) in ops.iter().enumerate() {
        m.step(op).map_err(|e| format!("op {i} {op:?}: {e}"))?;
    }
    Ok(())
}

/// The honest teardown: each hart finishes its reload, drops every owner's views and reloads with no PSRAM; then
/// every owner is released.
fn teardown(m: &mut Model) -> Result<(), String> {
    for hart in 0..HARTS {
        let mut tail = vec![Op::Write { hart }, Op::Publish { hart }];
        tail.extend((0..MOWNERS).map(|owner| Op::Drop { hart, owner }));
        tail.push(Op::Reload { hart, pick: usize::MAX });
        for op in &tail {
            m.step(op)?;
        }
    }
    for owner in 0..MOWNERS {
        m.step(&Op::Release { owner })?;
        if !m.halted && m.a.blocks().any(|b| b.owner == owner) {
            return Err(format!("owner {owner} not reaped"));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// No interleaving of grants, view builds and replacements, drops, reloads, revokes and reaps on two harts frees a
    /// block that any view still reaches (saved, half-loaded or loaded), ever loads a view whose allocation is gone, or
    /// grants a dirty page.
    #[test]
    fn no_reap_while_any_view_reaches_the_block(ops in proptest::collection::vec(op(), 1..120)) {
        let r = run(Mutant::None, &ops);
        prop_assert!(r.is_ok(), "{}", r.unwrap_err());
    }

    /// From any state that has not halted, the honest protocol reaps everything, and the oracle holds throughout.
    #[test]
    fn the_protocol_always_reaps_in_the_end(ops in proptest::collection::vec(op(), 1..120)) {
        let mut m = Model::new(Mutant::None);
        for op in &ops {
            let r = m.step(op);
            prop_assert!(r.is_ok(), "{}", r.unwrap_err());
        }
        let r = teardown(&mut m);
        prop_assert!(r.is_ok(), "{}", r.unwrap_err());
    }
}

/// Owner 0's data block granted to hart 1, a view of it built and loaded there, then its process ends.
fn loaded_on_core1() -> Vec<Op> {
    vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },
        Op::Build { hart: 1, owner: 0, mask: 1, replace: false },
        Op::Begin { hart: 1, pick: 0, other: false },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Drop { hart: 1, owner: 0 },
    ]
}

fn caught(m: Mutant, ops: &[Op], what: &str) {
    let ok = run(Mutant::None, ops);
    assert!(ok.is_ok(), "{what}: the real protocol must pass: {ok:?}");
    let e = run(m, ops).expect_err(what);
    assert!(e.contains("hart 1"), "{m:?}: {e}");
}

/// #670: V1 = {X}, V2 = {X, Y} of one owner on hart 1; V2 is dropped, X reaped, V1 still saved.
fn two_views() -> Vec<Op> {
    vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },                              // X
        Op::Grant { pick: 5, hart: 1 },                              // Y
        Op::Build { hart: 1, owner: 0, mask: 0b10, replace: false }, // V1 = {X} (newest grant first)
        Op::Build { hart: 1, owner: 0, mask: 0b11, replace: false }, // V2 = {X, Y}: refused unless MultiView
        Op::DropOne { hart: 1, pick: 1 },                            // V2 (V1 stays saved)
        Op::Reload { hart: 1, pick: usize::MAX },
        Op::Free { pick: 1 },
    ]
}

#[test]
fn the_oracle_catches_each_broken_protocol() {
    let mut ops = loaded_on_core1();
    ops.push(Op::Release { owner: 0 });
    caught(Mutant::PublishOnDrop, &ops, "a publish before the reload");
    // An ack from an owner's earlier life must not cover the new grant.
    let mut stale = loaded_on_core1();
    stale.extend([
        Op::Reload { hart: 1, pick: usize::MAX },
        Op::Release { owner: 0 },
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },
        Op::Build { hart: 1, owner: 0, mask: 1, replace: false },
        Op::Begin { hart: 1, pick: 0, other: false },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Release { owner: 0 },
    ]);
    caught(Mutant::NoSeq, &stale, "an ack without a sequence number");
    // #664 F1: core 0's view loaded on core 1; core 1 never acknowledges what it was never granted.
    let cross = vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 0 },
        Op::Build { hart: 0, owner: 0, mask: 1, replace: false },
        Op::Begin { hart: 1, pick: 0, other: true },
        Op::Write { hart: 1 },
        Op::Drop { hart: 0, owner: 0 },
        Op::Reload { hart: 0, pick: usize::MAX },
        Op::Release { owner: 0 },
    ];
    caught(Mutant::NoHartCheck, &cross, "another hart's view loaded");
    // #670: with several live views per owner and hart, dropping V2 acknowledges X while V1 holds it.
    caught(Mutant::MultiView, &two_views(), "one view's drop acknowledging another view's block");
}

/// #670, the issue's scenario on the real API: the second view is refused while the first is live, a replacement
/// consumes the first, and once the replacement is dropped and acknowledged X (and Y) can be reaped with no view left.
#[test]
fn one_live_view_per_owner_and_hart() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let mut acks = Published([[0; OWNERS]; HARTS], Mutant::None);
    let (hx, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    let (hy, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    let gx = a.grant(0, hx, 1).unwrap();
    let gy = a.grant(0, hy, 1).unwrap();
    let px = || plan(&[gx.region()], GRAN_P4).unwrap();
    let pxy = || plan(&[gx.region(), gy.region()], GRAN_P4).unwrap();
    let v1 = a.view(px(), GRAN_P4, &[gx], &mut None, &acks).unwrap();
    assert_eq!(a.view(pxy(), GRAN_P4, &[gx, gy], &mut None, &acks), Err(Error::ViewLive), "V1 is live");
    // A view on the other hart is independent.
    let gx0 = a.grant(0, hx, 0).unwrap();
    assert!(a.view(px(), GRAN_P4, &[gx0], &mut None, &acks).is_ok());
    let mut old = Some(v1);
    let v2 = a.view(pxy(), GRAN_P4, &[gx, gy], &mut old, &acks).unwrap();
    assert!(old.is_none(), "the replacement consumed V1");
    // Rebuilding X alone keeps V2's tag: dropping the newest view covers everything its predecessors held.
    let mut old = Some(v2);
    let v3 = a.view(px(), GRAN_P4, &[gx], &mut old, &acks).unwrap();
    assert_eq!(v3.tag().unwrap().seq(), gy.tag().seq());
    let mut d = Drops::EMPTY;
    d.dropped(&v3.tag().unwrap());
    assert_eq!(a.free(0, hy, &acks, &mut mem), Err(Error::InView), "dropped, not published");
    d.publish(|o, s| acks.0[1][o] = s);
    acks.0[0][0] = gx0.tag().seq();
    assert_eq!(a.free(0, hy, &acks, &mut mem), Ok(true), "Y: no view left on hart 1");
    assert_eq!(a.free(0, hx, &acks, &mut mem), Ok(true), "X: no view left on either hart");
    // An acknowledged grant cannot make a new view (the hart would refuse to load it).
    let (hz, _) = a.alloc(1, Kind::Data, PAGE, &mut mem).unwrap();
    let gz = a.grant(1, hz, 1).unwrap();
    acks.0[1][1] = gz.tag().seq();
    let pz = plan(&[gz.region()], GRAN_P4).unwrap();
    assert_eq!(a.view(pz, GRAN_P4, &[gz], &mut None, &acks), Err(Error::BadView));
}

#[test]
fn a_foreign_view_halts_the_reload() {
    let mut m = Model::new(Mutant::None);
    for op in [
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 0 },
        Op::Build { hart: 0, owner: 0, mask: 1, replace: false },
        Op::Begin { hart: 1, pick: 0, other: true },
    ] {
        m.step(&op).unwrap();
    }
    assert!(m.halted, "the reload must refuse another hart's view");
}

#[test]
fn the_full_protocol_reaps_and_the_block_comes_back_zero() {
    let mut m = Model::new(Mutant::None);
    for op in loaded_on_core1() {
        m.step(&op).unwrap();
    }
    m.step(&Op::Scribble { hart: 1 }).unwrap();
    let (h, b, _) = m.issued[0];
    assert_eq!(m.a.release_owner(0, &m.acks, &mut m.mem), Err(Error::InView), "dropped, not reloaded");
    assert_eq!(m.a.grant(0, h, 1), Err(Error::Revoked), "a refused reap leaves the owner revoked");
    // Core 1 reloads with a view that has no PSRAM: now the reap goes through and zeroes the block.
    for op in [Op::Begin { hart: 1, pick: usize::MAX, other: false }, Op::Write { hart: 1 }] {
        m.step(&op).unwrap();
    }
    assert_eq!(m.a.release_owner(0, &m.acks, &mut m.mem), Err(Error::InView), "written, not yet published");
    m.step(&Op::Publish { hart: 1 }).unwrap();
    assert_eq!(m.a.release_owner(0, &m.acks, &mut m.mem), Ok(true));
    assert!(m.mem.all(&b, 0));
}

#[test]
fn a_block_never_granted_needs_no_ack_and_a_granted_one_needs_every_hart() {
    let mut m = Model::new(Mutant::None);
    m.step(&Op::Alloc { owner: 1, exec: true, pages_log2: 0 }).unwrap();
    assert_eq!(m.a.release_owner(1, &m.acks, &mut m.mem), Ok(true));
    m.step(&Op::Alloc { owner: 1, exec: false, pages_log2: 0 }).unwrap();
    let (h, _, _) = m.issued[1];
    let g0 = m.a.grant(1, h, 0).unwrap();
    let g1 = m.a.grant(1, h, 1).unwrap();
    // A grant that never became a view exposes nothing; the views are what count.
    let pv = |g: &Grant| plan(&[g.region()], GRAN_P4).unwrap();
    let raw = Published([[0; OWNERS]; HARTS], Mutant::None);
    let s0 = m.a.view(pv(&g0), GRAN_P4, &[g0], &mut None, &raw).unwrap().tag().unwrap().seq();
    let s1 = m.a.view(pv(&g1), GRAN_P4, &[g1], &mut None, &raw).unwrap().tag().unwrap().seq();
    assert!(s1 > s0);
    m.acks.0[0][1] = s0;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "hart 1 has not acknowledged");
    m.acks.0[1][1] = s1 - 1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "an older grant's ack");
    m.acks.0[1][1] = s1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Ok(true));
    assert_eq!(m.a.grant(1, h, 2), Err(Error::BadHandle));
}

/// Review-670 M1: a grant outlives its block (Grant is Copy). A view from it must be refused once the block was freed
/// (even if the slot and the pages went to a new allocation) or revoked; otherwise it reaches the next owner's data.
#[test]
fn a_view_from_a_grant_of_a_freed_or_revoked_block_is_refused() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let acks = Published([[0; OWNERS]; HARTS], Mutant::None);
    let pv = |g: &Grant| plan(&[g.region()], GRAN_P4).unwrap();
    let (h, b) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    let g = a.grant(0, h, 1).unwrap();
    assert_eq!(a.free(0, h, &acks, &mut mem), Ok(true), "never in a view: freed at once");
    let (_, again) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!((again.off, again.owner), (b.off, b.owner), "the same pages and owner, a new allocation");
    assert_eq!(a.view(pv(&g), GRAN_P4, &[g], &mut None, &acks), Err(Error::BadView), "grant of a freed block");
    let (h2, _) = a.alloc(1, Kind::Data, PAGE, &mut mem).unwrap();
    let g2 = a.grant(1, h2, 1).unwrap();
    a.revoke(1);
    assert_eq!(a.view(pv(&g2), GRAN_P4, &[g2], &mut None, &acks), Err(Error::BadView), "grant of a revoked block");
}

/// Review-670 L3: the pre-fix rules (several live views per owner and hart) fail the random interleavings, not only
/// the hand-written two_views case.
#[test]
fn the_random_interleavings_catch_the_multi_view_rules() {
    use proptest::test_runner::{Config, TestCaseError, TestRunner};
    let mut runner = TestRunner::new_with_rng(
        Config { cases: 1000, failure_persistence: None, ..Config::default() },
        proptest::test_runner::TestRng::deterministic_rng(proptest::test_runner::RngAlgorithm::ChaCha),
    );
    let r = runner.run(&proptest::collection::vec(op_with(Mix::MULTI_VIEW), 1..120), |ops| {
        run(Mutant::MultiView, &ops).map_err(TestCaseError::fail)
    });
    // The ack flaw shows as a block freed while another view of its owner still holds it (review-670 L6).
    let e = std::format!("{:?}", r.expect_err("MultiView passed 1000 random interleavings"));
    assert!(e.contains("still holds a view"), "MultiView failed for another reason: {e}");
}
