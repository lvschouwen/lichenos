use super::*;
use crate::abi::apprec::{AppRecord, Grants, Phase};
use crate::abi::manifest::{cap, Limits};
use crate::abi::msg;
use crate::abi::svc::fs::{DirEntry, Reply as FsReply, Request as FsReq, Stat};
use crate::abi::svc::id;
use crate::abi::svc::proc::{EndReason, Reply as PReply, Request as PReq};
use crate::client::testutil::{error, reply};
use crate::mock::MockOs;
use core::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

type Files = Rc<RefCell<BTreeMap<String, Vec<u8>>>>;

fn fs_server(os: &MockOs, files: Files) {
    let mut handles: Vec<(String, usize)> = Vec::new();
    os.serve(id::FS, move |_, bytes| {
        let (h, req) = msg::decode::<FsReq>(bytes).unwrap();
        let mut fs = files.borrow_mut();
        match req.unwrap() {
            FsReq::Stat { path } => match fs.get(path) {
                Some(d) => {
                    reply(&h, &FsReply::Stat(Stat { kind: FileKind::File, size: d.len() as u64, mtime: 0 }), None)
                }
                None => error(&h, crate::abi::err::ENOENT),
            },
            FsReq::Open { path, flags } if flags & open::DIR != 0 => {
                handles.push((path.to_string(), 0));
                reply(&h, &FsReply::Opened { file: handles.len() as u32 }, None)
            }
            FsReq::Open { path, .. } if fs.contains_key(path) => {
                handles.push((path.to_string(), 0));
                reply(&h, &FsReply::Opened { file: handles.len() as u32 }, None)
            }
            FsReq::Open { .. } => error(&h, crate::abi::err::ENOENT),
            FsReq::Read { file, len } => {
                let (p, pos) = &mut handles[file as usize - 1];
                let d = &fs[p.as_str()];
                let end = (*pos + len as usize).min(d.len());
                let chunk = &d[*pos..end];
                *pos = end;
                reply(&h, &FsReply::Data { data: chunk }, None)
            }
            FsReq::ReadDir { dir } => {
                // directories are the distinct `/apps/<id>` prefixes, in order
                let mut ids: Vec<&str> =
                    fs.keys().filter_map(|k| k.strip_prefix("/apps/")?.split('/').next()).collect();
                ids.dedup();
                let (_, pos) = &mut handles[dir as usize - 1];
                let e = ids.get(*pos).map(|n| DirEntry { name: n, kind: FileKind::Dir, size: 0, truncated: false });
                *pos += 1;
                reply(&h, &FsReply::Entry(e), None)
            }
            FsReq::Remove { path } => match fs.remove(path) {
                Some(_) => reply(&h, &FsReply::Removed, None),
                None => error(&h, crate::abi::err::ENOENT),
            },
            FsReq::Close { .. } => reply(&h, &FsReply::Closed, None),
            _ => error(&h, crate::abi::err::ENOSYS),
        }
    });
}

fn proc_server(os: &MockOs) {
    os.serve(id::PROC, |_, bytes| {
        let (h, req) = msg::decode::<PReq>(bytes).unwrap();
        match req.unwrap() {
            PReq::Spawn { .. } => reply(&h, &PReply::Spawned { pid: 5 }, None),
            PReq::Kill { .. } => reply(&h, &PReply::KillSent, None),
            PReq::Wait { .. } => reply(&h, &PReply::Killed { reason: EndReason::Killed }, None),
            PReq::State { .. } => error(&h, crate::abi::err::ENOSYS),
        }
    });
}

fn record(phase: Phase, version: &str, elf_len: u32) -> Vec<u8> {
    let r = AppRecord {
        phase,
        publisher: [1; 8],
        elf_len,
        elf_sha256: [2; 32],
        grants: Grants {
            caps: cap::NET,
            services: 0,
            limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
            heap_block: 0,
        },
        floor: version,
        version,
        title: "Tetris",
    };
    let mut b = [0u8; MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    b[..n].to_vec()
}

fn card() -> Files {
    let mut m = BTreeMap::new();
    m.insert("/apps/tetris/app.elf".to_string(), vec![0u8; 100]);
    m.insert("/apps/tetris/app.rec".to_string(), record(Phase::Installed, "1.2", 100));
    // a cut update: the record says Installing
    m.insert("/apps/torn/app.elf".to_string(), vec![0u8; 50]);
    m.insert("/apps/torn/app.rec".to_string(), record(Phase::Installing, "2.0", 60));
    // placed by hand
    m.insert("/apps/hand/app.elf".to_string(), vec![0u8; 10]);
    // a cut remove
    m.insert("/apps/dangling/app.rec".to_string(), record(Phase::Installed, "1.0", 9));
    Rc::new(RefCell::new(m))
}

#[test]
fn list_reports_each_apps_health_and_grants() {
    let os = MockOs::new();
    let files = card();
    fs_server(&os, files);
    let mut fs = Fs::connect(&os).unwrap();
    let mut out = [AppInfo::default(); 8];
    let n = list(&mut fs, &mut out).unwrap();
    let got: Vec<(&str, Health)> = out[..n].iter().map(|a| (a.id(), a.health)).collect();
    assert_eq!(
        got,
        [
            ("dangling", Health::Dangling),
            ("hand", Health::Unregistered),
            ("tetris", Health::Ready),
            ("torn", Health::Torn),
        ]
    );
    let t = out[2].record().unwrap();
    assert_eq!((t.title, t.version, t.grants.caps), ("Tetris", "1.2", cap::NET));
    assert!(out[1].record().is_none());
    // a short list is cut, not an error
    assert_eq!(list(&mut fs, &mut out[..2]).unwrap(), 2);
}

#[test]
fn launch_only_what_is_whole() {
    let os = MockOs::new();
    fs_server(&os, card());
    proc_server(&os);
    let (mut fs, mut p) = (Fs::connect(&os).unwrap(), Proc::connect(&os).unwrap());
    assert_eq!(launch(&mut fs, &mut p, "tetris"), Ok(5));
    assert_eq!(launch(&mut fs, &mut p, "hand"), Ok(5));
    assert_eq!(launch(&mut fs, &mut p, "torn"), Err(Error::BUSY));
    assert_eq!(launch(&mut fs, &mut p, "dangling"), Err(Error::BUSY));
    assert_eq!(launch(&mut fs, &mut p, "nothing"), Err(Error::NOENT));
    assert_eq!(terminate(&mut p, 5), Ok(Status::Killed(EndReason::Killed)));
}

#[test]
fn remove_deletes_both_files_and_not_a_running_app() {
    let os = MockOs::new();
    let files = card();
    fs_server(&os, files.clone());
    let mut fs = Fs::connect(&os).unwrap();
    assert_eq!(remove(&mut fs, "tetris", true), Err(Error::BUSY));
    assert!(files.borrow().contains_key("/apps/tetris/app.elf"));
    assert_eq!(remove(&mut fs, "tetris", false), Ok(()));
    assert!(!files.borrow().keys().any(|k| k.starts_with("/apps/tetris/")));
    // a cut remove is finished by removing again
    assert_eq!(remove(&mut fs, "dangling", false), Ok(()));
    assert_eq!(info(&mut fs, "dangling").unwrap_err(), Error::NOENT);
    assert_eq!(remove(&mut fs, "a/b", false), Err(Error::INVAL));
}
