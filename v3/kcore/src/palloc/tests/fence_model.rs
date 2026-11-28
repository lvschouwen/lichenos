//! The reap fence (#664) against a model of both harts: interleavings of alloc, grant, drop, the three steps of a PMP
//! reload (pick + take, write, publish), revoke, free, release and a U scribble through whatever view a hart has
//! loaded. The oracle is the model's own record of views (every saved, picked and loaded one on either hart), never
//! the allocator's bookkeeping: a block the allocator frees must be reachable by none of them, and a page it grants
//! must read zero. Two deliberately broken protocols (publish without a reload, an ack without a sequence number) show
//! the oracle catches what it is meant to.
use super::*;
use std::format;
use std::string::String;
use std::vec;

/// One view: a grant of one block, with its sequence number.
#[derive(Clone, Copy, Debug)]
struct ViewM {
    owner: usize,
    seq: u32,
    block: Block,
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
    /// Every view of this hart that could reach memory now or later.
    fn views(&self) -> impl Iterator<Item = &ViewM> {
        self.saved.iter().chain(self.loaded.iter()).chain(self.picked.iter())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mutant {
    None,
    /// The hart publishes a drop at once, without waiting for a reload.
    PublishOnDrop,
    /// Acks carry no sequence number: any drop of an owner covers every grant.
    NoSeq,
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
    Drop {
        hart: usize,
        owner: usize,
    },
    Begin {
        hart: usize,
        pick: usize,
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
        3 => (h.clone(), any::<usize>()).prop_map(|(hart, pick)| Op::Begin { hart, pick }),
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
    issued: Vec<(Handle, Block)>,
    mutant: Mutant,
}

fn reachable(m: &Model, b: &Block) -> Option<String> {
    for (h, hart) in m.harts.iter().enumerate() {
        if let Some(v) = hart.views().find(|v| overlaps(v.block.off, v.block.len, b.off, b.len)) {
            return Some(format!("hart {h} still holds {v:x?} over freed {b:x?}"));
        }
    }
    None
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
        }
    }

    /// Mostly a live, unrevoked handle (so runs reach reaps), sometimes any handle ever issued (stale and revoked
    /// ones must be refused).
    fn pick(&self, pick: usize) -> Option<(Handle, Block)> {
        let live: Vec<(Handle, Block)> =
            self.issued.iter().copied().filter(|(h, b)| self.a.block(b.owner, *h).is_some()).collect();
        let from = if pick.is_multiple_of(4) || live.is_empty() { &self.issued } else { &live };
        from.get((pick / 4) % from.len().max(1)).copied()
    }

    /// The blocks of `before` no longer live: what was just freed. Each must be out of every view.
    fn check_freed(&self, before: &[Block]) -> Result<(), String> {
        let now: Vec<Block> = self.a.blocks().collect();
        for b in before.iter().filter(|b| !now.contains(b)) {
            if let Some(e) = reachable(self, b) {
                return Err(e);
            }
        }
        Ok(())
    }

    fn step(&mut self, op: &Op) -> Result<(), String> {
        let before: Vec<Block> = self.a.blocks().collect();
        match *op {
            Op::Alloc { owner, exec, pages_log2 } => {
                let kind = if exec { Kind::Exec } else { Kind::Data };
                if let Ok((h, b)) = self.a.alloc(owner, kind, PAGE << pages_log2, &mut self.mem) {
                    if !self.mem.all(&b, 0) {
                        return Err(format!("{b:x?} granted dirty"));
                    }
                    self.issued.push((h, b));
                }
            }
            Op::Grant { pick, hart } => {
                let Some((h, b)) = self.pick(pick) else { return Ok(()) };
                let live = self.a.blocks().any(|x| x == b);
                match self.a.grant(b.owner, h, hart) {
                    Ok((g, seq)) => {
                        if !live || g != b {
                            return Err(format!("granted {g:x?} for a dead or other handle"));
                        }
                        self.harts[hart].saved.push(ViewM { owner: b.owner, seq, block: b });
                    }
                    Err(Error::Revoked) | Err(Error::BadHandle) => {}
                    Err(e) => return Err(format!("grant: {e:?}")),
                }
            }
            Op::Drop { hart, owner } => {
                let hm = &mut self.harts[hart];
                if hm.phase != Phase::Idle {
                    return Ok(()); // a hart is sequential: no drop in the middle of its own reload
                }
                let seq = hm.saved.iter().filter(|v| v.owner == owner).map(|v| v.seq).max();
                hm.saved.retain(|v| v.owner != owner);
                if let Some(seq) = seq {
                    hm.drops.dropped(owner, seq);
                    if self.mutant == Mutant::PublishOnDrop {
                        let d = hm.drops.take();
                        d.publish(|o, s| self.acks.0[hart][o] = self.acks.0[hart][o].max(s));
                    }
                }
            }
            Op::Begin { hart, pick } => {
                let hm = &mut self.harts[hart];
                if hm.phase == Phase::Idle {
                    // One of its saved views, or (the extra pick) one with no PSRAM, like the stub or another slot.
                    hm.picked = hm.saved.get(pick % (hm.saved.len() + 1)).copied();
                    hm.taken = hm.drops.take();
                    hm.phase = Phase::Begun;
                }
            }
            Op::Write { hart } => {
                let hm = &mut self.harts[hart];
                if hm.phase == Phase::Begun {
                    hm.loaded = hm.picked.take();
                    hm.phase = Phase::Written;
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
                    for op in [Op::Begin { hart, pick }, Op::Write { hart }, Op::Publish { hart }] {
                        self.step(&op)?;
                    }
                }
            }
            Op::Revoke { owner } => self.a.revoke(owner),
            Op::Free { pick } => {
                let Some((h, b)) = self.pick(pick) else { return Ok(()) };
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// No interleaving of grants, drops, reloads, revokes and reaps on two harts frees a block that a saved, picked or
    /// loaded view still reaches, and no page is ever granted dirty (a scribble through a stale view would show).
    #[test]
    fn no_reap_while_any_view_reaches_the_block(ops in proptest::collection::vec(op(), 1..120)) {
        let r = run(Mutant::None, &ops);
        prop_assert!(r.is_ok(), "{}", r.unwrap_err());
    }

    /// From any state, the full protocol reaps everything: each hart finishes its reload, drops every owner's views
    /// and reloads with no PSRAM; then every release goes through (checked by the same oracle) and every block left
    /// reads zero the next time it is granted. Every case ends in reaps of granted blocks, mid-flight ones included.
    #[test]
    fn the_protocol_always_reaps_in_the_end(ops in proptest::collection::vec(op(), 1..120)) {
        let mut m = Model::new(Mutant::None);
        for op in &ops {
            let r = m.step(op);
            prop_assert!(r.is_ok(), "{}", r.unwrap_err());
        }
        for hart in 0..HARTS {
            let mut tail = vec![Op::Write { hart }, Op::Publish { hart }];
            tail.extend((0..MOWNERS).map(|owner| Op::Drop { hart, owner }));
            tail.push(Op::Reload { hart, pick: usize::MAX });
            for op in &tail {
                let r = m.step(op);
                prop_assert!(r.is_ok(), "{}", r.unwrap_err());
            }
        }
        for owner in 0..MOWNERS {
            let r = m.step(&Op::Release { owner });
            prop_assert!(r.is_ok(), "{}", r.unwrap_err());
            prop_assert!(m.a.blocks().all(|b| b.owner != owner), "owner {} not reaped", owner);
        }
    }
}

/// Owner 0's data block granted to hart 1, loaded there, then its process ends (the views are dropped).
fn loaded_on_core1() -> Vec<Op> {
    std::vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 0, hart: 1 },
        Op::Begin { hart: 1, pick: 0 },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Drop { hart: 1, owner: 0 },
    ]
}

#[test]
fn the_oracle_catches_a_publish_without_a_reload_and_an_ack_without_a_seq() {
    let mut ops = loaded_on_core1();
    ops.push(Op::Release { owner: 0 });
    assert!(run(Mutant::None, &ops).is_ok(), "the real protocol refuses the reap: the view is still loaded");
    let e = run(Mutant::PublishOnDrop, &ops).expect_err("a publish before the reload must be caught");
    assert!(e.contains("hart 1 still holds"), "{e}");
    // Without any drop at all: an ack from an owner's earlier life must not cover the new grant.
    let stale = std::vec![
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 0, hart: 1 },
        Op::Drop { hart: 1, owner: 0 },
        Op::Begin { hart: 1, pick: 0 },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Release { owner: 0 },
        Op::Alloc { owner: 0, exec: false, pages_log2: 0 },
        Op::Grant { pick: 1, hart: 1 },
        Op::Begin { hart: 1, pick: 0 },
        Op::Write { hart: 1 },
        Op::Publish { hart: 1 },
        Op::Release { owner: 0 },
    ];
    assert!(run(Mutant::None, &stale).is_ok());
    let e = run(Mutant::NoSeq, &stale).expect_err("an ack without a sequence number must be caught");
    assert!(e.contains("hart 1 still holds"), "{e}");
}

#[test]
fn the_full_protocol_reaps_and_the_block_comes_back_zero() {
    let mut m = Model::new(Mutant::None);
    for op in loaded_on_core1() {
        m.step(&op).unwrap();
    }
    m.step(&Op::Scribble { hart: 1 }).unwrap();
    let (h, b) = m.issued[0];
    assert_eq!(m.a.release_owner(0, &m.acks, &mut m.mem), Err(Error::InView), "dropped, not reloaded");
    assert_eq!(m.a.grant(0, h, 1), Err(Error::Revoked), "a refused reap leaves the owner revoked");
    // Core 1 reloads with a view that has no PSRAM: now the reap goes through and zeroes the block.
    for op in [Op::Begin { hart: 1, pick: usize::MAX }, Op::Write { hart: 1 }] {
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
    let (h, _) = m.issued[1];
    let (_, s0) = m.a.grant(1, h, 0).unwrap();
    let (_, s1) = m.a.grant(1, h, 1).unwrap();
    assert!(s1 > s0);
    m.acks.0[0][1] = s0;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "hart 1 has not acknowledged");
    m.acks.0[1][1] = s1 - 1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Err(Error::InView), "an older grant's ack");
    m.acks.0[1][1] = s1;
    assert_eq!(m.a.free(1, h, &m.acks, &mut m.mem), Ok(true));
    assert_eq!(m.a.grant(1, h, 2), Err(Error::BadHandle));
}
