//! The link-loss bench tool (#770): one TCP echo connection, exchanged every 500 ms for 150 s. While it runs the bench drops the
//! link (`wifi leave`, a few seconds, `wifi join`) or the access point goes away: the open connection must FAIL CLEANLY (an error within 10 s, never a hang
//! and never a wrong byte), and the app must be able to connect again once the link and an address are back and exchange once
//! more. Reads `/sd/data/target` (`<host> <port>`, as nettool). Prints one line per event: `netlink: ok n=<exchanges>`
//! (every 10th), `netlink: lost after <n> ok (<err>) in <ms> ms`, `netlink: reconnected`, then `RESULT PASS` when a failure was
//! seen and an exchange worked after it, `RESULT FAIL` when none failed (the bench did not break the link), or none worked
//! afterwards. Needs `cap::NET`.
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
    name: "netlink",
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
const PAYLOAD: &[u8] = b"lichen netlink echo 0123456789";
const RUN_MS: u64 = 150_000;
/// An exchange (or a connect) that has not finished in this long failed: a hang is a defect, not an outcome.
const OP_MS: u64 = 10_000;
const POLL: Duration = Duration::from_millis(20);

fn now_ms() -> u64 {
    Clock(Sys).now().map_or(0, |t| t.as_micros() / 1000)
}

fn nap(d: Duration) {
    let _ = Clock(Sys).sleep(d);
}

fn target(buf: &mut [u8; 160]) -> Result<(&str, u16)> {
    let n = Fs::connect(Sys)?.read_file(TARGET, buf)?;
    let text = core::str::from_utf8(buf.get(..n).ok_or(Error::INVAL)?).map_err(|_| Error::INVAL)?;
    let mut it = text.split_whitespace();
    let host = it.next().ok_or(Error::INVAL)?;
    let port = it.next().ok_or(Error::INVAL)?.parse::<u16>().map_err(|_| Error::INVAL)?;
    Ok((host, port))
}

/// Connects to `host:port` (a name is looked up each time: the link may have a new address) within `OP_MS`.
fn open(net: &mut Net, host: &str, port: u16) -> Result<Socket> {
    let addr = net.lookup(host, Family::V4, 500, || nap(POLL))?.first().ok_or(Error::NOENT)?;
    let s = net.tcp(Family::V4)?;
    let t0 = now_ms();
    let r = net.connect_addr(s, addr, port).and_then(|()| loop {
        let st = net.status(s)?;
        if let Some(e) = st.failed() {
            break Err(e);
        }
        if st.established() {
            break Ok(());
        }
        if now_ms() - t0 > OP_MS {
            break Err(Error::TIMEDOUT);
        }
        nap(POLL);
    });
    if r.is_err() {
        let _ = net.close(s);
        let _ = net.release(s);
    }
    r.map(|()| s)
}

/// One send and the whole echo back, within `OP_MS`; any error, a short or different echo, or the deadline is a failure.
fn exchange(net: &mut Net, s: Socket) -> Result<()> {
    let t0 = now_ms();
    let mut at = 0;
    while at < PAYLOAD.len() {
        match net.send(s, &PAYLOAD[at..]) {
            Ok(k) => at += k,
            Err(Error::AGAIN) => nap(POLL),
            Err(e) => return Err(e),
        }
        if now_ms() - t0 > OP_MS {
            return Err(Error::TIMEDOUT);
        }
    }
    let mut got = [0u8; 64];
    let mut n = 0;
    while n < PAYLOAD.len() {
        match net.recv(s, &mut got[n..PAYLOAD.len()]) {
            Ok(0) => return Err(Error::PROTO),
            Ok(k) => n += k,
            Err(Error::AGAIN) => nap(POLL),
            Err(e) => return Err(e),
        }
        if now_ms() - t0 > OP_MS {
            return Err(Error::TIMEDOUT);
        }
    }
    if got.get(..n) == Some(PAYLOAD) {
        Ok(())
    } else {
        Err(Error::PROTO)
    }
}

/// (passed, losses seen)
fn run() -> Result<(bool, u32)> {
    let mut buf = [0u8; 160];
    let (host, port) = target(&mut buf)?;
    let mut net = Net::connect(Sys)?;
    let start = now_ms();
    let (mut ok_total, mut ok_run, mut lost, mut after) = (0u32, 0u32, 0u32, 0u32);
    let mut sock: Option<Socket> = None;
    let mut lost_at = 0;
    while now_ms() - start < RUN_MS {
        let Some(s) = sock else {
            // not connected: try again, quietly, once a second
            match open(&mut net, host, port) {
                Ok(s) => {
                    sock = Some(s);
                    if lost > 0 {
                        println!("netlink: reconnected after {} ms", now_ms() - lost_at);
                    }
                }
                Err(_) => nap(Duration::from_secs(1)),
            }
            continue;
        };
        match exchange(&mut net, s) {
            Ok(()) => {
                ok_total += 1;
                ok_run += 1;
                if lost > 0 {
                    after += 1;
                }
                if ok_total % 10 == 0 {
                    println!("netlink: ok n={ok_total}");
                }
            }
            Err(e) => {
                lost += 1;
                lost_at = now_ms();
                println!("netlink: lost after {ok_run} ok ({e:?})");
                ok_run = 0;
                let _ = net.close(s);
                let _ = net.release(s);
                sock = None;
            }
        }
        nap(Duration::from_millis(500));
    }
    if let Some(s) = sock {
        let _ = net.close(s);
        let _ = net.release(s);
    }
    println!("netlink: exchanges={ok_total} losses={lost} after_loss={after}");
    Ok((lost > 0 && after > 0, lost))
}

fn main(_: Args) -> Result<()> {
    let (ok, why) = match run() {
        Ok((true, _)) => (true, ""),
        Ok((false, 0)) => (false, " (no loss seen: the link was never broken while it ran)"),
        Ok((false, _)) => (false, " (the link broke but no exchange worked afterwards)"),
        Err(_) => (false, " (the target file or the net service was not usable)"),
    };
    println!("netlink: RESULT {}{why}", if ok { "PASS" } else { "FAIL" });
    if ok {
        Ok(())
    } else {
        Err(Error::INVAL)
    }
}
entry!(main);
