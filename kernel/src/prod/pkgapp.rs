//! The dev console's app words (#640), `pkg app info|remove|forget`: an installed app's record, and its removal
//! (the job is `appremove`'s, #892). A
//! `dev-pkgapp` build only (#944): rarely used, and no dev image with a card has the KCOLD for it.
//!
//! Replies, one line each: `pkg app info id=<id> ...`, `pkg app remove|forget ok id=<id>`, or `... err reason=<r>`.
//!
//! Cold code (KCOLD, kernel/build.rs): a person typing. Core 0 only.
use super::jobs::{queue, stage_ready, Why};
use crate::global::Global;
use crate::kreplyln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::apprec::{self, AppRecord};
use lichen_abi::svc::blk::Job;
use lichen_abi::{err, Errno};
use lichen_kcore::appinstall;
use lichen_kcore::pkgcmd::PkgCmd;
use lichen_kcore::rmjob::Kind;

/// The app the words are about: `pkg app info` waits for its record, and a removal's end is told under its verb.
struct Asked {
    forget: bool,
    id: [u8; lichen_abi::svc::blk::APP_MAX],
    id_len: u8,
}

static ASKED: Global<Asked> = Global::new(Asked { forget: false, id: [0; lichen_abi::svc::blk::APP_MAX], id_len: 0 });

/// The record `pkg app info` asked for has arrived (`status` 0) or failed.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn record_arrived(status: i32) {
    info_reply(status, status as isize == lichen_abi::err::ENOENT);
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn info_reply(status: i32, missing: bool) {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let w = unsafe { ASKED.get() };
    let id = core::str::from_utf8(&w.id[..w.id_len as usize]).unwrap_or("");
    if status != 0 && !missing {
        return kreplyln!("pkg app info err reason=rec_read");
    }
    match super::jobs::record().map(AppRecord::decode) {
        None => kreplyln!("pkg app info id={id} record=none"),
        Some(Err(_)) => kreplyln!("pkg app info id={id} record=bad"),
        Some(Ok(r)) => kreplyln!(
            "pkg app info id={id} phase={} version={} floor={} title={} elf_len={} caps={:#x} services={:#x} heap={} \
             heap_block={} shm={} handles={} cpu_permille={}",
            match r.phase {
                apprec::Phase::Installed => "installed",
                apprec::Phase::Installing => "installing",
                apprec::Phase::Removed => "removed",
            },
            r.version,
            r.floor,
            r.title,
            r.elf_len,
            r.grants.caps,
            r.grants.services,
            r.grants.limits.heap_max,
            r.grants.heap_block,
            r.grants.limits.shm_max,
            r.grants.limits.handles,
            r.grants.limits.cpu_permille
        ),
    }
    // the ELF's own length and CRC (`fs sum ok len=.. crc=..`, or `err` when it is gone: a dangling record)
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    if let Some(n) = appinstall::elf_path(id, &mut dest) {
        let _ = queue().request(Job::Sum, 0, core::str::from_utf8(&dest[..n]).unwrap_or(""));
    }
}

/// A removal or forget from here ended, with `e` (0: it worked).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn ended(id: &str, e: Errno) {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let forget = unsafe { ASKED.get() }.forget;
    let verb = if forget { "forget" } else { "remove" };
    match (e, forget) {
        (0, _) => kreplyln!("pkg app {verb} ok id={id}"),
        (err::EINVAL, true) => kreplyln!("pkg app forget err reason=not_removed id={id}"),
        _ => kreplyln!("pkg app {verb} err errno={e} id={id}"),
    }
}

/// `pkg app info|remove|forget <id>`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(super) fn word(cmd: PkgCmd<'_>) {
    if super::blk::FS_PID.load(Acquire) == 0 || !stage_ready() {
        return kreplyln!("pkg app err reason=nofs");
    }
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let asked = unsafe { ASKED.get() };
    match cmd {
        PkgCmd::AppInfo(id) => {
            if let Err(e) = super::jobs::read_record(id, Why::Info) {
                return kreplyln!("pkg app info err reason={}", e.name());
            }
            asked.id[..id.len()].copy_from_slice(id.as_bytes());
            asked.id_len = id.len() as u8;
        }
        PkgCmd::AppRemove(id) | PkgCmd::AppForget(id) => {
            let forget = matches!(cmd, PkgCmd::AppForget(_));
            match super::appremove::begin(if forget { Kind::Forget } else { Kind::Remove }, id) {
                Ok(()) => asked.forget = forget,
                Err(err::EBUSY) => kreplyln!("pkg app err reason=running id={id}"),
                Err(e) => kreplyln!("pkg app err errno={e} id={id}"),
            }
        }
        _ => {}
    }
}
