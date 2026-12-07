//! The fs bench (#630; feature `fs-bench`, prod plus this, never release): once the card is up, a script of fs requests
//! through the service's own `Services::call`, as the router would make them, one request per serve pass. Three
//! synthetic connections: `RW` (the whole card), `RO` (read only) and `NONE` (no scope: every request refused).
//! Each request prints one `fsbench` row with its answer and time; the run ends with `fsbench done`.
//!
//! The write rows create `/sd/lichen-bench/t.bin` (896 bytes, a pattern seeded by the boot time), read it back, list
//! it, and remove the file and the directory again. `LICHEN_FS_BENCH_RO=1` at build time leaves them out: that image
//! only mounts, stats and lists the card's root.
//!
//! The card-missing row runs before the card is powered (`fs::claim`): an unpowered card cannot answer, so the probe
//! must end `Absent` (skipped when VO4 was on already).
use super::svc;
use crate::kprintln;
use lichen_abi::msg::{decode, encode};
use lichen_abi::svc::fs::{open, FileKind, Reply, Request, IO_MAX};
use lichen_abi::svc::id;
use lichen_kcore::fssvc::{Policy, Rights};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut, MSG_MAX};

/// Leave out the write rows (a first look at an owner's card).
const READ_ONLY: bool = option_env!("LICHEN_FS_BENCH_RO").is_some();

const RW: ConnInfo = ConnInfo { conn: 13, client: 0, pid: 0x7101, badge: 1, caps: 0 };
const RO: ConnInfo = ConnInfo { conn: 14, client: 0, pid: 0x7102, badge: 2, caps: 0 };
const NONE: ConnInfo = ConnInfo { conn: 15, client: 0, pid: 0x7103, badge: 3, caps: 0 };

/// The bench's policy: `RW` the whole card, `RO` read only, anyone else nothing.
pub struct Bench;
impl Policy for Bench {
    fn scope(&self, c: &ConnInfo) -> Option<(&'static str, Rights)> {
        match c.pid {
            p if p == RW.pid => Some(("/", Rights::READ_WRITE)),
            p if p == RO.pid => Some(("/", Rights::READ)),
            _ => None,
        }
    }
}

const DIR: &str = "/sd/lichen-bench";
const FILE: &str = "/sd/lichen-bench/t.bin";
/// Chunks written and read back (IO_MAX each).
const CHUNKS: usize = 4;

struct Run {
    step: usize,
    file: u32,
    seed: u32,
    pass: u32,
    fail: u32,
    worst_us: u64,
    read: usize,
    done: bool,
}
static RUN: crate::global::Global<Run> =
    crate::global::Global::new(Run { step: 0, file: 0, seed: 0, pass: 0, fail: 0, worst_us: 0, read: 0, done: false });

fn pattern(seed: u32, at: usize) -> u8 {
    (seed.wrapping_mul(31).wrapping_add(at as u32 * 7) >> 3) as u8
}

/// The card-missing row (before VO4): `r` is the probe's first step on an unpowered card.
pub(super) fn absent_row(r: Option<crate::platform::hw::sdcard::Step>) {
    use crate::platform::hw::sdcard::{Error, Step};
    match r {
        None => kprintln!("fsbench absent skip vo4=was_on"),
        Some(Step::Failed(Error::Absent)) => kprintln!("fsbench absent ok reported=no_card"),
        Some(s) => kprintln!("fsbench absent FAIL got={s:?}"),
    }
}

/// One step of the script, once the card is up. Core 0's serve pass.
pub(super) fn poll() {
    // SAFETY: core 0's serve loop only; the reference ends with this call.
    let r = unsafe { RUN.get() };
    if r.done {
        return;
    }
    if r.step == 0 {
        r.seed = crate::timebase::now_us() as u32 | 1;
        kprintln!("fsbench start write={}", !READ_ONLY as u8);
    }
    let i = r.step;
    r.step += 1;
    let more = if READ_ONLY { read_only(r, i) } else { script(r, i) };
    if !more {
        r.done = true;
        kprintln!("fsbench done pass={} fail={} worst_call_us={}", r.pass, r.fail, r.worst_us);
    }
}

/// What a request answered, kept short for a row.
enum Got {
    Ok(Reply<'static>),
    Data([u8; IO_MAX], usize),
    Err(isize),
}

fn call(r: &mut Run, c: &ConnInfo, req: Request) -> Got {
    let mut buf = [0u8; MSG_MAX];
    let Ok(n) = encode(&req, r.step as u32, &mut buf) else { return Got::Err(0) };
    let t0 = crate::timebase::now_us();
    let out = svc().call(id::FS, c, &mut buf, n, Moved::NONE, false);
    let us = crate::timebase::now_us() - t0;
    r.worst_us = r.worst_us.max(us);
    match out {
        SvcOut::Reply { len, .. } => match decode::<Reply>(&buf[..len as usize]) {
            Ok((_, Ok(Reply::Data { data }))) => {
                let mut d = [0u8; IO_MAX];
                d[..data.len()].copy_from_slice(data);
                Got::Data(d, data.len())
            }
            Ok((_, Ok(rep))) => Got::Ok(owned(rep)),
            _ => Got::Err(0),
        },
        SvcOut::Fail(e) => Got::Err(e),
        SvcOut::Hold => Got::Err(1),
    }
}

/// A reply without borrowed bytes (Data is copied in `call`; an entry's name is dropped).
fn owned(r: Reply) -> Reply<'static> {
    match r {
        Reply::Opened { file } => Reply::Opened { file },
        Reply::Closed => Reply::Closed,
        Reply::Written { len } => Reply::Written { len },
        Reply::Sought { pos } => Reply::Sought { pos },
        Reply::Stat(s) => Reply::Stat(s),
        Reply::Entry(e) => Reply::Entry(e.map(|e| lichen_abi::svc::fs::DirEntry { name: "", ..e })),
        Reply::Made => Reply::Made,
        Reply::Renamed => Reply::Renamed,
        Reply::Removed => Reply::Removed,
        Reply::StatFs(s) => Reply::StatFs(s),
        Reply::Card(c) => Reply::Card(c),
        Reply::Data { .. } => Reply::Data { data: &[] },
    }
}

fn row(r: &mut Run, name: &str, ok: bool, detail: core::fmt::Arguments) {
    if ok {
        r.pass += 1;
    } else {
        r.fail += 1;
    }
    kprintln!("fsbench {name} {} {detail}", if ok { "ok" } else { "FAIL" });
}

/// The first rows of both scripts: the card, a refused connection, the mount (a stat of the root). False to stop.
fn common(r: &mut Run, i: usize) -> Option<bool> {
    match i {
        0 => {
            let g = call(r, &RW, Request::Card);
            let ok = matches!(g, Got::Ok(Reply::Card(c)) if c.present && c.capacity > 0);
            let cap = if let Got::Ok(Reply::Card(c)) = g { c.capacity >> 20 } else { 0 };
            row(r, "card", ok, format_args!("present={} mib={cap}", ok as u8));
        }
        1 => {
            let g = call(r, &NONE, Request::Stat { path: "/sd" });
            let e = if let Got::Err(e) = g { e } else { 0 };
            row(r, "refused", e == lichen_abi::err::EACCES, format_args!("errno={e}"));
        }
        2 => {
            let t0 = crate::timebase::now_us();
            let g = call(r, &RW, Request::Stat { path: "/sd" });
            let ok = matches!(g, Got::Ok(Reply::Stat(_)));
            let e = if let Got::Err(e) = g { e } else { 0 };
            row(r, "mount", ok, format_args!("us={} errno={e}", crate::timebase::now_us() - t0));
            return Some(ok);
        }
        _ => return None,
    }
    Some(true)
}

fn read_only(r: &mut Run, i: usize) -> bool {
    if let Some(go) = common(r, i) {
        return go;
    }
    match i {
        3 => open_dir(r, "/sd"),
        4..=11 => list_one(r),
        _ => false,
    }
}

fn open_dir(r: &mut Run, path: &str) -> bool {
    let g = call(r, &RW, Request::Open { path, flags: open::DIR });
    r.file = if let Got::Ok(Reply::Opened { file }) = g { file } else { 0 };
    let ok = r.file != 0;
    row(r, "opendir", ok, format_args!("path={path}"));
    r.file != 0
}

/// One READDIR row; false at the end of the listing.
fn list_one(r: &mut Run) -> bool {
    let mut b = [0u8; MSG_MAX];
    let Ok(n) = encode(&Request::ReadDir { dir: r.file }, 1, &mut b) else { return false };
    let out = svc().call(id::FS, &RW, &mut b, n, Moved::NONE, false);
    let SvcOut::Reply { len, .. } = out else {
        row(r, "readdir", false, format_args!("{out:?}"));
        return false;
    };
    match decode::<Reply>(&b[..len as usize]) {
        Ok((_, Ok(Reply::Entry(Some(e))))) => {
            row(
                r,
                "readdir",
                true,
                format_args!("name={} dir={} size={}", e.name, (e.kind == FileKind::Dir) as u8, e.size),
            );
            true
        }
        Ok((_, Ok(Reply::Entry(None)))) => {
            row(r, "readdir", true, format_args!("end"));
            false
        }
        other => {
            row(r, "readdir", false, format_args!("{:?}", other.map(|(h, _)| h.op)));
            false
        }
    }
}

fn script(r: &mut Run, i: usize) -> bool {
    if let Some(go) = common(r, i) {
        return go;
    }
    const W0: usize = 5;
    const R0: usize = W0 + CHUNKS + 2;
    match i {
        3 => {
            let g = call(r, &RW, Request::MkDir { path: DIR });
            let e = if let Got::Err(e) = g { e } else { 0 };
            row(r, "mkdir", e == 0 || e == lichen_abi::err::EEXIST, format_args!("errno={e}"));
        }
        4 => {
            let g = call(r, &RW, Request::Open { path: FILE, flags: open::WRITE | open::CREATE | open::TRUNC });
            r.file = if let Got::Ok(Reply::Opened { file }) = g { file } else { 0 };
            let f = r.file;
            row(r, "create", f != 0, format_args!("file={f:#x}"));
            return r.file != 0;
        }
        n if (W0..W0 + CHUNKS).contains(&n) => {
            let k = n - W0;
            let mut data = [0u8; IO_MAX];
            for (j, b) in data.iter_mut().enumerate() {
                *b = pattern(r.seed, k * IO_MAX + j);
            }
            let g = call(r, &RW, Request::Write { file: r.file, data: &data });
            let ok = matches!(g, Got::Ok(Reply::Written { len }) if len as usize == IO_MAX);
            row(r, "write", ok, format_args!("chunk={k}"));
            return ok;
        }
        n if n == W0 + CHUNKS => {
            let ok = matches!(call(r, &RW, Request::Close { file: r.file }), Got::Ok(Reply::Closed));
            row(r, "close", ok, format_args!("bytes={}", CHUNKS * IO_MAX));
            return ok;
        }
        n if n == W0 + CHUNKS + 1 => {
            let g = call(r, &RW, Request::Open { path: FILE, flags: open::READ });
            r.file = if let Got::Ok(Reply::Opened { file }) = g { file } else { 0 };
            r.read = 0;
            let f = r.file;
            row(r, "open", f != 0, format_args!("file={f:#x}"));
            return r.file != 0;
        }
        n if (R0..R0 + CHUNKS + 1).contains(&n) => return read_back(r),
        n if n == R0 + CHUNKS + 1 => {
            let ok = matches!(call(r, &RW, Request::Close { file: r.file }), Got::Ok(Reply::Closed));
            let n = r.read;
            row(r, "close", ok, format_args!("read={n}"));
        }
        n if n == R0 + CHUNKS + 2 => {
            let g = call(r, &RO, Request::Open { path: FILE, flags: open::WRITE | open::CREATE | open::TRUNC });
            let e = if let Got::Err(e) = g { e } else { 0 };
            row(r, "ro_write_refused", e == lichen_abi::err::EACCES, format_args!("errno={e}"));
        }
        n if n == R0 + CHUNKS + 3 => {
            let g = call(r, &RO, Request::Stat { path: FILE });
            let ok = matches!(g, Got::Ok(Reply::Stat(s)) if s.size as usize == CHUNKS * IO_MAX);
            row(r, "ro_stat", ok, format_args!("size_ok={}", ok as u8));
        }
        n if n == R0 + CHUNKS + 4 => return open_dir(r, DIR),
        n if n == R0 + CHUNKS + 5 => return list_one(r),
        n if n == R0 + CHUNKS + 6 => {
            let _ = call(r, &RW, Request::Close { file: r.file });
            let ok = matches!(call(r, &RW, Request::Remove { path: FILE }), Got::Ok(Reply::Removed));
            row(r, "remove", ok, format_args!("path={FILE}"));
        }
        n if n == R0 + CHUNKS + 7 => {
            let ok = matches!(call(r, &RW, Request::Remove { path: DIR }), Got::Ok(Reply::Removed));
            let gone =
                matches!(call(r, &RW, Request::Stat { path: FILE }), Got::Err(e) if e == lichen_abi::err::ENOENT);
            row(r, "cleanup", ok && gone, format_args!("dir_removed={} file_gone={}", ok as u8, gone as u8));
            return false;
        }
        _ => return false,
    }
    true
}

/// One READ of up to IO_MAX bytes, compared with the pattern; the read after the last chunk must be empty.
fn read_back(r: &mut Run) -> bool {
    let len = IO_MAX as u16;
    match call(r, &RW, Request::Read { file: r.file, len }) {
        Got::Data(d, n) => {
            let at = r.read;
            let same = (0..n).all(|j| d[j] == pattern(r.seed, at + j));
            r.read += n;
            let end = n == 0;
            let ok = same && (end == (at == CHUNKS * IO_MAX));
            row(r, "read", ok, format_args!("at={at} n={n} match={}", same as u8));
            ok
        }
        Got::Err(e) => {
            row(r, "read", false, format_args!("errno={e}"));
            false
        }
        Got::Ok(_) => {
            row(r, "read", false, format_args!("not data"));
            false
        }
    }
}
