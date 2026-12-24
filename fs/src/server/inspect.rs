//! The structural check over the wire (#960, INSPECT): the rights, the order, the answers while it runs, and the
//! volume's way out and back.
//!
//! The check takes a minute or so on a large card and this process has one thread. So START is answered at once and the
//! serve loop then runs [`Server::run_inspection`], whose watch looks at the request queue between two reads: [`Checking`]
//! answers there, without the server. Nobody else has the volume meanwhile: it is not mounted, and everything but the
//! asking connection's INSPECT is EBUSY.
use super::{refuse, Medium, Peer, Policy, Server};
use crate::fatcheck::{Inspected, Verdict, Watch};
use crate::{Backend, BlockDevice};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at, MSG_MAX};
use lichen_abi::svc::fs::{Inspect, InspectState, Inspection, Reply, Request};

impl From<Verdict> for InspectState {
    fn from(v: Verdict) -> Self {
        match v {
            Verdict::Clean => Self::Clean,
            Verdict::Found => Self::Found,
            Verdict::Kept => Self::Kept,
            Verdict::Stopped => Self::Stopped,
            Verdict::Failed => Self::Failed,
        }
    }
}

/// What requests get while a check runs.
#[derive(Clone, Copy, Debug)]
pub struct Checking {
    owner: u32,
    unclosed: bool,
    stop: bool,
}

impl Checking {
    /// The answer to the request in `buf[..len]`, as `Server::serve`. The check is `permille` done.
    pub fn serve(&mut self, peer: &Peer, buf: &mut [u8; MSG_MAX], len: usize, permille: u16) -> usize {
        let (h, act) = match buf.get(..len).map(decode::<Request>) {
            // one check at a time: a second start is refused, the owner's too
            Some(Ok((h, Ok(Request::Inspect { act })))) if peer.badge == self.owner && act != Inspect::Start => {
                (h, act)
            }
            Some(Err(e)) => return refuse(buf, len, e.errno()),
            _ => return refuse(buf, len, err::EBUSY),
        };
        self.stop |= act == Inspect::Stop;
        let now = Inspection { state: InspectState::Running, unclosed: self.unclosed, permille, findings: 0, first: 0 };
        encode_at(&Reply::Inspected(now), h.version, h.txn, buf).unwrap_or(0)
    }

    /// The connection `badge` closed: with the asking one goes the reason to check.
    pub fn closed(&mut self, badge: u32) {
        self.stop |= badge == self.owner;
    }

    /// Ends the check at the next look: a power-off, or notices were lost and the asking connection may be gone.
    pub fn stop(&mut self) {
        self.stop = true;
    }

    pub fn stopped(&self) -> bool {
        self.stop
    }
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    /// INSPECT outside a check.
    pub(super) fn inspection(&mut self, c: &Peer, act: Inspect) -> Result<Inspection, isize> {
        if !self.policy.inspects(c) {
            return Err(err::EACCES);
        }
        // ordered and not begun: as while it runs
        if self.ordered.is_some_and(|owner| owner != c.badge || act == Inspect::Start) {
            return Err(err::EBUSY);
        }
        if act == Inspect::Stop {
            self.ordered = None;
        }
        let generation = self.current_card()?.generation;
        let v = self.volume()?;
        let unclosed = v.unclosed();
        if act == Inspect::Start {
            let _ = unclosed.ok_or(err::ENOTSUP)?;
            // The volume goes away under an open file. A system app is asked to finish first; an installed one cannot
            // hold the check up: its files are written out and closed (`run_inspection`), and its ids are void.
            if self.system_holds() || self.waiting.is_some() {
                return Err(err::EBUSY);
            }
            self.ordered = Some(c.badge);
        }
        let last = self.inspected.filter(|(g, _)| *g == generation).map(|(_, r)| r);
        let state = match (self.ordered, last) {
            (Some(_), _) => InspectState::Running,
            (None, Some(r)) => r.verdict.into(),
            (None, None) => InspectState::None,
        };
        let (findings, first) = last.filter(|_| self.ordered.is_none()).map_or((0, 0), |r| (r.findings, r.first));
        Ok(Inspection { state, unclosed: unclosed == Some(true), permille: 0, findings, first })
    }

    /// The check a request asked for, once: the caller now runs it.
    pub fn start_inspection(&mut self) -> Option<Checking> {
        let owner = self.ordered.take()?;
        let unclosed = self.vol.as_ref().and_then(|v| v.unclosed()) == Some(true);
        Some(Checking { owner, unclosed, stop: false })
    }

    /// Runs the check with the volume out of use, mounts it again and keeps the result for INSPECT while the same
    /// card is in. All connections start
    /// afresh afterwards, so nobody holds an id of the mount that ended, and a close notice that comes during the check
    /// finds nothing to end. An empty `scratch` (no memory) is a failed check.
    pub fn run_inspection(&mut self, scratch: &mut [u8], watch: &mut dyn Watch) -> Inspected {
        self.lost();
        let checked = self.mounted_gen;
        let r = self.inspect_unmounted(scratch, watch).unwrap_or(Inspected::of(Verdict::Failed));
        self.refused = None;
        self.probe();
        // about the card that was looked at: one that came up meanwhile starts without a result
        self.inspected = (self.medium.card().generation == checked).then_some((checked, r));
        r
    }

    fn inspect_unmounted(&mut self, scratch: &mut [u8], watch: &mut dyn Watch) -> Option<Inspected> {
        self.current_card().ok()?;
        // what cannot be written now is not looked at either: the check would judge a volume that is about to change
        self.vol.take()?.unmount().ok()?;
        let (dev, token) = self.medium.attach()?;
        // the card the volume was on, not one that came up since
        if dev.stamp().is_some_and(|s| s.generation != self.mounted_gen) {
            return None;
        }
        B::inspect(dev, token, scratch, watch).ok()
    }
}

#[cfg(test)]
mod tests;
