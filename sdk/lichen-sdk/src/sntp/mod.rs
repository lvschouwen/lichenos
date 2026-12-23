//! SNTP client (#872): one 48-byte UDP exchange over the net service's sockets (#770), the checks that make a reply believable,
//! and the policy that turns a sample into a `TIME_SET`. Unauthenticated: the clock it sets is `Network` (state
//! `Estimated`), never `NetworkAuth`; NTS is out of scope.
//!
//! **What makes a reply believable** (`parse`): server mode, version 3 or 4, no leap alarm, a stratum of 1..=15 (stratum 0 is a
//! Kiss-o'-Death: `Kod`, with its code, and the caller must back off), an originate timestamp equal to the random 64-bit
//! value this request sent (so an off-path forger who cannot see the request cannot answer it), a transmit time after the
//! receive time, a round trip within `MAX_DELAY_US`, a bounded root dispersion, and a result between 2025 and 2100 (the bounds
//! `TIME_SET` itself enforces). Anything else is `Refused(reason)`: nothing is set.
//!
//! **Time without a wall clock.** The client needs only its monotonic clock: with the local send and receive instants
//! `t1`, `t4` and the server's `T2`, `T3`, `delay = (t4 - t1) - (T3 - T2)` and the time at `t4` is `T3 + delay / 2`; the
//! uncertainty is `delay / 2` plus half the root delay plus the root dispersion.
//!
//! **Policy** (`Policy::decide`): an unknown clock takes any plausible sample; a known one keeps itself when the sample is
//! within its own uncertainty (no jitter) and steps for a difference up to a day. A larger one needs a second sample from
//! another server within a minute that agrees within a second (`Confirm`). So do the smaller steps once those taken on one
//! server's word add up to more than a day, counted with their direction, so that one bad or hostile server cannot walk a
//! set clock away sync by sync (#965). What the server that caused it says again is no second opinion (`Another`). Servers
//! are told apart by address: pass `Policy::waiting_on` to the next `query_sources`, so that another one is asked.
//!
//! What this does not stop: two addresses that agree move the clock anywhere within the bounds `parse` checks, and an
//! unknown clock takes the first sample. The count lasts as long as the `Policy`.
use crate::abi::svc::system::{ClockState, TimeSource};
use crate::net::{Addrs, Family, Net, Socket};
use crate::os::{Error, Os, Result};
use crate::system::{System, WallTime};
use core::net::IpAddr;

/// The NTP port.
pub const PORT: u16 = 123;
/// Packet length (no extension fields, no MAC).
pub const LEN: usize = 48;
/// Largest round trip a sample may have (microseconds): beyond it the delay says nothing about the path.
pub const MAX_DELAY_US: u64 = 2_000_000;
/// Largest root dispersion accepted (microseconds).
pub const MAX_DISPERSION_US: u64 = 5_000_000;
/// Seconds between 1900-01-01 (NTP) and 1970-01-01 (Unix).
const NTP_TO_UNIX: u64 = 2_208_988_800;
/// 2025-01-01 and 2100-01-01 in microseconds since the Unix epoch.
const MIN_UTC_US: u64 = 1_735_689_600_000_000;
const MAX_UTC_US: u64 = 4_102_444_800_000_000;
/// A difference above this needs a second opinion.
pub const STEP_LIMIT_US: u64 = 86_400_000_000;
/// Smallest difference worth setting (microseconds) when the clock's own uncertainty is smaller.
pub const DEADBAND_US: u64 = 50_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Short,
    NotServerMode,
    Version,
    /// The server says it is unsynchronized (leap indicator 3).
    LeapAlarm,
    /// Stratum 16 or more.
    Unsynchronized,
    /// Not an answer to our request.
    Originate,
    /// A zero or backwards transmit time.
    NoTime,
    /// The server's receive time is after its transmit time.
    Backwards,
    Delay,
    Dispersion,
    Implausible,
}

/// A parsed, checked reply.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reply {
    Sample(Sample),
    /// Kiss-o'-Death: stratum 0 with an ASCII code (`RATE`, `DENY`, `RSTR`): stop asking this server for a while.
    Kod([u8; 4]),
    Refused(Refusal),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sample {
    /// UTC at the moment the reply arrived, microseconds since the Unix epoch.
    pub utc_us: u64,
    pub uncertainty_us: u64,
    pub delay_us: u64,
    pub stratum: u8,
}

/// The request: client mode, version 4, our random value as the transmit timestamp.
pub fn request(nonce: u64) -> [u8; LEN] {
    let mut p = [0u8; LEN];
    p[0] = 0b00_100_011; // LI 0, VN 4, mode 3
    p[40..48].copy_from_slice(&nonce.to_be_bytes());
    p
}

fn be32(p: &[u8], at: usize) -> u32 {
    p.get(at..at + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map_or(0, u32::from_be_bytes)
}

fn be64(p: &[u8], at: usize) -> u64 {
    p.get(at..at + 8).and_then(|b| <[u8; 8]>::try_from(b).ok()).map_or(0, u64::from_be_bytes)
}

/// An NTP timestamp (32.32 fixed, seconds since 1900) as microseconds since the Unix epoch. The 32-bit seconds wrap in 2036:
/// a value that would be before 1970 is read as era 1.
fn unix_us(ts: u64) -> i128 {
    let mut secs = (ts >> 32) as i128;
    if secs < NTP_TO_UNIX as i128 {
        secs += 1 << 32;
    }
    let frac = ((ts & 0xFFFF_FFFF) as i128 * 1_000_000) >> 32;
    (secs - NTP_TO_UNIX as i128) * 1_000_000 + frac
}

/// A 16.16 fixed-point seconds field in microseconds.
fn short_us(v: u32) -> u64 {
    (u64::from(v) * 1_000_000) >> 16
}

/// Checks `packet` as the answer to the request that sent `nonce` at local monotonic time `t1_us` and arrived at `t4_us`.
pub fn parse(packet: &[u8], nonce: u64, t1_us: u64, t4_us: u64) -> Reply {
    if packet.len() < LEN {
        return Reply::Refused(Refusal::Short);
    }
    let b0 = packet[0];
    let (li, vn, mode) = (b0 >> 6, (b0 >> 3) & 7, b0 & 7);
    if mode != 4 {
        return Reply::Refused(Refusal::NotServerMode);
    }
    if vn != 3 && vn != 4 {
        return Reply::Refused(Refusal::Version);
    }
    // the origin must be ours before anything else is believed, a Kiss-o'-Death included
    if be64(packet, 24) != nonce {
        return Reply::Refused(Refusal::Originate);
    }
    let stratum = packet[1];
    if stratum == 0 {
        return Reply::Kod([packet[12], packet[13], packet[14], packet[15]]);
    }
    if li == 3 {
        return Reply::Refused(Refusal::LeapAlarm);
    }
    if stratum >= 16 {
        return Reply::Refused(Refusal::Unsynchronized);
    }
    let (t2, t3) = (be64(packet, 32), be64(packet, 40));
    if t3 == 0 {
        return Reply::Refused(Refusal::NoTime);
    }
    let (t2u, t3u) = (unix_us(t2), unix_us(t3));
    if t2u > t3u {
        return Reply::Refused(Refusal::Backwards);
    }
    let rtt = i128::from(t4_us) - i128::from(t1_us);
    let delay = rtt - (t3u - t2u);
    if rtt < 0 || delay < 0 || delay > i128::from(MAX_DELAY_US) {
        return Reply::Refused(Refusal::Delay);
    }
    let (root_delay, root_disp) = (short_us(be32(packet, 4)), short_us(be32(packet, 8)));
    if root_disp > MAX_DISPERSION_US {
        return Reply::Refused(Refusal::Dispersion);
    }
    let utc = t3u + delay / 2;
    if utc < i128::from(MIN_UTC_US) || utc > i128::from(MAX_UTC_US) {
        return Reply::Refused(Refusal::Implausible);
    }
    let uncertainty = delay as u64 / 2 + root_delay / 2 + root_disp;
    Reply::Sample(Sample { utc_us: utc as u64, uncertainty_us: uncertainty, delay_us: delay as u64, stratum })
}

/// What to do with a sample.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Set the clock to this sample.
    Set,
    /// The clock already agrees: leave it.
    Keep,
    /// Too far to take on one server's word: remember it and ask another.
    Confirm,
    /// The server whose far sample is waiting said it again: another one must be asked.
    Another,
}

/// The step policy, with the one pending far sample.
#[derive(Clone, Copy, Default, Debug)]
pub struct Policy {
    /// When the far sample came, what it said and who sent it.
    pending: Option<(u64, u64, IpAddr)>,
    /// How far one server's word has moved the clock, in all (µs, signed).
    moved_us: i64,
}

/// How long a far sample waits for its second opinion (microseconds of the monotonic clock), and how well they must agree.
const CONFIRM_WINDOW_US: u64 = 60_000_000;
const CONFIRM_AGREE_US: u64 = 1_000_000;

impl Policy {
    pub const fn new() -> Self {
        Policy { pending: None, moved_us: 0 }
    }

    /// The server whose far sample waits for a second opinion.
    pub fn waiting_on(&self) -> Option<IpAddr> {
        self.pending.map(|(.., who)| who)
    }

    /// `wall`: the clock as `System::time` reads it right now (taken as close to `now_us` as the caller can); `now_us` the
    /// local monotonic time of the sample, `from` the server that sent it.
    pub fn decide(&mut self, wall: &WallTime, s: &Sample, now_us: u64, from: IpAddr) -> Decision {
        let Some(have) = wall.utc_us().filter(|_| wall.state != ClockState::Unknown) else {
            self.pending = None;
            return Decision::Set;
        };
        let off = have.abs_diff(s.utc_us);
        if off <= wall.uncertainty_us.clamp(DEADBAND_US, STEP_LIMIT_US) {
            self.pending = None;
            return Decision::Keep;
        }
        // both are below 2^52 (`MAX_UTC_US`) when `off` is within the limit, so the difference fits
        let moved = self.moved_us.saturating_add((s.utc_us as i64).wrapping_sub(have as i64));
        if off <= STEP_LIMIT_US && moved.unsigned_abs() <= STEP_LIMIT_US {
            self.pending = None;
            self.moved_us = moved;
            return Decision::Set;
        }
        match self.pending.replace((now_us, s.utc_us, from)) {
            Some((.., who)) if who == from => Decision::Another,
            Some((at, utc, _))
                if now_us.saturating_sub(at) <= CONFIRM_WINDOW_US
                    && utc.abs_diff(s.utc_us) <= CONFIRM_AGREE_US + now_us.saturating_sub(at) =>
            {
                self.pending = None;
                self.moved_us = 0;
                Decision::Set
            }
            _ => Decision::Confirm,
        }
    }
}

/// One exchange with `server` over `sock` (an open UDP socket of the family): send, wait for the answer and check it.
/// `nonce` is random per request; `now_us` the monotonic clock; `wait` is where the caller sleeps between polls, at most `tries`.
pub fn exchange<O: Os>(
    net: &mut Net<O>,
    sock: Socket,
    server: IpAddr,
    nonce: u64,
    mut now_us: impl FnMut() -> u64,
    mut wait: impl FnMut(),
    tries: u32,
) -> Result<Reply> {
    let t1 = now_us();
    net.send_to(sock, server, PORT, &request(nonce))?;
    for _ in 0..tries {
        let mut buf = [0u8; 128];
        match net.recv_from(sock, &mut buf) {
            Ok((n, from, port)) if from == server && port == PORT => {
                let t4 = now_us();
                let r = parse(&buf[..n], nonce, t1, t4);
                // anything that is not an answer to this request is ignored, not an error: keep waiting for the real one
                if !matches!(r, Reply::Refused(Refusal::Originate | Refusal::Short | Refusal::NotServerMode)) {
                    return Ok(r);
                }
            }
            Ok(_) => {}
            Err(Error::AGAIN) => wait(),
            Err(e) => return Err(e),
        }
    }
    Err(Error::TIMEDOUT)
}

/// One exchange with `server` over a socket of its own.
fn ask<O: Os>(
    net: &mut Net<O>,
    server: IpAddr,
    nonce: u64,
    now_us: &mut impl FnMut() -> u64,
    wait: &mut impl FnMut(),
    tries: u32,
) -> Result<(IpAddr, Reply)> {
    let sock = net.udp(if server.is_ipv6() { Family::V6 } else { Family::V4 })?;
    let r = exchange(net, sock, server, nonce, now_us, wait, tries);
    let _ = net.release(sock);
    r.map(|r| (server, r))
}

/// Resolves `host` and runs one exchange with its first address (IPv6 first, as the lookup orders them) that is not
/// `avoid`. Returns the server asked with its reply.
pub fn query<O: Os>(
    net: &mut Net<O>,
    host: &str,
    avoid: Option<IpAddr>,
    nonce: u64,
    mut now_us: impl FnMut() -> u64,
    mut wait: impl FnMut(),
    tries: u32,
) -> Result<(IpAddr, Reply)> {
    let addrs: Addrs = net.lookup(host, Family::Any, tries, &mut wait)?;
    let server = addrs.iter().find(|a| Some(*a) != avoid).ok_or(Error::NOENT)?;
    ask(net, server, nonce, &mut now_us, &mut wait, tries)
}

/// The time sources in the order to ask: the servers the network offered (DHCP option 42; the network's own clock is the
/// nearest and needs no DNS), then `fallback`, a name the program carries. The first usable sample wins; a Kiss-o'-Death,
/// a refusal or a timeout from one source moves on to the next, and the last source's result stands when none gives a
/// sample. `avoid` (`Policy::waiting_on`) is asked only when no other source gives a sample: what it says again is no
/// second opinion, but it may have come round.
pub fn query_sources<O: Os>(
    net: &mut Net<O>,
    fallback: &str,
    avoid: Option<IpAddr>,
    nonce: u64,
    mut now_us: impl FnMut() -> u64,
    mut wait: impl FnMut(),
    tries: u32,
) -> Result<(IpAddr, Reply)> {
    let offered = net.ntp_servers().unwrap_or(Addrs([None; crate::abi::svc::net::ADDRS_MAX]));
    for server in offered.iter().filter(|a| Some(*a) != avoid) {
        let r = ask(net, server, nonce, &mut now_us, &mut wait, tries);
        if matches!(r, Ok((_, Reply::Sample(_)))) {
            return r;
        }
    }
    let named = query(net, fallback, avoid, nonce, &mut now_us, &mut wait, tries);
    match avoid {
        Some(a) if !matches!(named, Ok((_, Reply::Sample(_)))) => ask(net, a, nonce, &mut now_us, &mut wait, tries),
        _ => named,
    }
}

/// Applies a sample from `from`: reads the clock, asks the policy, sets it when told to. Needs `TIME_SET`. `Ok(None)`:
/// kept, or waiting for a second opinion (`Policy::waiting_on`), which has a minute to arrive.
pub fn apply<O: Os>(
    sys: &mut System<O>,
    policy: &mut Policy,
    s: &Sample,
    now_us: u64,
    from: IpAddr,
) -> Result<Option<WallTime>> {
    let wall = sys.time()?;
    match policy.decide(&wall, s, now_us, from) {
        Decision::Set => sys.set_time(s.utc_us, TimeSource::Network, s.uncertainty_us).map(Some),
        Decision::Keep | Decision::Confirm | Decision::Another => Ok(None),
    }
}

pub mod schedule;

#[cfg(test)]
mod tests;
