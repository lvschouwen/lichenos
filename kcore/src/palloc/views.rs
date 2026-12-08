//! One live PSRAM view per owner and hart (#670). Acknowledgements are prefixes of the grant sequence: a hart that
//! dropped a view tagged s acknowledges every grant of that owner to it up to s. That is exact only if the dropped view
//! was the owner's only view on that hart. So the allocator builds every PSRAM view, at most one live per (owner,
//! hart), and a replacement must hand the old view in (it is consumed; `View` is neither Copy nor Clone). The
//! replacement's tag is at least the old one's, so dropping it covers everything any predecessor held. A block is
//! exposed to a hart only once a view with it is built here (up to that view's tag), so a grant that never became a
//! view holds nothing back.
use super::{Acks, Error, Grant, Palloc};
use crate::pmp::Plan;
use crate::view::View;

impl Palloc {
    /// Build the PSRAM view `plan` (checked at `gran`) from `grants`, all for one owner and hart, each block still live
    /// and unrevoked. If that owner already has a live view on that hart (built, not yet acknowledged per `acks`), it
    /// must be the one in `replaces`, which is taken (consumed) on success and left in place on an error. Refused
    /// (`BadView`) when every grant is one the hart already acknowledged: grant the blocks again.
    #[must_use = "the view must be kept (and later passed to pmp::view_dropped), or its blocks are never reaped"]
    pub fn view(
        &mut self,
        plan: Plan,
        gran: u32,
        grants: &[Grant],
        replaces: &mut Option<View>,
        acks: &dyn Acks,
    ) -> Result<View, Error> {
        let t = grants.first().ok_or(Error::BadView)?.tag();
        let (o, h) = (t.owner(), t.hart());
        if !grants
            .iter()
            .all(|g| self.block(g.block.owner, g.handle) == Some(g.block) && !self.touches_kernel(&g.block))
        {
            return Err(Error::BadView);
        }
        let cur = self.live[o][h];
        let live = cur != 0 && acks.dropped(h, o) < cur;
        let old = replaces.as_ref().and_then(View::tag);
        let matches = old.is_some_and(|x| x.owner() == o && x.hart() == h && x.seq() == cur);
        if (live || replaces.is_some()) && !matches {
            return Err(Error::ViewLive);
        }
        let v = View::with_grants(plan, gran, grants, cur).ok_or(Error::BadView)?;
        // Every grant already acknowledged (an old grant reused after its view was dropped): the hart would refuse to
        // load it (`fence::may_load`), so refuse to build it. Grant the blocks again.
        if v.tag().is_some_and(|x| x.seq() <= acks.dropped(h, o)) {
            return Err(Error::BadView);
        }
        let seq = v.tag().map_or(cur, |x| x.seq());
        self.live[o][h] = seq;
        // The blocks are exposed to the hart from now on, up to this view's tag: dropping it (or the replacement that
        // inherits the tag) is what acknowledges them.
        for g in grants {
            if let Some(i) = self.lookup(g.block.owner, g.handle) {
                self.slots[i].exposed[h] = self.slots[i].exposed[h].max(seq);
            }
        }
        *replaces = None;
        Ok(v)
    }
}
