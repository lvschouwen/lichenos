//! Bench only (feature `selftest`, never in a prod image: check.sh keeps its marker out of the prod bundle): once the card is
//! up, this process drives its own server with synthetic connections and proves the whole path on the badge, kernel block
//! service, SD driver and DMA included. Real clients need the #634 SD scope or a system app that writes; until then this is
//! how the done-when of #630 (read and write of the bench card through the service, an app without the capability is
//! refused) is exercised.
//!
//! One line of result: `fs-svc: selftest PASS bytes=N write_us=A read_us=B refused=-13` or `... FAIL <step> <code>`.
use super::{Srv, MSG_MAX};
use lichen_abi as abi;
use lichen_abi::msg::{decode, encode};
use lichen_abi::svc::fs::{open, FileKind, Reply, Request};
use lichen_fs::server::Peer;

/// What the bench writes: more than a cluster, so the engine allocates and chains.
const BYTES: usize = 4096;
const DIR: &str = "/sd/lichen-bench";
const FILE: &str = "/sd/lichen-bench/selftest.bin";

/// A system connection (the kernel's attestation) and an app's (none): the badges are the bench's own.
const SYS: Peer = Peer { badge: 0x5E1F_0001, pid: 0x101, caps: u32::MAX, system: true };
const APP: Peer = Peer { badge: 0x5E1F_0002, pid: 0x102, caps: u32::MAX, system: false };

/// What a reply boiled down to.
enum Out {
    Opened(u32),
    /// Bytes read, and whether every one is the pattern's.
    Data(usize, bool),
    Written(u16),
    Size(u64),
    Done,
}

/// One request; a read reply is checked against the pattern from file offset `base`.
fn call_at(srv: &mut Srv, who: &Peer, r: Request<'_>, base: usize) -> Result<Out, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 1, &mut buf).map_err(|_| abi::err::EINVAL)?;
    let len = srv.serve(who, &mut buf, n);
    let (_, p) = decode::<Reply>(&buf[..len]).map_err(|e| e.errno())?;
    match p {
        Err(code) => Err(code as isize),
        Ok(Reply::Opened { file }) => Ok(Out::Opened(file)),
        Ok(Reply::Data { data }) => {
            Ok(Out::Data(data.len(), data.iter().enumerate().all(|(i, &b)| b == pattern(base + i))))
        }
        Ok(Reply::Written { len }) => Ok(Out::Written(len)),
        Ok(Reply::Stat(s)) => Ok(Out::Size(if s.kind == FileKind::File { s.size } else { 0 })),
        Ok(_) => Ok(Out::Done),
    }
}

fn call(srv: &mut Srv, who: &Peer, r: Request<'_>) -> Result<Out, isize> {
    call_at(srv, who, r, 0)
}

fn pattern(i: usize) -> u8 {
    (i as u32).wrapping_mul(31).wrapping_add(7) as u8
}

fn fail(step: &str, code: isize) -> bool {
    let mut l = abi::Line::new();
    let _ = core::fmt::Write::write_fmt(&mut l, format_args!("fs-svc: selftest FAIL {step} {code}\n"));
    abi::write(l.as_str());
    false
}

fn now() -> u64 {
    abi::time_mono().unwrap_or(0)
}

/// Run once. True when every step held.
pub fn run(srv: &mut Srv) -> bool {
    // an app without the capability is refused before the card is touched
    let refused = match call(srv, &APP, Request::Stat { path: "/sd" }) {
        Err(e) if e == abi::err::EACCES => e,
        Err(e) => return fail("refuse", e),
        Ok(_) => return fail("refuse", 0),
    };
    if !matches!(call(srv, &APP, Request::Open { path: FILE, flags: open::WRITE | open::CREATE | open::TRUNC }), Err(e) if e == abi::err::EACCES)
    {
        return fail("refuse-open", 0);
    }
    match call(srv, &SYS, Request::MkDir { path: DIR }) {
        Ok(_) => {}
        Err(e) if e == abi::err::EEXIST => {}
        Err(e) => return fail("mkdir", e),
    }
    let t0 = now();
    let f = match call(srv, &SYS, Request::Open { path: FILE, flags: open::WRITE | open::CREATE | open::TRUNC }) {
        Ok(Out::Opened(f)) => f,
        Ok(_) => return fail("create", 0),
        Err(e) => return fail("create", e),
    };
    let mut chunk = [0u8; abi::svc::fs::IO_MAX];
    let mut at = 0;
    while at < BYTES {
        let n = chunk.len().min(BYTES - at);
        for (j, b) in chunk[..n].iter_mut().enumerate() {
            *b = pattern(at + j);
        }
        match call(srv, &SYS, Request::Write { file: f, data: &chunk[..n] }) {
            Ok(Out::Written(w)) if w as usize == n => at += n,
            Ok(_) => return fail("write", 0),
            Err(e) => return fail("write", e),
        }
    }
    if let Err(e) = call(srv, &SYS, Request::Close { file: f }) {
        return fail("close", e);
    }
    let t1 = now();
    match call(srv, &SYS, Request::Stat { path: FILE }) {
        Ok(Out::Size(s)) if s == BYTES as u64 => {}
        Ok(_) => return fail("size", 0),
        Err(e) => return fail("stat", e),
    }
    let f = match call(srv, &SYS, Request::Open { path: FILE, flags: open::READ }) {
        Ok(Out::Opened(f)) => f,
        Ok(_) => return fail("reopen", 0),
        Err(e) => return fail("reopen", e),
    };
    let mut got = 0;
    while got < BYTES {
        match call_at(srv, &SYS, Request::Read { file: f, len: abi::svc::fs::IO_MAX as u16 }, got) {
            Ok(Out::Data(0, _)) => return fail("short", got as isize),
            Ok(Out::Data(n, ok)) => {
                if !ok {
                    return fail("compare", got as isize);
                }
                got += n;
            }
            Ok(_) => return fail("read", 0),
            Err(e) => return fail("read", e),
        }
    }
    let _ = call(srv, &SYS, Request::Close { file: f });
    let t2 = now();
    if let Err(e) = call(srv, &SYS, Request::Remove { path: FILE }) {
        return fail("remove", e);
    }
    let mut l = abi::Line::new();
    let _ = core::fmt::Write::write_fmt(
        &mut l,
        format_args!(
            "fs-svc: selftest PASS bytes={BYTES} write_us={} read_us={} refused={refused}\n",
            t1.saturating_sub(t0),
            t2.saturating_sub(t1)
        ),
    );
    abi::write(l.as_str());
    true
}
