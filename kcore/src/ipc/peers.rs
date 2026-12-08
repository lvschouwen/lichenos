//! PEER_CLOSED for U-mode servers (#625, owner decision (A), #724): per app endpoint, the peers whose messages it
//! delivered, up to `PEER_RING`; when one of them ends its entry becomes a pending notice that the endpoint's next
//! receive gets before any message (`recv::PEER_CLOSED`, out_badge and out_pid naming it). A peer the full ring could
//! not track is dropped (the newest): if it ends, the endpoint's notices are known to be incomplete, and the next
//! notice carries the sticky `recv::PEER_LOST` (a notice with PEER_LOST alone when none is pending), cleared once read.
//! The server then resyncs its client state. In-kernel services hear of a closed connection through
//! `Services::closed` instead.

/// Peers an endpoint tracks.
pub const PEER_RING: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Free,
    /// Delivered to the endpoint, still alive.
    Active,
    /// Ended: a notice waits for the endpoint's next receive.
    Closed,
}

#[derive(Clone, Copy, Debug, Default)]
struct Peer {
    state: State,
    place: u8,
    pid: u32,
    badge: u32,
}

/// One endpoint's peers. All-zero is the empty table (the router's `init_at` writes it that way).
#[derive(Clone, Copy, Debug, Default)]
pub struct Peers {
    /// The endpoint id the table belongs to: a new generation of the entry starts empty.
    id: u32,
    peers: [Peer; PEER_RING],
    /// Places that sent on the endpoint while the ring was full: their end is a lost notice.
    untracked: u32,
    lost: bool,
}

/// A notice for the endpoint's receiver: (badge, pid, peer closed, notices lost).
pub type Notice = (u32, u32, bool, bool);

impl Peers {
    pub const EMPTY: Peers = Peers {
        id: 0,
        peers: [Peer { state: State::Free, place: 0, pid: 0, badge: 0 }; PEER_RING],
        untracked: 0,
        lost: false,
    };

    fn for_id(&mut self, id: u32) -> &mut Self {
        if self.id != id {
            *self = Peers { id, ..Peers::default() };
        }
        self
    }

    /// A message of place `place` (pid, the badge it sent with) was delivered on endpoint `id`.
    pub fn delivered(&mut self, id: u32, place: usize, pid: u32, badge: u32) {
        debug_assert!(place < 32, "the router's PLACES_FIT keeps places below 32");
        let t = self.for_id(id);
        let known = |p: &Peer| p.state == State::Active && p.place as usize == place && p.badge == badge;
        if t.peers.iter().any(known) {
            return;
        }
        match t.peers.iter_mut().find(|p| p.state == State::Free) {
            Some(p) => *p = Peer { state: State::Active, place: place as u8, pid, badge },
            None => t.untracked |= 1 << place,
        }
    }

    /// Place `place`'s process ended: its entries become pending notices; an untracked send of it means a lost one.
    pub fn ended(&mut self, place: usize) {
        for p in self.peers.iter_mut().filter(|p| p.state == State::Active && p.place as usize == place) {
            p.state = State::Closed;
        }
        if self.untracked & 1 << place != 0 {
            self.untracked &= !(1 << place);
            self.lost = true;
        }
    }

    /// A live peer closed its connection to endpoint `id` without ending: the entry for (`place`, `badge`) becomes a
    /// pending notice; a sender the full ring never tracked means a lost one. Nothing for a peer never heard from.
    pub fn closed_by(&mut self, id: u32, place: usize, badge: u32) {
        if self.id != id {
            return;
        }
        let mine = |p: &Peer| p.state == State::Active && p.place as usize == place && p.badge == badge;
        match self.peers.iter_mut().find(|p| mine(p)) {
            Some(p) => p.state = State::Closed,
            None => self.lost |= self.untracked & 1 << place != 0,
        }
    }

    /// The endpoint id this table belongs to (0: never used).
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Whether the endpoint `id` has a notice for its next receive.
    pub fn pending(&self, id: u32) -> bool {
        self.id == id && (self.lost || self.peers.iter().any(|p| p.state == State::Closed))
    }

    /// The next notice of endpoint `id`, taken: the oldest closed peer (PEER_LOST on it if notices were lost), or
    /// PEER_LOST alone.
    pub fn take(&mut self, id: u32) -> Option<Notice> {
        if !self.pending(id) {
            return None;
        }
        let lost = core::mem::take(&mut self.lost);
        match self.peers.iter_mut().find(|p| p.state == State::Closed) {
            Some(p) => {
                let n = (p.badge, p.pid, true, lost);
                *p = Peer::default();
                Some(n)
            }
            None => Some((0, 0, false, lost)),
        }
    }

    /// Endpoint `id` has no receiver any more: nobody will read its notices.
    pub fn clear(&mut self, id: u32) {
        if self.id == id {
            *self = Peers::default();
        }
    }
}
