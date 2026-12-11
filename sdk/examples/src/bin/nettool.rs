//! The network bench tool (#770): an app for the card, run by hand from the dev console. It prints the interface (link,
//! addresses, router, DNS servers, duplicate address detection), resolves a name and runs a TCP echo against it.
//!
//! **Nothing about the target is in the app.** The host and port come from `/sd/data/target` (the app's own directory, the
//! card's `/data/nettool/target`): one line, `<host> <port>`, written before the run by the dev console's fs words. A missing
//! file is a usage line and the interface report, nothing else. The echo target is a service the bench owner runs on the lab
//! network (an echo server, port 7 or any), never a public host.
//!
//! The output carries the addresses of the lab network. Read it on the bench; do not paste it into a public issue.
//! Needs `cap::NET`, which an SD app may hold.
#![no_std]
#![no_main]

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
const PAYLOAD: &[u8] = b"lichen nettool echo 0123456789";
/// Waiting: 20 ms between polls, so 500 polls are 10 s.
const POLL: Duration = Duration::from_millis(20);
const TRIES: u32 = 500;

fn wait() {
    let _ = Clock(Sys).sleep(POLL);
}

fn now_ms() -> u64 {
    Clock(Sys).now().map_or(0, |t| t.as_micros() / 1000)
}

/// `<host> <port>` from the target file.
fn target(buf: &mut [u8; 160]) -> Result<(&str, u16)> {
    let n = Fs::connect(Sys)?.read_file(TARGET, buf)?;
    let text = core::str::from_utf8(&buf[..n]).map_err(|_| Error::INVAL)?.trim();
    let (host, port) = text.split_once(' ').ok_or(Error::INVAL)?;
    let port = port.trim().parse::<u16>().map_err(|_| Error::INVAL)?;
    if host.is_empty() || port == 0 {
        return Err(Error::INVAL);
    }
    Ok((host, port))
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

fn echo(net: &mut Net, host: &str, port: u16) -> Result<()> {
    let s: Socket = net.tcp(Family::Any)?;
    let t0 = now_ms();
    let r = echo_on(net, s, host, port, t0);
    let _ = net.release(s);
    r
}

fn echo_on(net: &mut Net, s: Socket, host: &str, port: u16, t0: u64) -> Result<()> {
    net.connect_host(s, host, port)?;
    let st = net.wait_for(TRIES, wait, |n| {
        let st = n.status(s)?;
        if let Some(e) = st.failed() {
            return Err(e);
        }
        Ok(st.established().then_some(st))
    })?;
    if let Some((ip, p)) = st.peer {
        println!("nettool: connected to {ip} port {p} in {} ms", now_ms() - t0);
    }
    let sent = net.send(s, PAYLOAD)?;
    let mut got = [0u8; 64];
    let mut n = 0;
    net.wait_for(TRIES, wait, |net| match net.recv(s, &mut got[n..]) {
        Ok(0) => Ok(Some(())),
        Ok(k) => {
            n += k;
            Ok((n >= sent).then_some(()))
        }
        Err(Error::AGAIN) => Ok(None),
        Err(e) => Err(e),
    })?;
    let ok = got.get(..sent) == PAYLOAD.get(..sent);
    println!("nettool: echo {} ({} of {} bytes, {} ms)", if ok { "PASS" } else { "FAIL" }, n, sent, now_ms() - t0);
    let _ = net.close(s);
    if ok {
        Ok(())
    } else {
        Err(Error::PROTO)
    }
}

fn main(_: Args) -> Result<()> {
    let mut net = Net::connect(Sys)?;
    report(&mut net)?;
    let mut buf = [0u8; 160];
    let (host, port) = match target(&mut buf) {
        Ok(t) => t,
        Err(_) => {
            println!("nettool: no target; write '<host> <port>' to /data/nettool/target on the card, then run again");
            return Ok(());
        }
    };
    println!("nettool: target port {port}");
    match net.lookup(host, Family::Any, TRIES, wait) {
        Ok(addrs) => {
            for a in addrs.iter() {
                println!("nettool: dns {a}");
            }
        }
        Err(e) => {
            println!("nettool: dns FAIL {e}");
            return Ok(());
        }
    }
    if let Err(e) = echo(&mut net, host, port) {
        println!("nettool: echo FAIL {e}");
    }
    println!("nettool: done");
    Ok(())
}
entry!(main);
