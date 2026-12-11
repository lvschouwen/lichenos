//! The dev console's storage words (#836, `lichen_kcore::fscmd`), the first data source of the storage jobs (`jobs`).
//! A `sys-dev` image only (check.sh keeps its symbols and texts out of every other image): these words format and
//! damage the card without the key hold a release will ask for.
//!
//! Replies, one line each: `fs <verb> ok <report>` or `fs <verb> err errno=<n> <report>` once fs is done; at once for a
//! refused word, `fs err reason=<r>`; for an upload, `fs put ready len=<n>`, `fs data ok off=<n>` and
//! `fs commit ok len=<n>`.
//!
//! Cold code (KCOLD, kernel/build.rs): a person or the bench typing, never a fast path. Core 0 only.
use super::jobs::{queue, stage_ready, staging, STAGE_LEN};
use crate::global::Global;
use crate::kreplyln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::svc::blk::Job;
use lichen_abi::svc::fs::Volume;
use lichen_kcore::apppkg::{self, TrustStore};
use lichen_kcore::fscmd::{self, FsCmd};
use lichen_kcore::ingress::{Ingress, Refusal};
use lichen_kcore::pkgcmd::{self, PkgCmd};

const fn verb(job: Job) -> &'static str {
    match job {
        Job::Check => "check",
        Job::Format => "format",
        Job::Put => "put",
        Job::Append => "append",
        Job::Sum => "sum",
        Job::Remove => "rm",
        Job::Window => "window",
        Job::Load | Job::None => "none",
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn report(job: Job, status: i32, text: &str) {
    // `text` is fs's: kept to printable ASCII so that it cannot forge a line of its own
    let clean = text.bytes().all(|b| (0x20..=0x7e).contains(&b));
    let text = if clean { text } else { "report refused" };
    match status {
        0 => kreplyln!("fs {} ok {text}", verb(job)),
        e => kreplyln!("fs {} err errno={e} {text}", verb(job)),
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn lost(job: Job) {
    kreplyln!("fs {} err reason=lost", verb(job));
}

const fn state_name(v: Volume) -> &'static str {
    match v {
        Volume::Blank => "blank",
        Volume::Foreign => "foreign",
        Volume::Corrupt => "corrupt",
        Volume::Ok | Volume::Failed => "?",
    }
}

/// The publishers this boot trusts for app packages (#640): in memory, filled by `pkg add`. Never firmware keys.
static PUBLISHERS: Global<TrustStore> = Global::new(TrustStore::new());

/// A signed package uploaded as `/apps/<id>/app.pkg` (#640): signed by a trusted publisher and named `<id>`, else it is
/// dropped before anything reaches the card. What is written is its ELF at `/apps/<id>/app.elf`, which the launch's own
/// admission then checks (`validate`).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn verify_package(q: &mut Ingress, len: u32) -> Result<u32, &'static str> {
    let Some(id) = fscmd::app_package(q.path()) else { return Ok(len) };
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let Some(n) = lichen_kcore::fscmd::elf_path(id, &mut dest) else {
        q.abort();
        return Err("pkg_path");
    };
    let staged = &mut staging()[..len as usize];
    // SAFETY: core 0 only (the console words); no other reference to the store is live.
    let store = unsafe { PUBLISHERS.get() };
    let span = match apppkg::install_span(staged, id, store, lichen_abi::ABI_VERSION) {
        Ok(s) => s,
        Err(e) => {
            q.abort();
            return Err(e.name());
        }
    };
    staged.copy_within(span.elf_offset..span.elf_offset + span.elf_len, 0);
    let path = core::str::from_utf8(&dest[..n]).map_err(|_| "pkg_path")?;
    q.retarget(path, span.elf_len as u32).map_err(|_| "pkg_order")?;
    Ok(span.elf_len as u32)
}

/// Source, staging, validation, install (#640): an app image is checked as the launch will check it before it may
/// replace the installed one. A bad one is dropped and the old app stays.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn validate(q: &mut Ingress, len: u32) -> Result<(), &'static str> {
    let len = verify_package(q, len)?;
    let Some(id) = fscmd::app_image(q.path()) else { return Ok(()) };
    let ok = lichen_kcore::procman::sd_name_ok(id) && super::svc::load_card(&staging()[..len as usize], id).is_ok();
    if !ok {
        q.abort();
        return Err("image");
    }
    Ok(())
}

/// One `pkg ...` line of the dev console (#640): the publisher trust store.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
#[inline(never)]
pub(crate) fn pkg_word(line: &str) {
    // SAFETY: core 0 only (the console words); no other reference to the store is live.
    let store = unsafe { PUBLISHERS.get() };
    match pkgcmd::parse(line) {
        Err(reason) => kreplyln!("pkg err reason={reason}"),
        Ok(PkgCmd::List) => {
            kreplyln!("pkg publishers={}", store.count());
            for k in store.keys() {
                let id = apppkg::publisher_id(k);
                kreplyln!(
                    "pkg publisher={:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    id[0],
                    id[1],
                    id[2],
                    id[3],
                    id[4],
                    id[5],
                    id[6],
                    id[7]
                );
            }
        }
        Ok(PkgCmd::Add(key)) => match store.add(lichen_kcore::sigdomain::PublisherKey(key)) {
            Ok(()) => kreplyln!("pkg add ok publishers={}", store.count()),
            Err(apppkg::StoreError::Full) => kreplyln!("pkg add err reason=full"),
            Err(apppkg::StoreError::Duplicate) => kreplyln!("pkg add err reason=duplicate"),
            Err(_) => kreplyln!("pkg add err reason=bad_key"),
        },
        Ok(PkgCmd::Remove(id)) => {
            if store.remove(&id) {
                kreplyln!("pkg remove ok publishers={}", store.count());
            } else {
                kreplyln!("pkg remove err reason=unknown");
            }
        }
        Ok(PkgCmd::Clear) => {
            *store = TrustStore::new();
            kreplyln!("pkg clear ok");
        }
    }
}

/// One `fs ...` line of the dev console.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
#[inline(never)]
pub(crate) fn command(line: &str) {
    if let Err(reason) = run(line) {
        kreplyln!("fs err reason={reason}");
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn run(line: &str) -> Result<(), &'static str> {
    let cmd = fscmd::parse(line)?;
    let q = queue();
    // a new job needs a running fs to take it
    let starts = !matches!(cmd, FsCmd::Data { .. } | FsCmd::Commit(_) | FsCmd::Abort | FsCmd::Wipe(_));
    if starts && super::blk::FS_PID.load(Acquire) == 0 {
        return Err("nofs");
    }
    let refused = Refusal::name;
    match cmd {
        FsCmd::Check { deep } => q.request(Job::Check, u32::from(deep), "").map_err(refused),
        FsCmd::Format(state) => q.request(Job::Format, state as u32, "").map_err(refused),
        FsCmd::Sum(path) => q.request(Job::Sum, 0, path).map_err(refused),
        FsCmd::Remove(path) => q.request(Job::Remove, 0, path).map_err(refused),
        // the kernel writes it itself: fs sees the damage at its next boot or probe
        FsCmd::Wipe(state) => {
            match super::blkdrv::svc().wipe(state) {
                Ok(()) => kreplyln!("fs wipe ok state={}", state_name(state)),
                Err(e) => kreplyln!("fs wipe err errno={e}"),
            }
            Ok(())
        }
        FsCmd::Put { len, path } => {
            if !stage_ready() {
                return Err("notready");
            }
            q.begin_put(len, STAGE_LEN, path).map_err(refused)?;
            kreplyln!("fs put ready len={len}");
            Ok(())
        }
        FsCmd::Append { len, path } => {
            if !stage_ready() {
                return Err("notready");
            }
            // an app image is installed whole (`put`, checked first), never in pieces
            if fscmd::app_image(path).is_some() {
                return Err("app_append");
            }
            q.begin_append(len, STAGE_LEN, path).map_err(refused)?;
            kreplyln!("fs append ready len={len}");
            Ok(())
        }
        FsCmd::Data { bytes, len, at } => {
            let off = match at {
                Some(at) => q.push_at(staging(), at, &bytes[..len]),
                None => q.push(staging(), &bytes[..len]),
            }
            .map_err(refused)?;
            kreplyln!("fs data ok off={off}");
            Ok(())
        }
        FsCmd::Commit(digest) => {
            let hash = |d: &[u8]| lichen_kcore::sha::sha256_parts(&[d]);
            let len = q.commit(staging(), &digest, hash).map_err(refused)?;
            validate(q, len)?;
            // the data is the job's now: `fs put ok|err` follows when fs has written it
            kreplyln!("fs commit ok len={len}");
            Ok(())
        }
        FsCmd::Abort => {
            if !q.abort() {
                return Err("busy");
            }
            kreplyln!("fs abort ok");
            Ok(())
        }
    }
}
