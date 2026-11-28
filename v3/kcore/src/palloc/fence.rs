//! The reap fence (#664): how a hart tells core 0 that none of its PMP views, loaded or saved, still reaches an
//! owner's PSRAM. Pure logic; the kernel's `pmp` keeps one `Drops` per hart and publishes it into atomics that core 0
//! reads through `Acks`.
//!
//! The protocol, one direction only (the hart that holds the views publishes, core 0 only reads):
//! 1. Core 0 grants a block for hart h (`Palloc::grant`) and gets sequence number g; the view built from it goes into
//!    a process on h together with g.
//! 2. When h drops every view of owner o (the process ended), it records the highest g of those views
//!    (`Drops::dropped`). Nothing is published yet: the view may still be loaded in h's PMP.
//! 3. At h's next PMP reload, the pending drops are taken before the write (`take`) and published after the readback
//!    verified it (`publish`, release order). The view loaded then was picked after the drop, so it is not o's.
//! 4. Core 0 frees a block only when it is revoked (no grant after) and, for every hart it was granted to, the
//!    published value for its owner is at least the block's last grant there (acquire order). Then no view on that
//!    hart can reach it: the saved ones were dropped, the loaded one was replaced, and no new one can be built.
//!
//! A grant that is never acknowledged (a missing hook, a hart that never reloads) keeps its block forever: the fence
//! fails closed. Sequence numbers only grow, so an acknowledgement from an owner's earlier life never covers a grant
//! of its next one.
use super::OWNERS;

/// Harts that can hold a PMP view (the ESP32-P4's two cores).
pub const HARTS: usize = 2;

/// What the harts have published: for `owner`, the highest grant sequence number whose views `hart` dropped and then
/// reloaded its PMP past. 0 = nothing.
pub trait Acks {
    fn dropped(&self, hart: usize, owner: usize) -> u32;
}

/// One hart's drops that wait for its next verified PMP reload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Drops {
    pending: [u32; OWNERS],
    mask: u8,
}
const _: () = assert!(OWNERS <= 8, "Drops::mask holds one bit per owner");

impl Drops {
    pub const EMPTY: Drops = Drops { pending: [0; OWNERS], mask: 0 };

    /// The hart dropped every view of `owner` (saved and current), the newest built from grant `seq`. False for an
    /// owner out of range (nothing recorded, so its blocks stay).
    pub fn dropped(&mut self, owner: usize, seq: u32) -> bool {
        let Some(p) = self.pending.get_mut(owner) else { return false };
        *p = (*p).max(seq);
        self.mask |= 1 << owner;
        true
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
        let mut d = Drops::EMPTY;
        assert!(!d.any());
        assert!(d.dropped(3, 7) && d.dropped(3, 5) && d.dropped(1, 2));
        assert!(!d.dropped(OWNERS, 9), "out of range is refused");
        let taken = d.take();
        assert!(!d.any(), "taken drops are not published twice");
        d.dropped(0, 9);
        let mut out = std::vec::Vec::new();
        taken.publish(|o, s| out.push((o, s)));
        assert_eq!(out, [(1, 2), (3, 7)], "the highest seq per owner; the later drop waits");
        assert!(d.any());
    }
}
