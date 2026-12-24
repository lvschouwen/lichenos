//! The P4 slot update (#640, first increment): a kernel slot image into the P4 slot the stage did not boot, its C6
//! pair installed (#734), then TRIAL. Transport independent below the console words: the image comes in windows from
//! the card or a USB upload (`prod::jobs`' window slot), the writer is `lichen_kcore::p4up`, and the decision when the
//! other slot may be written is boot-core's `slotwrite`.
//!
//! Order (agreed with #734): the inactive P4 slot written and verified -> the C6 bundle copied into that slot's tail
//! (#989) -> the C6 install for that slot from the copy (it verifies the P4 image again and reads its C6 manifest; the
//! slot cannot change meanwhile, the flash driver disarms it after the writes) -> TRIAL for the P4 slot only on that install's Ok. GOOD and rollback are the boot path's, as for any
//! trial: the stage's attempts, the 10 s confirm behind the service window and the C6 gate.
//!
//! All of it is cold code (`cold`) behind one entry; images with the C6 manager. The dev words and the updater app's
//! system ops (`start_sd`, `status`, `abort_install`) start it.
mod cold;

use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// An update is being written (slot, verify or C6 pair), for the status LED (#949): resident, set by the cold poll.
static WRITING: AtomicBool = AtomicBool::new(false);

pub(crate) fn writing() -> bool {
    WRITING.load(Relaxed)
}

/// The version this image is built as, as bytes an update can find in the verified image (#886: the signed version must
/// equal it; `tools/sign_update.py` reads it from the image). `poll` reads it so the linker keeps it.
pub static VERSION_RECORD: [u8; lichen_kcore::updsig::VERSION_RECORD_LEN] =
    lichen_kcore::updsig::version_record(lichen_kcore::updsig::IMAGE_VERSION);

#[cfg(feature = "dev-p4up")]
pub(crate) use cold::word;
pub(crate) use cold::{abort_install, busy, manifest_arrived, start_sd, status};

// The one cold entry: resident trampoline, everything behind it in KCOLD.
crate::kcold_fn!(16, __kcold_entry_16, p4up_cold() -> () { cold::poll() });

/// One serve pass of the update: at most a few bounded flash steps. Nothing before the cold code is installed.
#[inline(never)]
pub fn poll() {
    // SAFETY: a read of one byte of a static; only here so the record stays in the image after gc-sections.
    let _ = unsafe { core::ptr::read_volatile(VERSION_RECORD.as_ptr()) };
    let _ = p4up_cold();
}
