//! The reap fence (#664) against a model of both harts: interleavings of alloc, grant, drop, the three steps of a PMP
//! reload (pick + take, write, publish), revoke, free, release and a U scribble through whatever view a hart has
//! loaded. The scheduler side is allowed to misbehave: it may record a drop and keep the view in its PCB, or pick
//! another hart's view (review-664 F1, F2); the reload then applies `fence::may_load`, and a refusal halts the system
//! (the run ends, which is safe).
//!
//! The oracle never reads the allocator's bookkeeping: every view remembers which allocation it was granted from, and
//! (1) a block the allocator frees is in no loaded or half-loaded view on either hart, (2) a view is only ever loaded
//! while its allocation is still live (so no stale view, left in a PCB, reaches the next owner's memory), and (3) a
//! page the allocator grants reads zero. Deliberately broken protocols (publish without a reload, an ack without a
//! sequence number, no load check, no hart check) show the oracle catches what it is meant to.
use super::*;
use std::format;
use std::string::String;
use std::vec;

/// One view: a grant of one block, and the allocation (index into `issued`) it was granted from.
#[derive(Clone, Copy, Debug)]
struct ViewM {
    tag: Tag,
    block: Block,
    alloc: usize,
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
    saved: Vec<ViewM>,
    loaded: Option<ViewM>,
    picked: Option<ViewM>,
    phase: Phase,
    drops: Drops,
    taken: Drops,
}
impl HartM {
    fn new() -> HartM {
        HartM {
            saved: Vec::new(),
            loaded: None,
            picked: None,
            phase: Phase::Idle,
            drops: Drops::EMPTY,
            taken: Drops::EMPTY,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mutant {
    None,
    /// The hart publishes a drop at once, without waiting for a reload.
    PublishOnDrop,
    /// Acks carry no sequence number: any drop of an owner covers every grant.
    NoSeq,
    /// The reload skips `may_load`'s sequence check: a dropped view can be loaded again (F2).
    NoLoadCheck,
    /// The reload skips `may_load`'s hart check: another hart's view can be loaded (F1).
    NoHartCheck,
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
    Grant {
        pick: usize,
        hart: usize,
    },
    /// The honest end of a process: every view of `owner` leaves the hart's PCBs, each one's drop recorded.
    Drop {
        hart: usize,
        owner: usize,
    },
    /// A buggy scheduler: records the drop of one saved view and keeps it (and any others of its owner).
    DropKeep {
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
    let h = 0..HARTS;
    prop_oneof![
        4 => (0..MOWNERS, any::<bool>(), 0u32..3).prop_map(|(owner, exec, pages_log2)| Op::Alloc { owner, exec, pages_log2 }),
        4 => (any::<usize>(), h.clone()).prop_map(|(pick, hart)| Op::Grant { pick, hart }),
        4 => (h.clone(), 0..MOWNERS).prop_map(|(hart, owner)| Op::Drop { hart, owner }),
        1 => (h.clone(), any::<usize>()).prop_map(|(hart, pick)| Op::DropKeep { hart, pick }),
        3 => (h.clone(), any::<usize>(), proptest::bool::weighted(0.1)).prop_map(|(hart, pick, other)| Op::Begin { hart, pick, other }),
        3 => h.clone().prop_map(|hart| Op::Write { hart }),
        3 => h.clone().prop_map(|hart| Op::Publish { hart }),
        4 => (h.clone(), any::<usize>()).prop_map(|(hart, pick)| Op::Reload { hart, pick }),
        1 => (0..MOWNERS).prop_map(|owner| Op::Revoke { owner }),
        2 => any::<usize>().prop_map(|pick| Op::Free { pick }),
        2 => (0..MOWNERS).prop_map(|owner| Op::Release { owner }),
        2 => h.prop_map(|hart| Op::Scribble { hart }),
        1 => Just(Op::FailNextZero),
    ]
}

struct Model {
    a: Palloc,
    mem: Mem,
    harts: [HartM; HARTS],
    acks: Published,
    /// Every allocation: handle, block, still live (the oracle's own record).
    issued: Vec<(Handle, Block, bool)>,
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

    /// The allocations in `before` whose blocks the allocator no longer holds are dead now; none may be in a loaded
    /// or half-loaded view.
    fn check_freed(&mut self, before: &[Block]) -> Result<(), String> {
        let now: Vec<Block> = self.a.blocks().collect();
        for b in before.iter().filter(|b| !now.contains(b)) {
            for e in self.issued.iter_mut().filter(|e| e.2 && e.1 == *b) {
                e.2 = false;
            }
            for (h, hart) in self.harts.iter().enumerate() {
                if let Some(v) = hart
                    .loaded
                    .iter()
                    .chain(hart.picked.iter())
                    .find(|v| overlaps(v.block.off, v.block.len, b.off, b.len))
                {
                    return Err(format!("hart {h} still holds {v:x?} over freed {b:x?}"));
                }
            }
        }
        Ok(())
    }

    /// What the reload on `hart` checks before it writes the PMP (the kernel's `pmp::switch`/`load_view`).
    fn may_load(&self, hart: usize, v: &ViewM) -> bool {
        let hm = &self.harts[hart];
        let o = v.tag.owner();
        let acked = hm.taken.pending(o).max(hm.drops.pending(o)).max(self.acks.0[hart][o]);
        let t = v.tag;
        match self.mutant {
            Mutant::NoLoadCheck => t.hart() == hart,
            Mutant::NoHartCheck => fence::may_load(&Tag { hart: hart as u8, ..t }, hart, acked),
            _ => fence::may_load(&t, hart, acked),
        }
    }

    fn record_drop(&mut self, hart: usize, v: &ViewM) {
        let hm = &mut self.harts[hart];
        hm.drops.dropped(&v.tag);
        if self.mutant == Mutant::PublishOnDrop {
            let acks = &mut self.acks.0[hart];
            hm.drops.take().publish(|o, s| acks[o] = acks[o].max(s));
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
                }
            }
            Op::Grant { pick, hart } => {
                let Some(i) = self.pick(pick) else { return Ok(()) };
                let (h, b, live) = self.issued[i];
                match self.a.grant(b.owner, h, hart) {
                    Ok(g) => {
                        if !live || g.block() != b || g.tag().hart() != hart || g.tag().owner() != b.owner {
                            return Err(format!("granted {g:x?} for a dead or other handle"));
                        }
                        self.harts[hart].saved.push(ViewM { tag: g.tag(), block: b, alloc: i });
                    }
                    Err(Error::Revoked) | Err(Error::BadHandle) => {}
                    Err(e) => return Err(format!("grant: {e:?}")),
                }
            }
            Op::Drop { hart, owner } => {
                if self.harts[hart].phase != Phase::Idle {
                    return Ok(()); // a hart is sequential: no drop in the middle of its own reload
                }
                let gone: Vec<ViewM> =
                    self.harts[hart].saved.iter().copied().filter(|v| v.tag.owner() == owner).collect();
                self.harts[hart].saved.retain(|v| v.tag.owner() != owner);
                for v in &gone {
                    self.record_drop(hart, v);
                }
            }
            Op::DropKeep { hart, pick } => {
                let hm = &self.harts[hart];
                if hm.phase != Phase::Idle || hm.saved.is_empty() {
                    return Ok(());
                }
                let v = hm.saved[pick % hm.saved.len()];
                self.record_drop(hart, &v);
            }
            Op::Begin { hart, pick, other } => {
                if self.harts[hart].phase != Phase::Idle {
                    return Ok(());
                }
                // One of the PCBs' views, or (the extra pick) one with no PSRAM, like the stub or another slot.
                let from = &self.harts[if other { 1 - hart } else { hart }].saved;
                let picked = from.get(pick % (from.len() + 1)).copied();
                let hm = &mut self.harts[hart];
                hm.taken = hm.drops.take();
                if let Some(v) = picked.filter(|v| !self.may_load(hart, v)) {
                    let _ = v;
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
                    if let Some(v) = hm.loaded.filter(|v| !self.issued[v.alloc].2) {
                        return Err(format!("hart {hart} loaded {v:x?}, whose allocation is gone"));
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
            Op::Revoke { owner } => self.a.revoke(owner),
            Op::Free { pick } => {
                let Some(i) = self.pick(pick) else { return Ok(()) };
                let (h, b, _) = self.issued[i];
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
            Op::Release { owner } => match self.a.release_owner(owner, &self.acks, &mut self.mem) {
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
                // U stores through its loaded view: only a data block is writable.
                if let Some(v) = self.harts[hart].loaded.filter(|v| v.block.kind == Kind::Data) {
                    self.mem.write(v.block.off, v.block.len, 0xEE);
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

    /// No interleaving of grants, drops (honest or not), reloads, revokes and reaps on two harts frees a block that a
    /// loaded view still reaches, ever loads a view whose allocation is gone, or grants a dirty page.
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

/// Owner 0's data block granted to hart 1, loaded there, then its process ends (the views are dropped).
fn loaded_on_core1() -> Vec<Op> {
    vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },
        Op::Begin { hart: 1, pick: 0, other: false },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Drop { hart: 1, owner: 0 },
    ]
}

fn caught(m: Mutant, ops: &[Op], what: &str) {
    assert!(run(Mutant::None, ops).is_ok(), "{what}: the real protocol must pass");
    let e = run(m, ops).expect_err(what);
    assert!(e.contains("hart 1"), "{m:?}: {e}");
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
        Op::Begin { hart: 1, pick: 0, other: false },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Release { owner: 0 },
    ]);
    caught(Mutant::NoSeq, &stale, "an ack without a sequence number");
    // F2: the scheduler records the drop but keeps the view; after the reap it loads it again.
    let keep = vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },
        Op::DropKeep { hart: 1, pick: 0 },
        Op::Reload { hart: 1, pick: usize::MAX },
        Op::Release { owner: 0 },
        Op::Begin { hart: 1, pick: 0, other: false },
        Op::Write { hart: 1 },
    ];
    caught(Mutant::NoLoadCheck, &keep, "a dropped view loaded again");
    // F1: core 0's view loaded on core 1; core 1 never acknowledges what it was never granted.
    let cross = vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 0 },
        Op::Begin { hart: 1, pick: 0, other: true },
        Op::Write { hart: 1 },
        Op::Drop { hart: 0, owner: 0 },
        Op::Reload { hart: 0, pick: usize::MAX },
        Op::Release { owner: 0 },
    ];
    caught(Mutant::NoHartCheck, &cross, "another hart's view loaded");
}

#[test]
fn a_kept_or_foreign_view_halts_the_reload() {
    for (hart, other, drop) in [(1, false, true), (1, true, false)] {
        let mut m = Model::new(Mutant::None);
        m.step(&Op::Alloc { owner: 0, exec: false, pages_log2: 0 }).unwrap();
        m.step(&Op::Grant { pick: 1, hart: if other { 0 } else { 1 } }).unwrap();
        if drop {
            m.step(&Op::DropKeep { hart, pick: 0 }).unwrap();
        }
        m.step(&Op::Begin { hart, pick: 0, other }).unwrap();
        assert!(m.halted, "hart {hart} other {other}: the reload must refuse the view");
    }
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
    let s0 = m.a.grant(1, h, 0).unwrap().tag().seq();
    let s1 = m.a.grant(1, h, 1).unwrap().tag().seq();
    assert!(s1 > s0);
    m.acks.0[0][1] = s0;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "hart 1 has not acknowledged");
    m.acks.0[1][1] = s1 - 1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "an older grant's ack");
    m.acks.0[1][1] = s1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Ok(true));
    assert_eq!(m.a.grant(1, h, 2), Err(Error::BadHandle));
}
