//! The readiness bench tool (#766): one `EVENT_WAIT` over independent sources, with no busy polling. A 1 s timer and a 2 s timer
//! (two sources) and the socket `Pace` (a third: UDP datagrams are polled only on its wake, and the pace is stopped before the
//! socket is released) run for 10 s. Every second the app sends one datagram to the lab echo server and the echo is read on a
//! pace wake. It reads `/sd/data/target` (`<host> <port>`, the same file the nettool uses; the host an address or a name).
//!
//! The run prints `waittool: wakes=<n> a=<n> b=<n> pace=<n> sent=<n> echoed=<n> idle_wakes=<n>` and then `RESULT PASS` when
//! every source fired the expected number of times (a 8..=12, b 4..=6), every datagram sent was echoed, and the wake count
//! stayed under the sources' own rates plus 10% (a loop that spins would exceed it). `idle_wakes` are wakes with no bit set:
//! they must be 0 (a timeout is never used as a poll).
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub, Pace};
use lichen_sdk::fs::Fs;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "waittool",
    version: "0.1.0",
    caps: cap::NET,
    services: services(&[id::NET, id::FS]),
    heap_max: 32 * 1024,
    shm_max: 0,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

const TARGET: &str = "/sd/data/target";
const RUN_US: u64 = 10_000_000;
/// After the run an echo still on its way gets this long (the last datagram is sent at the very end of the run).
const GRACE_US: u64 = 2_000_000;
const PACE_US: u32 = 20_000;

fn target(buf: &mut [u8; 160]) -> Result<(&str, u16)> {
    let n = Fs::connect(Sys)?.read_file(TARGET, buf)?;
    let text = core::str::from_utf8(buf.get(..n).ok_or(Error::INVAL)?).map_err(|_| Error::INVAL)?;
    let mut it = text.split_whitespace();
    let host = it.next().ok_or(Error::INVAL)?;
    let port = it.next().ok_or(Error::INVAL)?.parse::<u16>().map_err(|_| Error::INVAL)?;
    Ok((host, port))
}

fn run() -> Result<bool> {
    let mut buf = [0u8; 160];
    let (host, port) = target(&mut buf)?;
    let clock = Clock(Sys);
    let mut net = Net::connect(Sys)?;
    let server = net
        .lookup(host, Family::V4, 500, || {
            let _ = clock.sleep(Duration::from_millis(20));
        })?
        .first()
        .ok_or(Error::NOENT)?;
    let sock = net.udp(Family::V4)?;

    let mut hub = Hub::new(Sys)?;
    let (ta, bit_a) = hub.timer()?;
    let (tb, bit_b) = hub.timer()?;
    let mut pace = Pace::new(&mut hub, PACE_US)?;
    let start = clock.now()?.as_micros();
    ta.set(start + 1_000_000, 1_000_000)?;
    tb.set(start + 2_000_000, 2_000_000)?;
    pace.start(start)?;

    let (mut wakes, mut a, mut b, mut paces, mut sent, mut echoed, mut idle) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    loop {
        let now = clock.now()?.as_micros();
        let over = now >= start + RUN_US;
        if now >= start + RUN_US + GRACE_US || (over && echoed >= sent) {
            break;
        }
        // a deadline of a second: a bit is always expected well before it
        let bits = hub.wait(1_000_000)?;
        wakes += 1;
        if bits == 0 {
            idle += 1;
        }
        if fired(bits, bit_a) && !over {
            a += 1;
            net.send_to(sock, server, port, b"lichen waittool")?;
            sent += 1;
        }
        if fired(bits, bit_b) {
            b += 1;
        }
        if pace.fired(bits) {
            paces += 1;
            let mut d = [0u8; 64];
            while let Ok((n, from, p)) = net.recv_from(sock, &mut d) {
                if from == server && p == port && d.get(..n) == Some(&b"lichen waittool"[..]) {
                    echoed += 1;
                }
            }
        }
    }
    pace.stop()?;
    // the last echo of the run may still be on its way: one more short look after the pace stopped
    let _ = clock.sleep(Duration::from_millis(200));
    let mut d = [0u8; 64];
    while let Ok((n, from, p)) = net.recv_from(sock, &mut d) {
        if from == server && p == port && d.get(..n) == Some(&b"lichen waittool"[..]) {
            echoed += 1;
        }
    }
    pace.close(&mut hub);
    hub.drop_timer(ta);
    hub.drop_timer(tb);
    let _ = net.release(sock);
    println!("waittool: wakes={wakes} a={a} b={b} pace={paces} sent={sent} echoed={echoed} idle_wakes={idle}");
    // 500 pace wakes in 10 s at 20 ms, plus the two timers; the bound has 10% on top
    let bound = (RUN_US + GRACE_US) as u32 / PACE_US + 20 + RUN_US as u32 / PACE_US / 10;
    Ok((8..=12).contains(&a) && (4..=6).contains(&b) && sent == echoed && idle == 0 && wakes <= bound)
}

fn main(_: Args) -> Result<()> {
    let ok = run().unwrap_or(false);
    println!("waittool: RESULT {}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::INVAL)
    }
}
entry!(main);
