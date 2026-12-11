//! The storage jobs' kernel side (#836): the slot fs asks for (`lichen_kcore::ingress`, through the block service), the
//! PSRAM staging memory of an upload, and the dev console's `fs` words (`lichen_kcore::fscmd`), the first data source.
//! A `sys-dev` image only (check.sh keeps its symbols and texts out of every other image): these words format the card
//! without the key hold a release will ask for.
//!
//! Replies, one line each: `fs <verb> ok <report>` or `fs <verb> err errno=<n> <report>` once fs is done; at once for a
//! refused word, `fs err reason=<r>`; for an upload, `fs put ready len=<n>`, `fs data ok off=<n>` and
//! `fs commit ok len=<n>`.
//!
//! Cold code (KCOLD, kernel/build.rs): a person or the bench typing, never a fast path. Core 0 only.
use crate::global::Global;
use crate::kreplyln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::svc::blk::Job;
use lichen_abi::svc::fs::Volume;
use lichen_kcore::fscmd::{self, FsCmd};
use lichen_kcore::ingress::{Ingress, Refusal};
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};

/// The staging block: the most one upload holds (an app's ELF is below `svc::FILE_MAX`).
const STAGE_LEN: usize = 512 * 1024;

static QUEUE: Global<Ingress> = Global::new(Ingress::new());
/// The staging block's kernel address once allocated (kept for the boot), 0 before.
static STAGE: Global<usize> = Global::new(0);

fn queue() -> &'static mut Ingress {
    // SAFETY: core 0's console and block service calls only, one at a time; no reference is kept across them.
    unsafe { QUEUE.get() }
}

/// The staging block, empty before the first upload.
fn staging() -> &'static mut [u8] {
    // SAFETY: as `queue`.
    let at = unsafe { *STAGE.get() };
    if at == 0 {
        return &mut [];
    }
    // SAFETY: a live kernel PSRAM block of STAGE_LEN bytes, never freed; core 0 alone uses it, and the console writes
    // it only while an upload is open, when the block service hands none of it out (`Ingress::read`).
    unsafe { core::slice::from_raw_parts_mut(at as *mut u8, STAGE_LEN) }
}

/// Allocate the staging block if there is none: false while the heap's pages wait for the scrub.
fn stage_ready() -> bool {
    if !staging().is_empty() {
        return true;
    }
    match crate::psram::alloc_kernel(Kind::Data, STAGE_LEN, Purpose::KernelData, Life::Service) {
        Ok((_, b)) => {
            // SAFETY: as `queue`.
            unsafe { *STAGE.get() = CACHED_BASE + b.off };
            true
        }
        Err(_) => false,
    }
}

/// The block service's view (`blksvc::Host::jobs`).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn slot() -> (&'static mut Ingress, &'static [u8]) {
    (queue(), staging())
}

const fn verb(job: Job) -> &'static str {
    match job {
        Job::Check => "check",
        Job::Format => "format",
        Job::Put => "put",
        Job::Sum => "sum",
        Job::None => "none",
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
        FsCmd::Data { bytes, len } => {
            let off = q.push(staging(), &bytes[..len]).map_err(refused)?;
            kreplyln!("fs data ok off={off}");
            Ok(())
        }
        FsCmd::Commit(digest) => {
            let hash = |d: &[u8]| lichen_kcore::sha::sha256_parts(&[d]);
            let len = q.commit(staging(), &digest, hash).map_err(refused)?;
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
