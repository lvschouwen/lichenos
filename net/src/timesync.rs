//! The time sync of the net service (#872, #764): SNTP over the stack's own UDP sockets, no client in between. It owns one
//! owner slot (`SERVICE_OWNER`, never given to a client), one UDP socket at a time and one lookup. The process around it makes
//! the calls to the system service: `TIME_GET` when a sample arrives, `TIME_SET` for an `Event::Set`, `TIME_SYNC` for the
//! outcome Status shows.
//!
//! Order of sources: the servers the network offered (DHCP option 42, the network's own clock, no DNS needed), then one fixed
//! public name resolved by DNS. Each source gets one request and 3 s; a refusal, a Kiss-o'-Death, a silent server or a socket
//! error moves on to the next. The request carries only a random nonce (no clock reading leaves the badge), and a reply counts
//! only from the address and port that was asked.
//!
//! When it runs (`Schedule`): 5 s after start, then every hour once the clock is known; back-off 10 s doubling to an hour
//! (a quarter of one while the clock is unknown) while it fails or the servers disagree, short again when an address comes
//! back, once in a quarter of an hour; 30 min after a Kiss-o'-Death. Without
//! an address on the interface it only checks again in 5 s.
//!
//! With no random nonce (the random service is not up) nothing is sent: a predictable nonce lets an off-path forger answer.
use crate::dev::Link;
use crate::sntp::schedule::{Outcome, Schedule};
use crate::sntp::{self, Decision, Policy, Reply, Wall};
use crate::stack::{NetStack, SERVICE_OWNER};
use crate::types::{AddrList, Caps, DnsId, DnsState, Error, Family, Quota, Sock};
use core::net::IpAddr;

/// The fallback name, resolved by DNS when no offered server answers. `2.` has AAAA records, which an IPv6-only network needs.
pub const FALLBACK: &str = "2.pool.ntp.org";
/// How long one source has to answer.
pub const ASK_MS: u64 = 3_000;
/// How long the fallback lookup may take.
pub const RESOLVE_MS: u64 = 8_000;
/// Added to the sample's uncertainty: the calls between the reply and the clock being set.
pub const APPLY_US: u64 = 20_000;

/// What the process must do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// Call TIME_SET with this reading (source `Network`), then `TimeSync::applied`.
    Set { utc_us: u64, uncertainty_us: u64 },
    /// An attempt ended without setting the clock: report this outcome (TIME_SYNC).
    Done(Outcome),
}

#[derive(Clone, Copy)]
enum Phase {
    Idle,
    /// One request out to `server`, waiting for its answer.
    Ask {
        sock: Sock,
        server: IpAddr,
        nonce: u64,
        t1_us: u64,
        deadline_ms: u64,
    },
    Resolve {
        id: DnsId,
        deadline_ms: u64,
    },
}

pub struct TimeSync {
    sched: Schedule,
    policy: Policy,
    phase: Phase,
    offered: bool,
    list: AddrList,
    /// Sources tried in this list so far, and where its walk starts: a far sample's second opinion, asked soon after, starts
    /// at the next server.
    idx: usize,
    base: usize,
    rot: usize,
    kod: bool,
    /// The interface had an address at the last step.
    online: bool,
}

impl TimeSync {
    pub const fn new() -> Self {
        TimeSync {
            sched: Schedule::new(),
            policy: Policy::new(),
            phase: Phase::Idle,
            offered: true,
            list: AddrList::new(),
            idx: 0,
            base: 0,
            rot: 0,
            kod: false,
            online: false,
        }
    }

    /// Registers the service's own owner slot with room for one UDP socket and one lookup. Call once, before `poll`.
    pub fn register<L: Link>(net: &mut NetStack<'_, L>) -> Result<(), Error> {
        let bytes = 2 * net.class.udp_buf as u32;
        net.register_owner(SERVICE_OWNER, Caps::CONNECT.with(Caps::UDP), Quota { sockets: 1, bytes, dns: 1 })
    }

    /// The last outcome and when it ended (µs on the process's monotonic clock).
    pub fn last(&self) -> (Outcome, u64) {
        self.sched.last()
    }

    /// The process set the clock after an `Event::Set`.
    pub fn applied(&mut self, now_ms: u64) {
        self.sched.done(now_ms * 1000, Outcome::Set, true);
    }

    /// The process could not set the clock after an `Event::Set`.
    pub fn failed_to_set(&mut self, now_ms: u64) -> Event {
        self.sched.done(now_ms * 1000, Outcome::Failed, false);
        Event::Done(Outcome::Failed)
    }

    /// Runs the machine one step. `nonce` makes 64 random bits for a request (called once per request, never otherwise),
    /// `None` when there are none. `wall` reads the clock
    /// (TIME_GET) and is called only when a believable sample has arrived or an attempt has failed.
    pub fn poll<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
        wall: &mut dyn FnMut() -> Option<Wall>,
    ) -> Option<Event> {
        let st = net.status();
        let online = st.ipv4.is_some() || st.global6.is_some();
        if online && !self.online {
            self.sched.new_network(now_ms * 1000);
        }
        self.online = online;
        let ev = match self.phase {
            Phase::Idle => self.start(net, now_ms, nonce),
            Phase::Resolve { id, deadline_ms } => self.resolving(net, now_ms, nonce, id, deadline_ms),
            Phase::Ask { sock, server, nonce: n, t1_us, deadline_ms } => {
                self.asking(net, now_ms, nonce, wall, (sock, server, n, t1_us, deadline_ms))
            }
        };
        if ev == Some(Event::Done(Outcome::Failed)) && wall().is_some_and(|w| !w.known) {
            self.sched.clock_unknown(now_ms * 1000);
        }
        ev
    }

    fn start<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
    ) -> Option<Event> {
        let now_us = now_ms * 1000;
        if !self.sched.due(now_us) {
            return None;
        }
        let st = net.status();
        if st.ipv4.is_none() && st.global6.is_none() {
            return Some(self.finish(now_us, Outcome::NoNetwork, false));
        }
        self.kod = false;
        self.offered = true;
        self.list = st.ntp;
        self.idx = 0;
        self.base = self.rot;
        self.rot = self.rot.wrapping_add(1);
        self.next_source(net, now_ms, nonce)
    }

    /// Asks the next source of the list, or moves to the fallback lookup when the offered ones are used up, or ends the attempt.
    fn next_source<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
    ) -> Option<Event> {
        let now_us = now_ms * 1000;
        let n = self.list.len();
        if self.idx < n
            && let Some(server) = self.list.get((self.base + self.idx) % n)
        {
            return self.ask(net, now_ms, nonce, server);
        }
        if self.offered {
            self.offered = false;
            return match net.dns_query(SERVICE_OWNER, FALLBACK, Family::Any) {
                Ok(id) => {
                    self.phase = Phase::Resolve { id, deadline_ms: now_ms + RESOLVE_MS };
                    None
                }
                Err(_) => Some(self.fail(now_us)),
            };
        }
        Some(self.fail(now_us))
    }

    fn fail(&mut self, now_us: u64) -> Event {
        let o = if self.kod { Outcome::Kod } else { Outcome::Failed };
        self.finish(now_us, o, false)
    }

    fn finish(&mut self, now_us: u64, o: Outcome, known: bool) -> Event {
        self.phase = Phase::Idle;
        self.sched.done(now_us, o, known);
        Event::Done(o)
    }

    fn ask<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
        server: IpAddr,
    ) -> Option<Event> {
        let Some(n) = nonce() else { return Some(self.fail(now_ms * 1000)) };
        let fam = if server.is_ipv6() { Family::V6 } else { Family::V4 };
        let sent = net.udp_open(SERVICE_OWNER, fam).and_then(|s| {
            net.udp_send_to(SERVICE_OWNER, s, server, sntp::PORT, &sntp::request(n)).inspect_err(|_| {
                let _ = net.udp_release(SERVICE_OWNER, s);
            })?;
            Ok(s)
        });
        match sent {
            Ok(sock) => {
                self.phase = Phase::Ask { sock, server, nonce: n, t1_us: now_ms * 1000, deadline_ms: now_ms + ASK_MS };
                None
            }
            // this source cannot be reached from here (no route for its family, a full table): the next one
            Err(_) => {
                self.idx += 1;
                self.next_source(net, now_ms, nonce)
            }
        }
    }

    fn resolving<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
        id: DnsId,
        deadline_ms: u64,
    ) -> Option<Event> {
        match net.dns_poll(SERVICE_OWNER, id) {
            Ok(DnsState::Pending) if now_ms < deadline_ms => None,
            Ok(DnsState::Done(list)) if !list.is_empty() => {
                let _ = net.dns_cancel(SERVICE_OWNER, id);
                // the family the host has an address for first
                self.list = if net.status().global6.is_some() { list.v6_first() } else { list };
                self.idx = 0;
                self.base = 0;
                self.next_source(net, now_ms, nonce)
            }
            _ => {
                let _ = net.dns_cancel(SERVICE_OWNER, id);
                Some(self.fail(now_ms * 1000))
            }
        }
    }

    fn asking<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
        wall: &mut dyn FnMut() -> Option<Wall>,
        (sock, server, n, t1_us, deadline_ms): (Sock, IpAddr, u64, u64, u64),
    ) -> Option<Event> {
        let now_us = now_ms * 1000;
        let mut buf = [0u8; 128];
        let got = loop {
            match net.udp_recv_from(SERVICE_OWNER, sock, &mut buf) {
                // an answer from anyone but the server and port we asked is dropped, not counted
                Ok((len, from, port)) if from == server && port == sntp::PORT => break Some(len),
                Ok(_) => continue,
                Err(Error::WouldBlock) => break None,
                Err(_) => {
                    let _ = net.udp_release(SERVICE_OWNER, sock);
                    self.idx += 1;
                    return self.next_source(net, now_ms, nonce);
                }
            }
        };
        let Some(len) = got else {
            if now_ms < deadline_ms {
                return None;
            }
            let _ = net.udp_release(SERVICE_OWNER, sock);
            self.idx += 1;
            return self.next_source(net, now_ms, nonce);
        };
        match sntp::parse(&buf[..len], n, t1_us, now_us) {
            Reply::Sample(s) => {
                let _ = net.udp_release(SERVICE_OWNER, sock);
                self.sample(net, now_ms, nonce, wall, (s, server))
            }
            // not an answer to this request: keep waiting for the real one until the deadline
            Reply::Refused(sntp::Refusal::Originate | sntp::Refusal::Short | sntp::Refusal::NotServerMode) => None,
            Reply::Kod(_) => {
                self.kod = true;
                let _ = net.udp_release(SERVICE_OWNER, sock);
                self.idx += 1;
                self.next_source(net, now_ms, nonce)
            }
            Reply::Refused(_) => {
                let _ = net.udp_release(SERVICE_OWNER, sock);
                self.idx += 1;
                self.next_source(net, now_ms, nonce)
            }
        }
    }

    fn sample<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        now_ms: u64,
        nonce: &mut dyn FnMut() -> Option<u64>,
        wall: &mut dyn FnMut() -> Option<Wall>,
        (s, server): (sntp::Sample, IpAddr),
    ) -> Option<Event> {
        let now_us = now_ms * 1000;
        // no reading of the clock: nothing can be decided, ask again later
        let Some(w) = wall() else { return Some(self.finish(now_us, Outcome::Failed, false)) };
        match self.policy.decide(&w, &s, now_us, server) {
            Decision::Set => {
                self.sched.hold(now_us);
                self.phase = Phase::Idle;
                Some(Event::Set { utc_us: s.utc_us, uncertainty_us: s.uncertainty_us.saturating_add(APPLY_US) })
            }
            Decision::Keep => Some(self.finish(now_us, Outcome::Kept, true)),
            Decision::Confirm => {
                self.sched.again_soon(now_us);
                self.phase = Phase::Idle;
                Some(Event::Done(Outcome::Kept))
            }
            // the network may offer this one server only: then the public name is the second opinion
            Decision::Another => {
                self.idx += 1;
                self.next_source(net, now_ms, nonce)
            }
        }
    }
}

impl Default for TimeSync {
    fn default() -> Self {
        Self::new()
    }
}
