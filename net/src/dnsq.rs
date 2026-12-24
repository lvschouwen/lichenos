//! DNS lookups (A and AAAA) and the dual-stack connect built on them.

use core::net::IpAddr;

use smoltcp::socket::dns::{self, GetQueryResultError, QueryHandle, StartQueryError};

use smoltcp::wire::DnsQueryType;

use crate::dev::Link;
use crate::ready::entered;
use crate::socks::HostJob;
use crate::stack::{NetStack, Phase, SERVICE_OWNER};
use crate::storage::{APP_LOOKUPS, APP_QUERIES, DNS_SLOTS};
use crate::types::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Q {
    Off,
    Pending,
    Ok,
    Failed,
}

#[derive(Clone, Copy)]
pub(crate) struct DnsJob {
    pub owner: Option<OwnerId>,
    pub gen_no: u8,
    pub a: (Q, Option<QueryHandle>),
    pub aaaa: (Q, Option<QueryHandle>),
    pub res: AddrList,
    pub started: u64,
    pub first_at: Option<u64>,
    pub fin: Option<DnsState>,
    /// The owner was told that it finished (`ready`).
    pub known: bool,
}

impl DnsJob {
    pub const FREE: DnsJob = DnsJob {
        owner: None,
        gen_no: 0,
        a: (Q::Off, None),
        aaaa: (Q::Off, None),
        res: AddrList::new(),
        started: 0,
        first_at: None,
        fin: None,
        known: false,
    };
}

impl<'a, L: Link> NetStack<'a, L> {
    /// Starts a lookup: A for `V4`, AAAA for `V6`, both for `Any` (answers come v6 first).
    pub fn dns_query(&mut self, owner: OwnerId, name: &str, family: Family) -> Result<DnsId, Error> {
        self.need(owner, Caps::CONNECT)?;
        let o = self.owner(owner)?;
        if o.dns >= o.quota.dns {
            return Err(Error::Quota);
        }
        let i = self.dnsq.iter().position(|j| j.owner.is_none()).ok_or(Error::NoSlot)?;
        if owner != SERVICE_OWNER {
            self.admit_app_lookup(owner, family)?;
        }
        if self.phase != Phase::Running {
            return Err(Error::NoRoute);
        }
        if self.dns_applied_empty() {
            return Err(Error::NoDns);
        }
        let mut job = DnsJob { owner: Some(owner), started: self.now_ms, ..self.dnsq[i] };
        if family != Family::V6 {
            job.a = (Q::Pending, Some(self.start_query(name, DnsQueryType::A)?));
        }
        if family != Family::V4 {
            match self.start_query(name, DnsQueryType::Aaaa) {
                Ok(h) => job.aaaa = (Q::Pending, Some(h)),
                Err(e) => {
                    if let Some(h) = job.a.1 {
                        self.sockets.get_mut::<dns::Socket>(self.dns_h).cancel_query(h);
                    }
                    return Err(e);
                }
            }
        }
        self.owner(owner)?.dns += 1;
        self.dnsq[i] = job;
        Ok(DnsId { idx: i as u8, gen_no: job.gen_no })
    }

    /// The apps together leave the time sync its lookup and that lookup's queries, and one app has at most half of
    /// theirs while another app is there (#968).
    fn admit_app_lookup(&self, owner: OwnerId, family: Family) -> Result<(), Error> {
        let apps = self.dnsq.iter().filter(|j| j.owner.is_some_and(|o| o != SERVICE_OWNER));
        let pending = |j: &DnsJob| usize::from(j.a.0 == Q::Pending) + usize::from(j.aaaa.0 == Q::Pending);
        let queries: usize = apps.clone().map(pending).sum();
        let needed = if family == Family::Any { 2 } else { 1 };
        let mine: usize = apps.clone().filter(|j| j.owner == Some(owner)).map(pending).sum();
        let mut ids = (0..).map(OwnerId).zip(&self.owners);
        let others = ids.any(|(id, o)| o.is_some() && id != owner && id != SERVICE_OWNER);
        let over_half = others && mine + needed > APP_QUERIES / 2;
        if apps.count() >= APP_LOOKUPS || queries + needed > APP_QUERIES || over_half {
            return Err(Error::NoSlot);
        }
        Ok(())
    }

    fn dns_applied_empty(&self) -> bool {
        self.status().dns.is_empty()
    }

    fn start_query(&mut self, name: &str, t: DnsQueryType) -> Result<QueryHandle, Error> {
        let iface = self.iface.as_mut().ok_or(Error::NoRoute)?;
        let s = self.sockets.get_mut::<dns::Socket>(self.dns_h);
        s.start_query(iface.context(), name, t).map_err(|e| match e {
            StartQueryError::NoFreeSlot => Error::NoSlot,
            StartQueryError::InvalidName | StartQueryError::NameTooLong => Error::Invalid,
        })
    }

    /// The lookup's state. A finished lookup is returned once and its slot freed.
    pub fn dns_poll(&mut self, owner: OwnerId, id: DnsId) -> Result<DnsState, Error> {
        let i = usize::from(id.idx);
        match self.dnsq.get(i) {
            Some(j) if j.owner == Some(owner) && j.gen_no == id.gen_no => {}
            _ => return Err(Error::Stale),
        }
        match self.dnsq[i].fin {
            None => Ok(DnsState::Pending),
            Some(f) => {
                self.free_dns(i);
                Ok(f)
            }
        }
    }

    pub fn dns_cancel(&mut self, owner: OwnerId, id: DnsId) -> Result<(), Error> {
        let i = usize::from(id.idx);
        match self.dnsq.get(i) {
            Some(j) if j.owner == Some(owner) && j.gen_no == id.gen_no => {
                self.free_dns(i);
                Ok(())
            }
            _ => Err(Error::Stale),
        }
    }

    /// Frees the lookup of a connect by name, if it is still that connect's: once answered its slot is anyone's.
    pub(crate) fn free_job_dns(&mut self, owner: Option<OwnerId>, job: &HostJob) {
        let i = usize::from(job.dns.idx);
        if owner.is_some() && self.dnsq.get(i).is_some_and(|d| d.owner == owner && d.gen_no == job.dns.gen_no) {
            self.free_dns(i);
        }
    }

    pub(crate) fn free_dns(&mut self, i: usize) {
        let Some(j) = self.dnsq.get(i).copied() else { return };
        let Some(owner) = j.owner else { return };
        let s = self.sockets.get_mut::<dns::Socket>(self.dns_h);
        for h in [j.a, j.aaaa].into_iter().filter(|q| q.0 == Q::Pending).filter_map(|q| q.1) {
            s.cancel_query(h);
        }
        if let Ok(o) = self.owner(owner) {
            o.dns = o.dns.saturating_sub(1);
        }
        self.dnsq[i] = DnsJob { gen_no: j.gen_no.wrapping_add(1), ..DnsJob::FREE };
    }

    /// When the first lookup under way runs out of time or of patience for its second family (`step_dns`).
    pub(crate) fn dns_deadline(&self) -> Option<u64> {
        let of = |j: &DnsJob| {
            let late = j.started.saturating_add(self.cfg.dns_timeout_ms);
            j.first_at.map_or(late, |t| t.saturating_add(self.cfg.dns_grace_ms).min(late))
        };
        self.dnsq.iter().filter(|j| j.owner.is_some() && j.fin.is_none()).map(of).min()
    }

    /// Collects answers; a lookup ends when every family answered, when the first answer's grace passed, or at
    /// the timeout.
    pub(crate) fn step_dns(&mut self) {
        let now = self.now_ms;
        for i in 0..DNS_SLOTS {
            let mut j = self.dnsq[i];
            if j.owner.is_none() || j.fin.is_some() {
                continue;
            }
            let s = self.sockets.get_mut::<dns::Socket>(self.dns_h);
            for q in [&mut j.a, &mut j.aaaa] {
                let (Q::Pending, Some(h)) = *q else { continue };
                match s.get_query_result(h) {
                    Ok(list) => {
                        for a in list.iter() {
                            j.res.push(IpAddr::from(*a));
                        }
                        q.0 = Q::Ok;
                    }
                    Err(GetQueryResultError::Failed) => q.0 = Q::Failed,
                    Err(GetQueryResultError::Pending) => {}
                }
            }
            let pending = [j.a.0, j.aaaa.0].contains(&Q::Pending);
            if !j.res.is_empty() && j.first_at.is_none() {
                j.first_at = Some(now);
            }
            let grace = j.first_at.is_some_and(|t| now >= t.saturating_add(self.cfg.dns_grace_ms));
            let late = now >= j.started.saturating_add(self.cfg.dns_timeout_ms);
            if pending && !grace && !late {
                self.dnsq[i] = j;
                continue;
            }
            for q in [&mut j.a, &mut j.aaaa] {
                if let (Q::Pending, Some(h)) = *q {
                    s.cancel_query(h);
                    q.0 = Q::Failed;
                }
            }
            j.fin = Some(if j.res.is_empty() {
                DnsState::Failed(if late { Error::TimedOut } else { Error::NotFound })
            } else {
                DnsState::Done(j.res.v6_first())
            });
            self.dnsq[i] = j;
        }
    }

    /// Connects to a host name: resolve per the socket's family, then try the addresses v6 first, each for
    /// `attempt_ms` (the last for what is left of `connect_timeout_ms`), falling back on refusal at once.
    pub fn tcp_connect_host(&mut self, owner: OwnerId, s: Sock, host: &str, port: u16) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        self.need(owner, Caps::CONNECT)?;
        if self.tcp[i].phase != TcpPhase::Idle {
            return Err(self.tcp_err(i).unwrap_or(Error::State));
        }
        if port == 0 {
            return Err(Error::Invalid);
        }
        let dns = self.dns_query(owner, host, self.tcp[i].family)?;
        let total = self.now_ms.saturating_add(self.cfg.connect_timeout_ms);
        let t = &mut self.tcp[i];
        t.phase = TcpPhase::Connecting;
        t.known = entered(TcpPhase::Connecting);
        t.job = Some(HostJob { dns, resolved: false, addrs: AddrList::new(), next: 0, port, total_deadline: total });
        Ok(())
    }

    /// Host jobs: take the lookup's answer, then drive the attempts' overall deadline.
    pub(crate) fn step_hosts(&mut self) {
        for i in 0..self.tcp.len() {
            let t = self.tcp[i];
            let (TcpPhase::Connecting, Some(job)) = (t.phase, t.job) else { continue };
            if self.now_ms >= job.total_deadline {
                self.attempt_failed_final(i, Error::TimedOut);
            } else if !job.resolved {
                self.step_resolving(i, job);
            }
        }
    }

    fn step_resolving(&mut self, i: usize, job: HostJob) {
        let Some(owner) = self.tcp[i].owner else { return };
        match self.dns_poll(owner, job.dns) {
            Ok(DnsState::Pending) => {}
            Ok(DnsState::Done(list)) => {
                let fam = self.tcp[i].family;
                let mut addrs = AddrList::new();
                for a in list.iter().filter(|a| fam.allows(a)) {
                    addrs.push(a);
                }
                if let Some(j) = self.tcp[i].job.as_mut() {
                    j.resolved = true;
                    j.addrs = addrs;
                }
                if !self.next_attempt(i) {
                    self.attempt_failed_final(i, Error::NoRoute);
                }
            }
            Ok(DnsState::Failed(e)) => self.attempt_failed_final(i, e),
            Err(_) => self.attempt_failed_final(i, Error::Stale),
        }
    }

    /// Starts the next usable address of the job; false when none is left.
    pub(crate) fn next_attempt(&mut self, i: usize) -> bool {
        let Some(mut job) = self.tcp[i].job else { return false };
        while let Some(addr) = job.addrs.get(job.next) {
            job.next += 1;
            self.tcp_sock(i).abort();
            if self.connect_to(i, addr, job.port).is_err() {
                continue;
            }
            let last = job.addrs.get(job.next).is_none();
            let t = &mut self.tcp[i];
            t.deadline = if last {
                job.total_deadline
            } else {
                self.now_ms.saturating_add(self.cfg.attempt_ms).min(job.total_deadline)
            };
            t.job = Some(job);
            return true;
        }
        self.tcp[i].job = Some(job);
        false
    }

    fn attempt_failed_final(&mut self, i: usize, err: Error) {
        let owner = self.tcp[i].owner;
        if let Some(j) = self.tcp[i].job.take() {
            self.free_job_dns(owner, &j);
        }
        self.attempt_failed(i, err);
    }
}
