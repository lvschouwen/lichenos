//! The P4 slot update (#640, first increment): a kernel slot image into the P4 slot the stage did not boot, its C6
//! pair installed (#734), then TRIAL. Transport independent below the console words: the image comes in windows from
//! the card or a USB upload (`prod::jobs`' window slot), the writer is `lichen_kcore::p4up`, and the decision when the
//! other slot may be written is boot-core's `slotwrite`.
//!
//! Order (agreed with #734): the inactive P4 slot written and verified -> the C6 install for that slot (it verifies
//! the P4 image again and reads its C6 manifest; the slot cannot change meanwhile, the flash driver disarms it after
//! the write) -> TRIAL for the P4 slot only on that install's Ok. GOOD and rollback are the boot path's, as for any
//! trial: the stage's attempts, the 10 s confirm behind the service window and the C6 gate.
//!
//! All of it is cold code (`cold`) behind one entry; images with the C6 manager and the dev words only (the words
//! start it; prod has no caller yet).
mod cold;

pub(crate) use cold::word;

// The one cold entry: resident trampoline, everything behind it in KCOLD.
crate::kcold_fn!(16, __kcold_entry_16, p4up_cold() -> () { cold::poll() });

/// One serve pass of the update: at most a few bounded flash steps. Nothing before the cold code is installed.
#[inline(never)]
pub fn poll() {
    let _ = p4up_cold();
}
