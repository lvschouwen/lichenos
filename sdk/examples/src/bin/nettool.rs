//! The network bench tool (#770): an app for the card, run by hand from the dev console. It prints the interface (link,
//! addresses, router, DNS servers, duplicate address detection), resolves a name and runs a TCP echo against it.
//!
//! **Nothing about the target is in the app.** The host and port come from `/sd/data/target` (the app's own directory, the
//! card's `/data/nettool/target`): one line, `<host> <port> [cases]`, written before the run by the dev console's fs words.
//! `cases` is a comma list of `any`, `v4`, `v6`, `udp4`, `udp6` and the network-shape rows `dual`, `only6`, `reconnect` and `bulk`,
//! `rate` and `wait` (default `any`); each is its own acceptance case: the
//! name must resolve to an address of that family, and the TCP echo (or the UDP echo) is run against that very address.
//! The echo server of a lab often has no name: `<v4 address>+<v6 address>` as the host gives both, and the family chooses.
//! `names` is the other half, a lookup alone: the host must have an address of each family, and nothing is connected, so
//! any public name with both will do.
//! A missing file is a usage line and the interface report, then `RESULT NOT RUN` and an error exit.
//!
//! **A case passes only on the complete payload**: every byte sent (partial sends are continued), every byte echoed back
//! and equal, an early end of stream is a failure, and so is a datagram from another peer or of another length. The run
//! ends with one line, `nettool: RESULT PASS` or `nettool: RESULT FAIL`, and exits with an error unless every case passed.
//! The echo target is a service the bench owner runs on the lab network (an echo server, port 7 or any, TCP and UDP),
//! never a public host.
//!
//! The output carries the addresses of the lab network. Read it on the bench; do not paste it into a public issue.
//! Needs `cap::NET`, which an SD app may hold.
#![no_std]
#![no_main]

use core::net::IpAddr;
use core::time::Duration;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::fs::Fs;
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net, Socket, StatusExt};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "nettool",
    version: "0.1.0",
    caps: cap::NET,
    services: services(&[id::NET, id::FS, id::GFX, id::INPUT]),
    heap_max: 32 * 1024,
    // the small surface that lets the `wait` case hear keys
    shm_max: 64 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

const TARGET: &str = "/sd/data/target";
const PAYLOAD: &[u8] = b"lichen nettool echo 0123456789";
/// Waiting: 20 ms between polls, so 500 polls are 10 s.
const POLL: Duration = Duration::from_millis(20);
const TRIES: u32 = 500;
/// A datagram echo: the request is sent up to three times, each waiting 3 s.
const UDP_ATTEMPTS: u32 = 3;
const UDP_TRIES: u32 = 150;

fn wait() {
    let _ = Clock(Sys).sleep(POLL);
}

fn now_ms() -> u64 {
    Clock(Sys).now().map_or(0, |t| t.as_micros() / 1000)
}

/// What the target file asks for: `<host> <port> [cases]`.
struct Target<'a> {
    host: &'a str,
    port: u16,
    cases: &'a str,
}

impl Target<'_> {
    /// The two addresses of a host without a name, v4 first.
    fn pair(&self) -> Option<(&str, &str)> {
        self.host.split_once('+')
    }

    /// The host to look up for `family`.
    fn host(&self, family: Family) -> &str {
        match (self.pair(), family) {
            (Some((v4, _)), Family::V4) => v4,
            (Some((_, v6)), _) => v6,
            (None, _) => self.host,
        }
    }
}

fn target(buf: &mut [u8; 160]) -> Result<Target<'_>> {
    let n = Fs::connect(Sys)?.read_file(TARGET, buf)?;
    let text = core::str::from_utf8(&buf[..n]).map_err(|_| Error::INVAL)?.trim();
    let mut it = text.split_whitespace();
    let host = it.next().ok_or(Error::INVAL)?;
    let port = it.next().ok_or(Error::INVAL)?.parse::<u16>().map_err(|_| Error::INVAL)?;
    let cases = it.next().unwrap_or("any");
    if it.next().is_some() || port == 0 {
        return Err(Error::INVAL);
    }
    Ok(Target { host, port, cases })
}

fn report(net: &mut Net) -> Result<()> {
    let i = net.info()?;
    println!("nettool: link={} v4={} v6={}", i.link_up, i.has_v4, i.has_v6);
    let a = net.addrs()?;
    println!("nettool: dad={:?}", a.dad);
    match a.ipv4 {
        Some((ip, p)) => println!("nettool: v4 lease {ip}/{p}"),
        None => println!("nettool: v4 none"),
    }
    if let Some(g) = a.gateway4 {
        println!("nettool: v4 router {g}");
    }
    if let Some(ll) = a.link_local {
        println!("nettool: v6 link-local {ll}");
    }
    if let Some((ip, p)) = a.global6 {
        println!("nettool: v6 global {ip}/{p}");
    }
    for d in a.dns.iter().flatten() {
        println!("nettool: dns server {d}");
    }
    Ok(())
}

/// One acceptance case: the transport and the family the name must resolve in.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tcp,
    Udp,
}

/// What a case checks.
#[derive(Clone, Copy, PartialEq)]
enum Case {
    /// A name of that family resolves and the echo runs against it.
    Echo(Kind, Family),
    /// A dual-stack network: the interface holds both a v4 lease and a global v6 address, and the echo works over v4, v6
    /// and whichever the name resolves to first (a host without a name has no such row).
    Dual,
    /// An IPv6-only network: no v4 lease at all, a global v6 address, and the echo works over v6 (TCP and UDP) and by `any`,
    /// which must not need IPv4.
    Only6,
    /// The access point goes away and comes back while this runs (the bench owner switches it off and on): the link must be
    /// seen down, then up with an address again, and an echo must work afterwards.
    Reconnect,
    /// A TCP echo of `BULK_BYTES` of a known pattern, interleaved (a send, a receive), each byte checked where it lands: the
    /// throughput and the link's drops under a stream, not a single packet.
    Bulk,
    /// How fast the network is (#986): a TCP echo of `RATE_BYTES` moved as far as it goes at each signal, the rate and the
    /// time in which nothing moved.
    Rate,
    /// One wait for keys, a timer and two sockets (#766): how often it ends when nothing happens and during a transfer.
    Wait,
    /// The network's own name server gives the host an address of each family.
    Names,
}

fn case_of(name: &str) -> Option<Case> {
    Some(match name {
        "any" => Case::Echo(Kind::Tcp, Family::Any),
        "v4" => Case::Echo(Kind::Tcp, Family::V4),
        "v6" => Case::Echo(Kind::Tcp, Family::V6),
        "udp4" => Case::Echo(Kind::Udp, Family::V4),
        "udp6" => Case::Echo(Kind::Udp, Family::V6),
        "dual" => Case::Dual,
        "only6" => Case::Only6,
        "reconnect" => Case::Reconnect,
        "bulk" => Case::Bulk,
        "rate" => Case::Rate,
        "wait" => Case::Wait,
        "names" => Case::Names,
        _ => return None,
    })
}

/// Every byte of `data` sent: a send takes what the socket has room for, the rest waits for the next poll.
fn send_all(net: &mut Net, s: Socket, data: &[u8]) -> Result<()> {
    let mut at = 0;
    net.wait_for(TRIES, wait, |net| {
        match net.send(s, &data[at..]) {
            Ok(k) => at += k,
            Err(Error::AGAIN) => {}
            Err(e) => return Err(e),
        }
        Ok((at >= data.len()).then_some(()))
    })
}

/// Exactly `want.len()` bytes back, equal to `want`. The stream ending first is `PROTO` (an echo that stopped short),
/// bytes that differ are `PROTO`, no answer in time is `TIMEDOUT`.
fn recv_all(net: &mut Net, s: Socket, want: &[u8]) -> Result<()> {
    let mut got = [0u8; 64];
    let mut n = 0;
    if want.len() > got.len() {
        return Err(Error::INVAL);
    }
    net.wait_for(TRIES, wait, |net| match net.recv(s, &mut got[n..want.len()]) {
        Ok(0) => Err(Error::PROTO),
        Ok(k) => {
            n += k;
            Ok((n >= want.len()).then_some(()))
        }
        Err(Error::AGAIN) => Ok(None),
        Err(e) => Err(e),
    })?;
    if got.get(..want.len()) == Some(want) {
        Ok(())
    } else {
        Err(Error::PROTO)
    }
}

fn tcp_case(net: &mut Net, addr: IpAddr, port: u16, family: Family, t0: u64) -> Result<()> {
    let s: Socket = net.tcp(family)?;
    let r = tcp_on(net, s, addr, port, t0);
    let _ = net.close(s);
    let _ = net.release(s);
    r
}

fn tcp_on(net: &mut Net, s: Socket, addr: IpAddr, port: u16, t0: u64) -> Result<()> {
    net.connect_addr(s, addr, port)?;
    net.wait_for(TRIES, wait, |n| {
        let st = n.status(s)?;
        if let Some(e) = st.failed() {
            return Err(e);
        }
        Ok(st.established().then_some(()))
    })?;
    println!("nettool:   connected to {addr} port {port} in {} ms", now_ms() - t0);
    send_all(net, s, PAYLOAD)?;
    recv_all(net, s, PAYLOAD)
}

/// A datagram echo: the request is repeated (a datagram may be lost), the answer must come from the address and port
/// asked and carry exactly the payload.
fn udp_case(net: &mut Net, addr: IpAddr, port: u16, family: Family) -> Result<()> {
    let s: Socket = net.udp(family)?;
    let r = udp_on(net, s, addr, port);
    let _ = net.close(s);
    let _ = net.release(s);
    r
}

fn udp_on(net: &mut Net, s: Socket, addr: IpAddr, port: u16) -> Result<()> {
    let mut last = Error::TIMEDOUT;
    for _ in 0..UDP_ATTEMPTS {
        net.send_to(s, addr, port, PAYLOAD)?;
        let mut got = [0u8; 64];
        let r = net.wait_for(UDP_TRIES, wait, |net| match net.recv_from(s, &mut got) {
            Ok((k, from, from_port)) => {
                // another peer's datagram, or another length, is not the echo
                if from == addr && from_port == port && got.get(..k) == Some(PAYLOAD) {
                    Ok(Some(()))
                } else {
                    Err(Error::PROTO)
                }
            }
            Err(Error::AGAIN) => Ok(None),
            Err(e) => Err(e),
        });
        match r {
            Ok(()) => return Ok(()),
            Err(Error::TIMEDOUT) => last = Error::TIMEDOUT,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Whether the interface has the addresses the network shape needs: `(v4, v6)`.
fn addresses(net: &mut Net) -> Result<(bool, bool)> {
    let i = net.info()?;
    Ok((i.has_v4, i.has_v6))
}

/// `dual` and `only6`: the addresses first, then the echoes. A missing address is a failed row, never a skipped one.
fn shape_case(net: &mut Net, t: &Target<'_>, only6: bool) -> Result<()> {
    let (v4, v6) = addresses(net)?;
    println!("nettool:   addresses v4={v4} v6={v6}");
    if !v6 || v4 == only6 {
        return Err(Error::PROTO);
    }
    let rows: &[(Kind, Family)] = if only6 {
        &[(Kind::Tcp, Family::V6), (Kind::Udp, Family::V6), (Kind::Tcp, Family::Any)]
    } else {
        &[
            (Kind::Tcp, Family::V4),
            (Kind::Tcp, Family::V6),
            (Kind::Tcp, Family::Any),
            (Kind::Udp, Family::V4),
            (Kind::Udp, Family::V6),
        ]
    };
    for &(k, f) in rows {
        if f == Family::Any && t.pair().is_some() {
            println!("nettool:   no name given, so no row for whichever family answers first");
            continue;
        }
        run_case(net, t, k, f)?;
    }
    Ok(())
}

/// `names`: each family asked for alone, then both at once as an app does that does not care.
fn names_case(net: &mut Net, t: &Target<'_>) -> Result<()> {
    for family in [Family::V4, Family::V6, Family::Any] {
        let t0 = now_ms();
        let addrs = net.lookup(t.host(family), family, TRIES, wait)?;
        let v4 = addrs.iter().filter(|a| a.is_ipv4()).count();
        let v6 = addrs.iter().filter(|a| a.is_ipv6()).count();
        println!("nettool:   {v4} v4 and {v6} v6 addresses in {} ms", now_ms() - t0);
        if !addrs.iter().any(|a| fits(family, a)) {
            return Err(Error::NOENT);
        }
    }
    Ok(())
}

fn fits(family: Family, a: IpAddr) -> bool {
    match family {
        Family::V4 => a.is_ipv4(),
        Family::V6 => a.is_ipv6(),
        _ => true,
    }
}

/// The stream of the `bulk` row, and how long it may go without a single byte moving either way.
const BULK_BYTES: usize = 256 * 1024;
const BULK_STALL_MS: u64 = 10_000;
const BULK_CHUNK: usize = 512;

/// Byte `i` of the stream: not periodic within a segment, so a duplicated or shifted segment shows.
fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(131).wrapping_add(i >> 8)) as u8
}

/// `bulk`: one TCP connection, `BULK_BYTES` out and back. The sender and the receiver take turns so the echo's buffers never
/// deadlock; every received byte is compared with the pattern at its position. Prints the rate each way.
fn bulk_case(net: &mut Net, t: &Target<'_>) -> Result<()> {
    let addrs = net.lookup(t.host, Family::Any, TRIES, wait)?;
    let addr = addrs.first().ok_or(Error::NOENT)?;
    let s: Socket = net.tcp(if addr.is_ipv6() { Family::V6 } else { Family::V4 })?;
    let r = bulk_on(net, s, addr, t.port);
    let _ = net.close(s);
    let _ = net.release(s);
    r
}

fn bulk_on(net: &mut Net, s: Socket, addr: IpAddr, port: u16) -> Result<()> {
    net.connect_addr(s, addr, port)?;
    net.wait_for(TRIES, wait, |n| {
        let st = n.status(s)?;
        if let Some(e) = st.failed() {
            return Err(e);
        }
        Ok(st.established().then_some(()))
    })?;
    let (mut sent, mut got) = (0usize, 0usize);
    let t0 = now_ms();
    let mut moved_at = t0;
    let mut out = [0u8; BULK_CHUNK];
    let mut back = [0u8; BULK_CHUNK];
    while got < BULK_BYTES {
        let mut moved = false;
        if sent < BULK_BYTES {
            let n = BULK_CHUNK.min(BULK_BYTES - sent);
            for (k, b) in out[..n].iter_mut().enumerate() {
                *b = pattern(sent + k);
            }
            match net.send(s, &out[..n]) {
                Ok(k) if k > 0 => {
                    sent += k;
                    moved = true;
                }
                Ok(_) | Err(Error::AGAIN) => {}
                Err(e) => return Err(e),
            }
        }
        match net.recv(s, &mut back) {
            Ok(0) => return Err(Error::PROTO),
            Ok(k) => {
                if back[..k].iter().enumerate().any(|(j, &b)| b != pattern(got + j)) {
                    println!("nettool:   a byte differs near {got}");
                    return Err(Error::PROTO);
                }
                got += k;
                moved = true;
            }
            Err(Error::AGAIN) => {}
            Err(e) => return Err(e),
        }
        if moved {
            moved_at = now_ms();
        } else if now_ms() - moved_at > BULK_STALL_MS {
            println!("nettool:   stalled at {sent} sent, {got} back");
            return Err(Error::TIMEDOUT);
        } else {
            wait();
        }
    }
    let ms = (now_ms() - t0).max(1);
    println!(
        "nettool:   {} KiB out and back in {ms} ms, {} kbit/s each way",
        BULK_BYTES / 1024,
        BULK_BYTES as u64 * 8 / ms
    );
    Ok(())
}

/// The stream of the `rate` row, the standstill that is worth counting, and the one after which the row has failed: longer
/// than a TCP that lost several frames in a row waits before it tries again.
const RATE_BYTES: usize = 512 * 1024;
const RATE_GAP_MS: u64 = 1_000;
const RATE_STALL_MS: u64 = 60_000;

/// `rate`: `RATE_BYTES` out and back at once over one TCP connection, moved by the service's signals alone, so what limits
/// it is the network and the service, not how often this app looks.
fn rate_case(net: &mut Net, hub: &mut Hub, t: &Target<'_>) -> Result<()> {
    let limit = Duration::from_secs(10);
    let addr = net.lookup_on(hub, t.host, Family::Any, limit)?.first().ok_or(Error::NOENT)?;
    let s = net.tcp(if addr.is_ipv6() { Family::V6 } else { Family::V4 })?;
    let r = rate_on(net, hub, s, addr, t.port);
    let _ = net.close(s);
    let _ = net.release(s);
    r
}

fn rate_on(net: &mut Net, hub: &Hub, s: Socket, addr: IpAddr, port: u16) -> Result<()> {
    net.connect_addr(s, addr, port)?;
    net.wait_on(hub, Duration::from_secs(10), |n| {
        let st = n.status(s)?;
        st.failed().map_or(Ok(st.established().then_some(())), Err)
    })?;
    let mut stream = Stream::new(RATE_BYTES);
    let t0 = now_ms();
    let (mut moved_at, mut longest, mut gaps) = (t0, 0, 0u32);
    loop {
        let (before, woken) = (stream.moved(), now_ms());
        if let Err(e) = stream.pump(net, s) {
            println!("nettool:   {e} at {} sent, {} back", stream.sent, stream.got);
            return Err(e);
        }
        // from the last byte that moved to the wake that moved the next one
        let gap = woken.saturating_sub(moved_at);
        if stream.moved() > before {
            longest = longest.max(gap);
            gaps += u32::from(gap > RATE_GAP_MS);
            moved_at = now_ms();
        } else if gap > RATE_STALL_MS {
            println!("nettool:   stalled at {} sent, {} back", stream.sent, stream.got);
            return Err(Error::TIMEDOUT);
        }
        if stream.got >= RATE_BYTES {
            break;
        }
        // the timeout only ends a stall: a wait without news moves nothing
        hub.wait(RATE_GAP_MS as u32 * 1000)?;
    }
    let ms = (now_ms() - t0).max(1);
    println!(
        "nettool:   rate: {RATE_BYTES} bytes out and back in {ms} ms, {} KB/s each way, longest standstill {longest} ms, {gaps} over 1 s",
        RATE_BYTES as u64 * 1000 / 1024 / ms
    );
    Ok(())
}

/// `wait`: the idle part, the stream of the busy part, and the ticks without a byte after which that has failed.
const WAIT_IDLE_TICKS: u32 = 10;
const WAIT_BYTES: usize = 128 * 1024;
const WAIT_STALL_TICKS: u32 = 10;
/// Wakes by the network an idle part may have: a change of the network itself is one.
const WAIT_IDLE_NET: u32 = 2;

/// How often a wait ended, and by which source.
#[derive(Default)]
struct Wakes {
    all: u32,
    net: u32,
    key: u32,
    tick: u32,
}

impl Wakes {
    fn print(&self, part: &str, ms: u64) {
        let rate = u64::from(self.all) * 10_000 / ms.max(1);
        println!(
            "nettool:   {part}: {}.{} wakes/s in {ms} ms (net={} key={} tick={})",
            rate / 10,
            rate % 10,
            self.net,
            self.key,
            self.tick
        );
    }
}

/// The sources of the `wait` case: the network, the keys and a tick a second, in one hub.
struct Sources<'a> {
    net: &'a mut Net,
    hub: &'a mut Hub,
    input: Input,
    tick: u32,
    wakes: Wakes,
}

impl Sources<'_> {
    /// One wait; what ended it is counted, and the keys are taken. Whether the sockets are to be asked, and the tick.
    fn next(&mut self) -> Result<(bool, bool)> {
        let bits = self.hub.wait_forever()?;
        self.wakes.all += 1;
        if self.input.ready(bits) {
            let keys = &mut self.wakes.key;
            self.input.drain(|e| *keys += u32::from(matches!(e, Event::Key(k) if k.action == KeyAction::Down)))?;
        }
        let (net, tick) = (self.net.ready(bits), fired(bits, self.tick));
        self.wakes.net += u32::from(net);
        self.wakes.tick += u32::from(tick);
        Ok((net, tick))
    }
}

/// The stream of the `rate` and `wait` cases: `total` bytes of the pattern out and back, moved as far as it goes at each call.
struct Stream {
    total: usize,
    sent: usize,
    got: usize,
}

impl Stream {
    const fn new(total: usize) -> Self {
        Stream { total, sent: 0, got: 0 }
    }

    /// Bytes moved so far, both ways together.
    const fn moved(&self) -> usize {
        self.sent + self.got
    }

    /// Sends and reads until both say AGAIN: from there on the service tells when there is more to do.
    fn pump(&mut self, net: &mut Net, s: Socket) -> Result<()> {
        let mut buf = [0u8; BULK_CHUNK];
        while self.sent < self.total {
            let n = BULK_CHUNK.min(self.total - self.sent);
            for (k, b) in buf[..n].iter_mut().enumerate() {
                *b = pattern(self.sent + k);
            }
            match net.send(s, &buf[..n]) {
                Ok(k) => self.sent += k,
                Err(Error::AGAIN) => break,
                Err(e) => return Err(e),
            }
        }
        while self.got < self.total {
            match net.recv(s, &mut buf) {
                Ok(0) => return Err(Error::PROTO),
                Ok(k) if buf[..k].iter().enumerate().all(|(j, &b)| b == pattern(self.got + j)) => self.got += k,
                Ok(_) => return Err(Error::PROTO),
                Err(Error::AGAIN) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// `wait`: a connected TCP socket, a UDP socket, the keys and a timer end one wait. First nothing happens, and only the timer
/// may wake the app; then a stream goes out and back with a datagram every second, moved by the service's signals alone:
/// one that is lost shows as a stall. Keys pressed meanwhile are counted.
fn wait_case(net: &mut Net, hub: &mut Hub, t: &Target<'_>) -> Result<()> {
    println!("nettool:   the service signals: {}", net.signals());
    let limit = Duration::from_secs(10);
    let addr = net.lookup_on(hub, t.host, Family::Any, limit)?.first().ok_or(Error::NOENT)?;
    // the keys go to an app that shows something
    let mut gfx = Gfx::connect(Sys)?;
    let surface = gfx.create_surface(64, 64, PixelFormat::Rgb565Panel)?;
    gfx.present(&surface)?;
    let mut input = Input::connect(Sys, hub)?;
    input.focus()?;
    let family = if addr.is_ipv6() { Family::V6 } else { Family::V4 };
    let (tcp, udp) = (net.tcp(family)?, net.udp(family)?);
    let (timer, tick) = hub.timer()?;
    let start = Clock(Sys).now()?.as_micros() + 1_000_000;
    timer.set(start, 1_000_000)?;
    let r = wait_on_both(&mut Sources { net, hub, input, tick, wakes: Wakes::default() }, (tcp, udp), addr, t.port);
    hub.drop_timer(timer);
    let _ = net.release(tcp);
    let _ = net.release(udp);
    let _ = gfx.release(surface);
    r
}

fn wait_on_both(src: &mut Sources<'_>, (tcp, udp): (Socket, Socket), addr: IpAddr, port: u16) -> Result<()> {
    src.net.connect_addr(tcp, addr, port)?;
    src.net.wait_on(src.hub, Duration::from_secs(10), |n| {
        let st = n.status(tcp)?;
        st.failed().map_or(Ok(st.established().then_some(())), Err)
    })?;
    // what came until here is not the idle part's
    src.hub.wait(0)?;
    let t0 = now_ms();
    while src.wakes.tick < WAIT_IDLE_TICKS {
        src.next()?;
    }
    let idle = core::mem::take(&mut src.wakes);
    idle.print("idle", now_ms() - t0);

    let (mut stream, mut stalled) = (Stream::new(WAIT_BYTES), 0);
    let (mut pings, mut echoes) = (0u32, 0u32);
    let t0 = now_ms();
    stream.pump(src.net, tcp)?;
    while stream.got < WAIT_BYTES || echoes == 0 {
        let (net, tick) = src.next()?;
        if net {
            let before = stream.moved();
            stream.pump(src.net, tcp)?;
            stalled = if stream.moved() > before { 0 } else { stalled };
            while let Ok((n, from, _)) = src.net.recv_from(udp, &mut [0u8; 64]) {
                echoes += u32::from(from == addr && n == PAYLOAD.len());
            }
        }
        if tick {
            src.net.send_to(udp, addr, port, PAYLOAD)?;
            (pings, stalled) = (pings + 1, stalled + 1);
        }
        if stalled > WAIT_STALL_TICKS {
            println!("nettool:   stalled at {} sent, {} back, {echoes} of {pings} datagrams", stream.sent, stream.got);
            return Err(Error::TIMEDOUT);
        }
    }
    let ms = (now_ms() - t0).max(1);
    src.wakes.print("busy", ms);
    println!("nettool:   {} kbit/s each way, {echoes} of {pings} datagrams back", WAIT_BYTES as u64 * 8 / ms);
    if src.net.signals() && idle.net > WAIT_IDLE_NET {
        println!("nettool:   the idle sockets woke the app");
        return Err(Error::PROTO);
    }
    Ok(())
}

/// How long the access point may take to be seen gone, and to be back with an address.
const LOSS_SEEN_MS: u64 = 90_000;
const BACK_MS: u64 = 180_000;

/// `reconnect`: ask for the AP to be switched off, see the link down, wait for it up with an address, then echo.
fn reconnect_case(net: &mut Net, t: &Target<'_>) -> Result<()> {
    println!("nettool:   switch the access point off now");
    let t0 = now_ms();
    while net.info()?.link_up {
        if now_ms() - t0 > LOSS_SEEN_MS {
            println!("nettool:   the link never went down");
            return Err(Error::TIMEDOUT);
        }
        wait();
    }
    let lost = now_ms();
    println!("nettool:   link down after {} ms; switch the access point on", lost - t0);
    loop {
        let i = net.info()?;
        if i.link_up && (i.has_v4 || i.has_v6) {
            break;
        }
        if now_ms() - lost > BACK_MS {
            println!("nettool:   the link did not come back");
            return Err(Error::TIMEDOUT);
        }
        wait();
    }
    println!("nettool:   back with an address after {} ms", now_ms() - lost);
    run_case(net, t, Kind::Tcp, Family::Any)
}

/// One named case from resolution to the echo. Any failure is an `Err` with the reason; there is no soft outcome.
fn run_case(net: &mut Net, t: &Target<'_>, kind: Kind, family: Family) -> Result<()> {
    let t0 = now_ms();
    let addrs = net.lookup(t.host(family), family, TRIES, wait)?;
    for a in addrs.iter() {
        println!("nettool:   dns {a}");
    }
    let chosen = addrs.iter().find(|&a| fits(family, a));
    // a name with no address of the asked family is a failed case, not a skipped one
    let addr = chosen.ok_or(Error::NOENT)?;
    match kind {
        Kind::Tcp => tcp_case(net, addr, t.port, family, t0),
        Kind::Udp => udp_case(net, addr, t.port, family),
    }
}

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut net = Net::connect_with(Sys, &mut hub)?;
    report(&mut net)?;
    let mut buf = [0u8; 160];
    let t = match target(&mut buf) {
        Ok(t) => t,
        Err(_) => {
            println!(
                "nettool: no target; write '<host> <port> [any,v4,v6,udp4,udp6,dual,only6,names,reconnect,bulk,rate,wait]' to /data/nettool/target on the card"
            );
            println!("nettool: RESULT NOT RUN");
            return Err(Error::INVAL);
        }
    };
    println!("nettool: target port {}", t.port);
    let (mut run, mut failed) = (0u32, 0u32);
    for name in t.cases.split(',') {
        run += 1;
        let Some(case) = case_of(name) else {
            println!("nettool: case {name} FAIL unknown case");
            failed += 1;
            continue;
        };
        let t0 = now_ms();
        let r = match case {
            Case::Echo(kind, family) => run_case(&mut net, &t, kind, family),
            Case::Dual => shape_case(&mut net, &t, false),
            Case::Only6 => shape_case(&mut net, &t, true),
            Case::Reconnect => reconnect_case(&mut net, &t),
            Case::Bulk => bulk_case(&mut net, &t),
            Case::Rate => rate_case(&mut net, &mut hub, &t),
            Case::Wait => wait_case(&mut net, &mut hub, &t),
            Case::Names => names_case(&mut net, &t),
        };
        match r {
            Ok(()) => println!("nettool: case {name} PASS ({} ms)", now_ms() - t0),
            Err(e) => {
                println!("nettool: case {name} FAIL {e}");
                failed += 1;
            }
        }
    }
    if run == 0 || failed != 0 {
        println!("nettool: RESULT FAIL ({failed} of {run} cases failed)");
        return Err(Error::PROTO);
    }
    println!("nettool: RESULT PASS ({run} cases)");
    Ok(())
}
entry!(main);
