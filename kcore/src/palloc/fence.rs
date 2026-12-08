//! The reap fence (#664, #670): how a hart tells core 0 that none of its PMP views, loaded or saved, still reaches an
//! owner's PSRAM. Pure logic; the kernel's `pmp` keeps one `Drops` per hart and publishes it into atomics that core 0
//! reads through `Acks`.
//!
//! The protocol, one direction only (the hart that holds the views publishes, core 0 only reads):
//! 1. Core 0 grants a block for hart h (`Palloc::grant`): a `Grant` tagged (h, owner o, sequence number g). Core 0
//!    builds the view from grants (`Palloc::view`): one live view per (o, h), a replacement consumes the old one and
//!    inherits its tag, and the block is exposed to h up to the view's tag. A view reaching PSRAM any other way is
//!    refused.
//! 2. When h drops a view, its tag is recorded (`Drops::dropped`, from the view itself, never from an argument).
//!    Nothing is published yet: the view may still be loaded in h's PMP.
//! 3. At h's next PMP reload, the pending drops are taken before the write (`take`) and published after the readback
//!    verified it (`publish`, release order). The reload refuses (`may_load`, the kernel halts) a view of another
//!    hart, or a view of o whose sequence number a drop already covers: so neither a view left behind in a PCB nor the
//!    dropped one itself can be loaded again, and the view loaded at publish time is not one the ack covers.
//! 4. Core 0 frees a block only when it is revoked (no grant after) and, for every hart a view with it was built for,
//!    the published value for its owner is at least the tag of the newest such view (acquire order). Then no view on
//!    that hart can reach it: its one live view (and every predecessor it replaced) was dropped, the loaded one was
//!    replaced, and no new one can be built.
//!
//! A view that is never acknowledged (a missing hook, a hart that never reloads) keeps its blocks forever: the fence
//! fails closed. Sequence numbers only grow, so an acknowledgement from an owner's earlier life never covers a grant
//! of its next one.
use super::OWNERS;

/// Harts that can hold a PMP view (the ESP32-P4's two cores).
pub const HARTS: usize = 2;

/// Where a view's PSRAM came from: the hart it is for, the owner, the newest grant in it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tag {
    pub(crate) hart: u8,
    pub(crate) owner: u8,
    pub(crate) seq: u32,
}
impl Tag {
    pub fn hart(&self) -> usize {
        self.hart as usize
    }
    pub fn owner(&self) -> usize {
        self.owner as usize
    }
    pub fn seq(&self) -> u32 {
        self.seq
    }
}

/// May `hart` load a view tagged `t`, when the highest sequence number acknowledged or pending for `t`'s owner on
/// this hart is `acked`? Only a view for this hart, newer than every drop of its owner: a dropped view (or an older
/// one left behind) never comes back.
pub fn may_load(t: &Tag, hart: usize, acked: u32) -> bool {
    t.hart() == hart && t.seq > acked
}

/// What the harts have published: for `owner`, the highest grant sequence number whose views `hart` dropped and then
/// reloaded its PMP past. 0 = nothing.
pub trait Acks {
    fn dropped(&self, hart: usize, owner: usize) -> u32;
}

/// One hart's drops that wait for its next verified PMP reload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Drops {
    pending: [u32; OWNERS],
    mask: u16,
}
const _: () = assert!(OWNERS <= 16, "Drops::mask holds one bit per owner");

impl Drops {
    pub const EMPTY: Drops = Drops { pending: [0; OWNERS], mask: 0 };

    /// The hart dropped a view tagged `t`. Its owner's views up to `t.seq` are acknowledged at the next reload,
    /// older ones still in a PCB included: `may_load` refuses those from now on.
    pub fn dropped(&mut self, t: &Tag) {
        let o = t.owner();
        self.pending[o] = self.pending[o].max(t.seq);
        self.mask |= 1 << o;
    }

    /// The newest dropped sequence number pending for `owner` (0: none).
    pub fn pending(&self, owner: usize) -> u32 {
        self.pending.get(owner).copied().unwrap_or(0)
    }

    /// Anything to publish? (The switch path's only cost when nothing was dropped: one load and a branch.)
    pub fn any(&self) -> bool {
        self.mask != 0
    }

    /// A PMP reload starts: the drops it will publish once verified. Later drops wait for the reload after it.
    pub fn take(&mut self) -> Drops {
        core::mem::replace(self, Drops::EMPTY)
    }

    /// The reload was verified: hand each pending (owner, seq) to `put`, which stores it as the hart's published value
    /// (never lowering it).
    pub fn publish(&self, mut put: impl FnMut(usize, u32)) {
        for o in (0..OWNERS).filter(|o| self.mask & (1 << o) != 0) {
            put(o, self.pending[o]);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn a_drop_is_published_only_by_the_reload_that_took_it() {
        let t = |owner, seq| Tag { hart: 0, owner, seq };
        let mut d = Drops::EMPTY;
        assert!(!d.any());
        d.dropped(&t(3, 7));
        d.dropped(&t(3, 5));
        d.dropped(&t(1, 2));
        assert_eq!(d.pending(3), 7);
        let taken = d.take();
        assert!(!d.any(), "taken drops are not published twice");
        d.dropped(&t(0, 9));
        let mut out = std::vec::Vec::new();
        taken.publish(|o, s| out.push((o, s)));
        assert_eq!(out, [(1, 2), (3, 7)], "the highest seq per owner; the later drop waits");
        assert!(d.any());
    }

    #[test]
    fn the_last_owner_publishes_too() {
        let mut d = Drops::EMPTY;
        d.dropped(&Tag { hart: 1, owner: (OWNERS - 1) as u8, seq: 3 });
        let mut out = std::vec::Vec::new();
        d.take().publish(|o, s| out.push((o, s)));
        assert_eq!(out, [(OWNERS - 1, 3)]);
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;

    #[test]
    fn a_view_loads_only_on_its_hart_and_only_while_no_drop_covers_it() {
        let t = Tag { hart: 1, owner: 2, seq: 5 };
        assert!(may_load(&t, 1, 4));
        assert!(!may_load(&t, 0, 0), "another hart's view");
        assert!(!may_load(&t, 1, 5), "the dropped view itself");
        assert!(!may_load(&t, 1, 9), "an older view left behind by a later drop");
    }
}
