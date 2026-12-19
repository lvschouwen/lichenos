//! The network bench tool (#770): an app for the card, run by hand from the dev console. It prints the interface (link,
//! addresses, router, DNS servers, duplicate address detection), resolves a name and runs a TCP echo against it.
//!
//! **Nothing about the target is in the app.** The host and port come from `/sd/data/target` (the app's own directory, the
//! card's `/data/nettool/target`): one line, `<host> <port> [cases]`, written before the run by the dev console's fs words.
//! `cases` is a comma list of `any`, `v4`, `v6`, `udp4`, `udp6` and the network-shape rows `dual`, `only6`, `reconnect` and `bulk`
//! (default `any`); each is its own acceptance case: the
//! name must resolve to an address of that family, and the TCP echo (or the UDP echo) is run against that very address.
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
use lichen_sdk::fs::Fs;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net, Socket, StatusExt};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "nettool",
    version: "0.1.1",
    caps: cap::NET,
    services: services(&[id::NET, id::FS]),
    heap_max: 32 * 1024,
    shm_max: 0,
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
    /// and whichever the name resolves to first.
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
        run_case(net, t, k, f)?;
    }
    Ok(())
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
    let addrs = net.lookup(t.host, family, TRIES, wait)?;
    let mut chosen = None;
    for a in addrs.iter() {
        println!("nettool:   dns {a}");
        let fits = match family {
            Family::V4 => a.is_ipv4(),
            Family::V6 => a.is_ipv6(),
            _ => true,
        };
        if chosen.is_none() && fits {
            chosen = Some(a);
        }
    }
    // a name with no address of the asked family is a failed case, not a skipped one
    let addr = chosen.ok_or(Error::NOENT)?;
    match kind {
        Kind::Tcp => tcp_case(net, addr, t.port, family, t0),
        Kind::Udp => udp_case(net, addr, t.port, family),
    }
}

fn main(_: Args) -> Result<()> {
    let mut net = Net::connect(Sys)?;
    report(&mut net)?;
    let mut buf = [0u8; 160];
    let t = match target(&mut buf) {
        Ok(t) => t,
        Err(_) => {
            println!(
                "nettool: no target; write '<host> <port> [any,v4,v6,udp4,udp6,dual,only6,reconnect,bulk]' to /data/nettool/target on the card"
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
