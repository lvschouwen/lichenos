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
        let req = req.unwrap();
        // the real service's rule (fs/src/server.rs `volume_path`): every path an app sends starts at the `/sd` mount
        let outside = |p: &str| !p.starts_with("/sd/") && p != "/sd";
        let off = match &req {
            FsReq::Stat { path } | FsReq::Open { path, .. } | FsReq::Remove { path } => outside(path),
            FsReq::Rename { from, to } => outside(from) || outside(to),
            _ => false,
        };
        if off {
            return error(&h, crate::abi::err::ENOENT);
        }
        match req {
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
            FsReq::Open { path, flags } if fs.contains_key(path) || flags & open::CREATE != 0 => {
                if flags & open::TRUNC != 0 || !fs.contains_key(path) {
                    fs.insert(path.to_string(), Vec::new());
                }
                handles.push((path.to_string(), 0));
                reply(&h, &FsReply::Opened { file: handles.len() as u32 }, None)
            }
            FsReq::Write { file, data } => {
                let (p, _) = &handles[file as usize - 1];
                fs.get_mut(p.as_str()).unwrap().extend_from_slice(data);
                reply(&h, &FsReply::Written { len: data.len() as u16 }, None)
            }
            FsReq::StatFs { .. } => reply(
                &h,
                &FsReply::StatFs(crate::abi::svc::fs::FsStat { block_size: 512, blocks: 1000, free: 1000 }),
                None,
            ),
            FsReq::Sync => reply(&h, &FsReply::Synced, None),
            FsReq::Rename { from, to } => match fs.remove(from) {
                Some(d) => {
                    fs.insert(to.to_string(), d);
                    reply(&h, &FsReply::Renamed, None)
                }
                None => error(&h, crate::abi::err::ENOENT),
            },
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
                    fs.keys().filter_map(|k| k.strip_prefix("/sd/apps/")?.split('/').next()).collect();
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
    m.insert("/sd/apps/tetris/app.elf".to_string(), vec![0u8; 100]);
    m.insert("/sd/apps/tetris/app.rec".to_string(), record(Phase::Installed, "1.2", 100));
    // a cut update: the record says Installing
    m.insert("/sd/apps/torn/app.elf".to_string(), vec![0u8; 50]);
    m.insert("/sd/apps/torn/app.rec".to_string(), record(Phase::Installing, "2.0", 60));
    // placed by hand
    m.insert("/sd/apps/hand/app.elf".to_string(), vec![0u8; 10]);
    // a cut remove
    m.insert("/sd/apps/dangling/app.rec".to_string(), record(Phase::Installed, "1.0", 9));
    // L2: a record that does not decode, and one too long to be one, each with an ELF
    m.insert("/sd/apps/corrupt/app.elf".to_string(), vec![0u8; 10]);
    m.insert("/sd/apps/corrupt/app.rec".to_string(), vec![0xAB; 40]);
    m.insert("/sd/apps/huge/app.elf".to_string(), vec![0u8; 10]);
    m.insert("/sd/apps/huge/app.rec".to_string(), vec![0xAB; MAX_LEN + 50]);
    // M2: a removed app: the tombstone, no ELF
    m.insert("/sd/apps/gone/app.rec".to_string(), record(Phase::Removed, "2.0", 9));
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
    // a tombstone ("gone") is not an app; a corrupt or oversize record is listed as unstartable (L2)
    assert_eq!(
        got,
        [
            ("corrupt", Health::BadRecord),
            ("dangling", Health::Dangling),
            ("hand", Health::Unregistered),
            ("huge", Health::BadRecord),
            ("tetris", Health::Ready),
            ("torn", Health::Torn),
        ]
    );
    let t = out[4].record().unwrap();
    assert_eq!((t.title, t.version, t.grants.caps), ("Tetris", "1.2", cap::NET));
    assert!(out[2].record().is_none());
    assert!(out[0].record().is_none() && out[3].record().is_none());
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
    // L2: the kernel refuses these, so the client does not offer them
    for id in ["corrupt", "huge", "gone"] {
        assert_eq!(launch(&mut fs, &mut p, id), Err(Error::BUSY), "{id}");
    }
    assert_eq!(launch(&mut fs, &mut p, "nothing"), Err(Error::NOENT));
    assert_eq!(terminate(&mut p, 5), Ok(Status::Killed(EndReason::Killed)));
}

#[test]
fn remove_leaves_a_tombstone_that_keeps_the_floor_and_not_a_running_app() {
    let os = MockOs::new();
    let files = card();
    fs_server(&os, files.clone());
    let mut fs = Fs::connect(&os).unwrap();
    assert_eq!(remove(&mut fs, "tetris", true), Err(Error::BUSY));
    assert!(files.borrow().contains_key("/sd/apps/tetris/app.elf"));
    assert_eq!(remove(&mut fs, "tetris", false), Ok(()));
    // M2: the ELF is gone, the record stays as a tombstone with the floor
    assert!(!files.borrow().contains_key("/sd/apps/tetris/app.elf"));
    let i = info(&mut fs, "tetris").unwrap();
    assert_eq!(i.health, Health::Removed);
    let r = i.record().unwrap();
    assert_eq!((r.phase, r.floor, r.version), (Phase::Removed, "1.2", "1.2"));
    assert_eq!(list(&mut fs, &mut [AppInfo::default(); 1]).map(|_| ()), Ok(()));
    // removing again, or finishing a cut remove, changes nothing more
    assert_eq!(remove(&mut fs, "tetris", false), Ok(()));
    assert_eq!(remove(&mut fs, "dangling", false), Ok(()));
    assert_eq!(info(&mut fs, "dangling").unwrap().health, Health::Removed);
    // an app placed by hand has no floor to keep: its ELF goes and nothing is left
    assert_eq!(remove(&mut fs, "hand", false), Ok(()));
    assert_eq!(info(&mut fs, "hand").unwrap_err(), Error::NOENT);
    // a record that does not decode is refused, the dev console's `forget` clears it
    assert_eq!(remove(&mut fs, "corrupt", false), Err(Error::INVAL));
    assert!(files.borrow().contains_key("/sd/apps/corrupt/app.elf"));
    assert_eq!(remove(&mut fs, "a/b", false), Err(Error::INVAL));
}
