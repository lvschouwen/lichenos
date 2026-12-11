//! The storage jobs' kernel side (#836, #634): the slot fs asks for (`lichen_kcore::ingress`, through the block
//! service) and the PSRAM staging memory of both directions: an upload on its way to the card (the dev console's,
//! `jobcmd`), or an app image on its way from it (`sdapps`).
//!
//! Cold code (KCOLD, kernel/build.rs). Core 0 only.
use crate::global::Global;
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

/// The staging block, empty before its first use.
pub(crate) fn staging() -> &'static mut [u8] {
    // SAFETY: as `queue`.
    let at = unsafe { *STAGE.get() };
    if at == 0 {
        return &mut [];
    }
    // SAFETY: a live kernel PSRAM block of STAGE_LEN bytes, never freed; core 0 alone uses it, and the queue's phase
    // says who writes it: the console while an upload is open, the block service while a load is taken, never both.
    unsafe { core::slice::from_raw_parts_mut(at as *mut u8, STAGE_LEN) }
}

/// Allocate the staging block if there is none: false while the heap's pages wait for the scrub.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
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

/// The block service's view (`blksvc::Host::jobs`).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn slot() -> (&'static mut Ingress, &'static mut [u8]) {
    (queue(), staging())
}

/// fs finished `job`. A load that worked is picked up by the serve pass (`sdapps`); one that did not answers its launch.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn report(job: Job, status: i32, _text: &str) {
    match job {
        Job::Load if status != 0 => super::plaunch::load_refused(status as isize),
        Job::Load => {}
        // #734: a C6 install's window from the card; one that worked is held (`Ingress::window`)
        #[cfg(feature = "c6-mgr")]
        Job::Window if status != 0 => crate::c6::window_failed(status),
        #[cfg(feature = "c6-mgr")]
        Job::Window => {}
        // every other job is the dev console's; an image without it files none
        _ => {
            #[cfg(feature = "sys-dev")]
            super::jobcmd::report(job, status, _text);
        }
    }
}

/// The fs life that had taken `job` ended.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn lost(job: Job) {
    if job == Job::Load {
        super::plaunch::load_refused(lichen_abi::err::EIO);
    } else if cfg!(feature = "c6-mgr") && job == Job::Window {
        #[cfg(feature = "c6-mgr")]
        crate::c6::window_failed(lichen_abi::err::EIO as i32);
    } else {
        #[cfg(feature = "sys-dev")]
        super::jobcmd::lost(job);
    }
}
