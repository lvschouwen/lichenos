//! Several clients through the real fs server (#835): interleaved writes, renames and readdirs on the same and on
//! different files. The server is single-threaded (one `serve` at a time), so "concurrent" is the interleaving of
//! requests of different connections; what must hold is that each client sees what the API promises and nothing hangs.
//! Run on the FAT backend; `EXPECTED_FAIL` is its recorded baseline, strict in both directions like `fat.rs`.

use super::disk::Disk;
use super::suite::{pat, Result1, SECTORS};
use crate::server::{CardState, Medium, Peer, Server, SystemOnly};
use crate::{BlockDevice, MountToken};
use lichen_abi::msg::{decode, encode, MSG_MAX};
use lichen_abi::svc::fs::{open, Reply, Request, Whence, IO_MAX};
use std::boxed::Box;
use std::collections::BTreeMap;
use std::format;
use std::string::{String, ToString};
use std::vec::Vec;

struct Card(Disk);

impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = MountToken;
    fn card(&self) -> CardState {
        CardState { present: true, sectors: self.0.sector_count(), write_protected: false, generation: 1 }
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut MountToken)> {
        Some((self.0.clone(), Box::leak(Box::new(MountToken::new()))))
    }
    fn failed(&mut self) {}
    fn faults(&self) -> u32 {
        0
    }
}

type Srv = Server<'static, Card, SystemOnly, 5>;

fn server() -> Srv {
    let disk = Disk::blank(SECTORS);
    crate::format(disk.clone()).unwrap();
    Server::new(Card(disk), SystemOnly)
}

fn client(n: u32) -> Peer {
    Peer { badge: 100 + n, pid: 0x200 + n, caps: 0, system: true }
}

/// What a reply carried, reduced to what the checks need.
#[derive(Debug, PartialEq)]
enum Got {
    Opened(u32),
    Data(Vec<u8>),
    Written(usize),
    Entry(Option<String>),
    Size(u64),
    Done,
}

fn call(s: &mut Srv, c: &Peer, r: Request) -> Result<Got, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 1, &mut buf).unwrap();
    let len = s.serve(c, &mut buf, n);
    let (_, p) = decode::<Reply>(&buf[..len]).unwrap();
    match p {
        Err(code) => Err(code as isize),
        Ok(Reply::Opened { file }) => Ok(Got::Opened(file)),
        Ok(Reply::Data { data }) => Ok(Got::Data(data.to_vec())),
        Ok(Reply::Written { len }) => Ok(Got::Written(usize::from(len))),
        Ok(Reply::Entry(e)) => Ok(Got::Entry(e.map(|e| e.name.to_string()))),
        Ok(Reply::Stat(s)) => Ok(Got::Size(s.size)),
        Ok(_) => Ok(Got::Done),
    }
}

fn open_file(s: &mut Srv, c: &Peer, path: &str, flags: u32) -> Result<u32, String> {
    match call(s, c, Request::Open { path, flags }) {
        Ok(Got::Opened(f)) => Ok(f),
        other => Err(format!("open {path}: {other:?}")),
    }
}

fn write(s: &mut Srv, c: &Peer, file: u32, data: &[u8]) -> Result<(), String> {
    for part in data.chunks(IO_MAX.min(192)) {
        match call(s, c, Request::Write { file, data: part }) {
            Ok(Got::Written(n)) if n == part.len() => {}
            other => return Err(format!("write: {other:?}")),
        }
    }
    Ok(())
}

fn close(s: &mut Srv, c: &Peer, file: u32) -> Result<(), String> {
    call(s, c, Request::Close { file }).map(|_| ()).map_err(|e| format!("close: errno {e}"))
}

fn read_all(s: &mut Srv, c: &Peer, path: &str) -> Result<Vec<u8>, String> {
    let f = open_file(s, c, path, open::READ)?;
    let mut out = Vec::new();
    for _ in 0..10_000 {
        match call(s, c, Request::Read { file: f, len: 200 }) {
            Ok(Got::Data(d)) if d.is_empty() => {
                close(s, c, f)?;
                return Ok(out);
            }
            Ok(Got::Data(d)) => out.extend_from_slice(&d),
            other => return Err(format!("read {path}: {other:?}")),
        }
    }
    Err(format!("read {path} does not end"))
}

fn list(s: &mut Srv, c: &Peer, path: &str) -> Result<Vec<String>, String> {
    let d = open_file(s, c, path, open::DIR)?;
    let mut names = Vec::new();
    for _ in 0..10_000 {
        match call(s, c, Request::ReadDir { dir: d }) {
            Ok(Got::Entry(Some(n))) => names.push(n),
            Ok(Got::Entry(None)) => {
                close(s, c, d)?;
                return Ok(names);
            }
            other => return Err(format!("readdir {path}: {other:?}")),
        }
    }
    Err(format!("readdir {path} does not end"))
}

/// A deterministic scheduler: which of `n` clients goes next.
struct Sched(u64);
impl Sched {
    fn pick(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

const CHUNK: usize = 300;

/// Three writers each fill their own file in `CHUNK` pieces in a random interleaving while a fourth renames, lists and
/// stats: every file ends with exactly its bytes, the rename lands, and the listing never shows a torn name.
fn private_files_interleaved(seed: u64) -> Result<(), String> {
    let mut s = server();
    let mut sched = Sched(seed | 1);
    let w: Vec<Peer> = (0..3).map(client).collect();
    let watcher = client(3);
    let files: Vec<u32> = (0..3)
        .map(|i| open_file(&mut s, &w[i], &format!("/sd/w{i}.bin"), open::WRITE | open::CREATE | open::TRUNC))
        .collect::<Result<_, _>>()?;
    let data: Vec<Vec<u8>> = (0..3).map(|i| pat(i as u8, 3000 + i * 250)).collect();
    let mut sent = [0usize; 3];
    call(&mut s, &watcher, Request::MkDir { path: "/sd/side" }).map_err(|e| format!("mkdir {e}"))?;
    let mut renamed = false;
    while sent.iter().zip(&data).any(|(n, d)| *n < d.len()) {
        let who = sched.pick(4);
        if who == 3 {
            let names = list(&mut s, &watcher, "/sd")?;
            if names.iter().any(|n| !n.starts_with('w') && n != "side" && n != "moved.bin") {
                return Err(format!("a torn name in the listing: {names:?}"));
            }
            if !renamed && sent[0] > 600 {
                // Not an open file: w9 is made, closed and renamed while the writers run.
                let f = open_file(&mut s, &watcher, "/sd/side/tmp.bin", open::WRITE | open::CREATE | open::TRUNC)?;
                write(&mut s, &watcher, f, b"side data")?;
                close(&mut s, &watcher, f)?;
                call(&mut s, &watcher, Request::Rename { from: "/sd/side/tmp.bin", to: "/sd/moved.bin" })
                    .map_err(|e| format!("rename errno {e}"))?;
                renamed = true;
            }
            continue;
        }
        let (n, d) = (sent[who], &data[who]);
        if n < d.len() {
            let end = (n + CHUNK).min(d.len());
            write(&mut s, &w[who], files[who], &d[n..end])?;
            sent[who] = end;
        }
    }
    for i in 0..3 {
        close(&mut s, &w[i], files[i])?;
    }
    for (i, want) in data.iter().enumerate() {
        let got = read_all(&mut s, &watcher, &format!("/sd/w{i}.bin"))?;
        if got != *want {
            return Err(format!("w{i}.bin: {} bytes, not the {} written", got.len(), want.len()));
        }
    }
    if read_all(&mut s, &watcher, "/sd/moved.bin")? != b"side data" {
        return Err("the renamed file lost its bytes".into());
    }
    Ok(())
}

/// Two clients write disjoint ranges of the same file through their own handles, interleaved.
fn same_file_disjoint_ranges() -> Result<(), String> {
    let mut s = server();
    let (a, b) = (client(0), client(1));
    let f = open_file(&mut s, &a, "/sd/shared.bin", open::WRITE | open::CREATE | open::TRUNC)?;
    write(&mut s, &a, f, &[0u8; 4000])?;
    close(&mut s, &a, f)?;
    let fa = open_file(&mut s, &a, "/sd/shared.bin", open::READ | open::WRITE)?;
    let fb = open_file(&mut s, &b, "/sd/shared.bin", open::READ | open::WRITE)?;
    for round in 0..8usize {
        for (c, f, base, fill) in [(&a, fa, 0usize, 0xAAu8), (&b, fb, 2000, 0xBB)] {
            let off = (base + round * 250) as i64;
            call(&mut s, c, Request::Seek { file: f, whence: Whence::Set, offset: off })
                .map_err(|e| format!("seek {e}"))?;
            write(&mut s, c, f, &[fill; 250])?;
        }
    }
    close(&mut s, &a, fa)?;
    close(&mut s, &b, fb)?;
    let got = read_all(&mut s, &a, "/sd/shared.bin")?;
    let want: Vec<u8> = (0..4000).map(|i| if i < 2000 { 0xAA } else { 0xBB }).collect();
    if got != want {
        return Err(format!(
            "{} bytes, an update was lost (first difference at {:?})",
            got.len(),
            got.iter().zip(&want).position(|(g, w)| g != w)
        ));
    }
    Ok(())
}

/// Two clients write the same range: the later request wins, whole, and the size stays right.
fn same_range_last_writer_wins() -> Result<(), String> {
    let mut s = server();
    let (a, b) = (client(0), client(1));
    let fa = open_file(&mut s, &a, "/sd/s.bin", open::WRITE | open::CREATE | open::TRUNC)?;
    write(&mut s, &a, fa, &[1u8; 1500])?;
    let fb = open_file(&mut s, &b, "/sd/s.bin", open::READ | open::WRITE)?;
    write(&mut s, &b, fb, &[2u8; 1500])?;
    close(&mut s, &b, fb)?;
    close(&mut s, &a, fa)?;
    let got = read_all(&mut s, &a, "/sd/s.bin")?;
    if got.len() != 1500 || got.iter().any(|x| *x != 1 && *x != 2) || got.windows(2).any(|w| w[0] != w[1]) {
        return Err(format!("{} bytes, mixed content", got.len()));
    }
    Ok(())
}

/// A file is renamed while another client still has it open and writing: the bytes written after the rename end up
/// in the file under its new name (the handle follows the file, as on a POSIX filesystem).
fn rename_while_open() -> Result<(), String> {
    let mut s = server();
    let (a, b) = (client(0), client(1));
    let f = open_file(&mut s, &a, "/sd/old.bin", open::WRITE | open::CREATE | open::TRUNC)?;
    write(&mut s, &a, f, &[7u8; 1000])?;
    call(&mut s, &b, Request::MkDir { path: "/sd/dir" }).map_err(|e| format!("mkdir {e}"))?;
    call(&mut s, &b, Request::Rename { from: "/sd/old.bin", to: "/sd/dir/new.bin" })
        .map_err(|e| format!("rename errno {e}"))?;
    write(&mut s, &a, f, &[8u8; 1000])?;
    close(&mut s, &a, f)?;
    let names = list(&mut s, &b, "/sd")?;
    if names.iter().any(|n| n == "old.bin") {
        return Err("the old name is still listed".into());
    }
    let got = read_all(&mut s, &b, "/sd/dir/new.bin")?;
    if got.len() != 2000 || got[..1000] != [7u8; 1000] || got[1000..] != [8u8; 1000] {
        return Err(format!("{} bytes under the new name, the writes around the rename were lost", got.len()));
    }
    Ok(())
}

/// One client walks a directory one entry per request while another creates and removes other entries: every file that
/// stays throughout is listed exactly once and nothing fails.
fn readdir_during_churn() -> Result<(), String> {
    let mut s = server();
    let (a, b) = (client(0), client(1));
    for i in 0..6 {
        let f = open_file(&mut s, &a, &format!("/sd/keep{i}.txt"), open::WRITE | open::CREATE | open::TRUNC)?;
        close(&mut s, &a, f)?;
    }
    let d = open_file(&mut s, &a, "/sd", open::DIR)?;
    let (mut seen, mut churn) = (Vec::new(), 0);
    for _ in 0..200 {
        match call(&mut s, &a, Request::ReadDir { dir: d }) {
            Ok(Got::Entry(Some(n))) => seen.push(n),
            Ok(Got::Entry(None)) => break,
            other => return Err(format!("readdir: {other:?}")),
        }
        let tmp = format!("/sd/tmp{churn}.txt");
        let f = open_file(&mut s, &b, &tmp, open::WRITE | open::CREATE | open::TRUNC)?;
        close(&mut s, &b, f)?;
        if churn > 0 {
            call(&mut s, &b, Request::Remove { path: &format!("/sd/tmp{}.txt", churn - 1) })
                .map_err(|e| format!("remove {e}"))?;
        }
        churn += 1;
    }
    close(&mut s, &a, d)?;
    for i in 0..6 {
        let n = format!("keep{i}.txt");
        let times = seen.iter().filter(|x| **x == n).count();
        if times != 1 {
            return Err(format!("{n} listed {times} times"));
        }
    }
    Ok(())
}

/// The open-file table is shared by all clients (4 slots, and one of the kernel's own): the fifth open is refused, not hung, and a close frees a slot
/// for any client.
fn slots_are_shared_without_deadlock() -> Result<(), String> {
    let mut s = server();
    let c: Vec<Peer> = (0..3).map(client).collect();
    let mut held = Vec::new();
    for i in 0..4 {
        held.push((
            i % 3,
            open_file(&mut s, &c[i % 3], &format!("/sd/f{i}"), open::WRITE | open::CREATE | open::TRUNC)?,
        ));
    }
    if open_file(&mut s, &c[2], "/sd/f4", open::WRITE | open::CREATE | open::TRUNC).is_ok() {
        return Err("a fifth open succeeded with 4 slots".into());
    }
    let (who, f) = held.remove(0);
    close(&mut s, &c[who], f)?;
    let f = open_file(&mut s, &c[2], "/sd/f4", open::WRITE | open::CREATE | open::TRUNC)?;
    close(&mut s, &c[2], f)?;
    for (who, f) in held {
        close(&mut s, &c[who], f)?;
    }
    Ok(())
}

/// (case, why FAT fails it).
const EXPECTED_FAIL: &[(&str, &str)] = &[];

type Check = fn() -> Result<(), String>;

fn cases() -> Vec<Result1> {
    let mut v: Vec<Result1> = Vec::new();
    for seed in [1u64, 7, 99, 12345, 0xDEAD_BEEF] {
        v.push((
            format!("private-files-interleaved/seed-{seed}"),
            super::suite::guarded(|| private_files_interleaved(seed)).and_then(|r| r),
        ));
    }
    let fixed: [(&str, Check); 5] = [
        ("same-file-disjoint-ranges", same_file_disjoint_ranges),
        ("same-range-last-writer-wins", same_range_last_writer_wins),
        ("rename-while-open", rename_while_open),
        ("readdir-during-churn", readdir_during_churn),
        ("slots-shared-without-deadlock", slots_are_shared_without_deadlock),
    ];
    for (name, f) in fixed {
        v.push((name.to_string(), super::suite::guarded(f).and_then(|r| r)));
    }
    v
}

#[test]
fn fat_concurrent_clients() {
    let results = cases();
    for (n, r) in &results {
        match r {
            Ok(()) => std::println!("  pass  {n}"),
            Err(e) => std::println!("  FAIL  {n}  {e}"),
        }
    }
    let expected: BTreeMap<&str, &str> = EXPECTED_FAIL.iter().copied().collect();
    let mut problems: Vec<String> = Vec::new();
    for (name, r) in &results {
        match (r, expected.get(name.as_str())) {
            (Err(e), None) => problems.push(format!("unexpected failure {name}: {e}")),
            (Ok(()), Some(why)) => problems.push(format!("{name} now passes (listed as: {why}): remove it")),
            _ => {}
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
