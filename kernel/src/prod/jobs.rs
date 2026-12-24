//! The storage jobs' kernel side (#836, #634): the slot fs asks for (`lichen_kcore::ingress`, through the block
//! service) and the PSRAM staging memory of both directions: an upload on its way to the card (the dev console's,
//! `jobcmd`), or an app image on its way from it (`sdapps`).
//!
//! Cold code (KCOLD, kernel/build.rs). Core 0 only.
use crate::global::Global;
use lichen_abi::apprec;
use lichen_abi::svc::blk::Job;
use lichen_kcore::ingress::Ingress;
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};

/// The staging block: the most one upload or one app image holds (an app's ELF is below `svc::FILE_MAX`).
pub(crate) const STAGE_LEN: usize = 512 * 1024;

static QUEUE: Global<Ingress> = Global::new(Ingress::new());
/// The staging block's kernel address once allocated (kept for the boot), 0 before.
static STAGE: Global<usize> = Global::new(0);

pub(crate) fn queue() -> &'static mut Ingress {
    // SAFETY: core 0's console, serve pass and block service calls only, one at a time; none keeps it across another.
    unsafe { QUEUE.get() }
}

/// The staging block to read, empty before its first use. Nothing writes through this: a write goes through the
/// queue, which only hands the memory out to the phase that owns it (`slot`, `Ingress::stage`; #911).
pub(crate) fn staging() -> &'static [u8] {
    block().map_or(&[], |b| &*b)
}

fn block() -> Option<&'static mut [u8]> {
    // SAFETY: as `queue`.
    let at = unsafe { *STAGE.get() };
    // SAFETY: a live kernel PSRAM block of STAGE_LEN bytes, never freed; core 0 alone uses it, and the queue's phase
    // says who writes it: the console while an upload is open, the block service while a load is taken, the kernel's
    // own `Stager` while it lays out a put, never two of them.
    (at != 0).then(|| unsafe { core::slice::from_raw_parts_mut(at as *mut u8, STAGE_LEN) })
}

/// Allocate the staging block if there is none: false while the heap's pages wait for the scrub.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn stage_ready() -> bool {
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

/// The queue with the memory it guards, for the callers that pass both to it (`blksvc::Host::jobs`, the console's
/// pushes, the install's `Stager`): the memory is written only as the queue's phase allows.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn slot() -> (&'static mut Ingress, &'static mut [u8]) {
    (queue(), block().unwrap_or(&mut []))
}

/// Why the kernel reads an app's record file (#640, #864).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// A launch: the record gates the image that is loaded next (`kcore::appinstall::launch_gate`).
    Launch,
    /// An upload for the app begins: the old record is what the install plan is judged against.
    #[cfg(all(feature = "sys-dev", not(feature = "dev-bt")))]
    Install,
    /// `pkg app info`.
    #[cfg(feature = "dev-pkgapp")]
    Info,
    /// A removal (#892): the tombstone is written from this record.
    Remove,
    /// An install's old record (#864): read before the package.
    PkgRecord,
    /// An install's package (#864): read whole into the staging memory, which the install holds until it is judged.
    Pkg,
    /// The updater's signed manifest (#640): read whole into the staging memory, which the update keeps until it has
    /// verified it (`p4up::manifest_arrived`).
    #[cfg(feature = "c6-mgr")]
    Updater,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Idle,
    Waiting(Why),
    Done(Why, i32),
}

/// A record read in flight, and the record it brought (a record is at most `MAX_LEN`; a longer file is kept as an
/// empty one, which no decode accepts).
struct Stash {
    read: Read,
    exists: bool,
    len: u8,
    buf: [u8; apprec::MAX_LEN],
}

static STASH: Global<Stash> = Global::new(Stash { read: Read::Idle, exists: false, len: 0, buf: [0; apprec::MAX_LEN] });

/// Ask fs for `/apps/<id>/app.rec`; the answer comes through `record_done` in a later serve pass.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn read_record(id: &str, why: Why) -> Result<(), lichen_kcore::ingress::Refusal> {
    use lichen_kcore::ingress::Refusal;
    let mut path = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let n = apprec::path(id, apprec::REC_FILE, &mut path).ok_or(Refusal::Path)?;
    let path = core::str::from_utf8(&path[..n]).map_err(|_| Refusal::Path)?;
    read_file(path, why)
}

/// Ask fs for the small file at `path` (read whole into the staging memory); the answer comes through `record_done`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn read_file(path: &str, why: Why) -> Result<(), lichen_kcore::ingress::Refusal> {
    // SAFETY: core 0 only, as `queue`; the reference ends with this call.
    let st = unsafe { STASH.get() };
    // a read that failed frees the slot before its answer is picked up: the next one waits, or it would never come
    if st.read != Read::Idle {
        return Err(lichen_kcore::ingress::Refusal::Busy);
    }
    queue().request_record(path)?;
    (st.read, st.exists, st.len) = (Read::Waiting(why), false, 0);
    Ok(())
}

/// The record read finished (fs said `status`, 0 or a negative errno).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn record_report(status: i32) {
    // SAFETY: as `read_record`.
    let st = unsafe { STASH.get() };
    if let Read::Waiting(why) = st.read {
        st.read = Read::Done(why, status);
    }
}

/// A finished record read, once: why it was asked and fs's status. A record that arrived is now `record()` and the job
/// slot is free again.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn record_done() -> Option<(Why, i32)> {
    // SAFETY: as `read_record`.
    let st = unsafe { STASH.get() };
    let Read::Done(why, status) = st.read else { return None };
    st.read = Read::Idle;
    if why == Why::Pkg {
        return Some((why, status));
    }
    #[cfg(feature = "c6-mgr")]
    if why == Why::Updater {
        // the file stays held in the staging memory until its reader has used it
        return Some((why, status));
    }
    if status == 0 {
        // a record file that read fine exists, whatever the slot says next: never "no record" by accident
        st.exists = true;
        let q = queue();
        if let Some(n) = q.held_record() {
            if let Some(src) = staging().get(..n as usize).filter(|s| s.len() <= st.buf.len()) {
                st.buf[..src.len()].copy_from_slice(src);
                st.len = src.len() as u8;
            }
            q.release();
        }
    }
    Some((why, status))
}

/// The record `record_done` last brought: None when the app has none (no file), `Some(&[])` for one that is too long.
pub(crate) fn record() -> Option<&'static [u8]> {
    // SAFETY: as `read_record`; the slice is only read on core 0 before the next read starts.
    let st = unsafe { STASH.get() };
    st.exists.then(|| &st.buf[..st.len as usize])
}

/// fs finished `job`. A load that worked is picked up by the serve pass (`sdapps`); one that did not answers its launch.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn report(job: Job, status: i32, _text: &str) {
    match job {
        Job::Load if queue().is_record() => record_report(status),
        Job::Load if status != 0 => super::plaunch::load_refused(status as isize),
        Job::Load => {}
        // #734: a C6 install's window from the card; one that worked is held (`Ingress::window`)
        #[cfg(feature = "c6-mgr")]
        Job::Window if status != 0 => crate::c6::window_failed(status),
        #[cfg(feature = "c6-mgr")]
        Job::Window => {}
        // an install's own put (#864)
        _ if super::pkginstall::step_done(job, status) => {}
        _ if super::appremove::step_done(job, status) => {}
        // every other job is the dev console's; an image without it files none
        _ => {
            #[cfg(all(feature = "sys-dev", not(feature = "dev-bt")))]
            super::jobcmd::report(job, status, _text);
        }
    }
}

/// The fs life that had taken `job` ended.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn lost(job: Job) {
    if job == Job::Load && queue().is_record() {
        record_report(lichen_abi::err::EIO as i32);
    } else if super::pkginstall::step_done(job, lichen_abi::err::EIO as i32)
        || super::appremove::step_done(job, lichen_abi::err::EIO as i32)
    {
    } else if job == Job::Load {
        super::plaunch::load_refused(lichen_abi::err::EIO);
    } else if cfg!(feature = "c6-mgr") && job == Job::Window {
        #[cfg(feature = "c6-mgr")]
        crate::c6::window_failed(lichen_abi::err::EIO as i32);
    } else {
        #[cfg(all(feature = "sys-dev", not(feature = "dev-bt")))]
        super::jobcmd::lost(job);
    }
}
