//! The C6 step of an update (#989): the new pair's C6 bundle goes from the source into the tail of the written slot
//! first, where the repair without a card looks (`RepairSource::Slot`, #984), and the C6 is installed from there. The
//! writer is the image's own (`lichen_kcore::p4up`, `Writer::bundle`): the tail's header sector is erased first and
//! programmed last, after the C6's stage and kernel read back as the signed manifest names them.
//!
//! The copy is a help for later, never a condition: when it cannot be made, the C6 install reads the source itself, as
//! it did before there was a copy, and says itself what is wrong with a bundle. Only a source that stopped answering
//! ends the step here, since asking it again would wait as long once more.
use super::{ask, erase_header, let_go, listen, pair_failed, slot_name, Phase, Source, Up};
use crate::c6::{self, InstallSource};
use crate::kreplyln;
use crate::platform::hw::flash;
use crate::prod::jobs::{queue, staging, STAGE_LEN};
use boot_core::{c6img, layout};
use lichen_kcore::p4up::{Expect, Span, Writer, SECTOR};
use lichen_kcore::updsig::Image;

const _: () = assert!(c6img::HEADER_LEN as u32 == SECTOR);

/// The C6 bundle from `src` for the written slot: the C6 install's refusals first, then the copy begins.
pub(super) fn begin(u: &mut Up, src: Source) -> Result<(), &'static str> {
    let Phase::Written { sha8, fw_id } = u.s.phase else { return Err("not_written") };
    let v = u.s.active.ok_or("no_manifest")?;
    c6::install_may_other(v.link_major())?;
    if queue().window_open() {
        return Err("busy");
    }
    // no writer changes the card while the bundle is read (#951); the install takes the card again for its own reads
    if matches!(src, Source::Sd { .. }) && queue().hold_card().is_err() {
        return Err("fs_busy");
    }
    (u.s.phase, u.s.src, u.s.writer) = (Phase::Copying { sha8, fw_id }, Some(src), None);
    listen(u);
    kreplyln!("c6up begin slot={} copy", slot_name(u.s.slot));
    if v.p4_expect().len > layout::SLOT_C6_OFFSET {
        give_up(u, sha8, fw_id, "no_room");
    } else if flash::arm_slot(u.s.slot).is_err() {
        give_up(u, sha8, fw_id, "arm");
    }
    Ok(())
}

/// The bundle's first window: its header says where the signed parts lie, and the writer begins. False while the window
/// is still to come, or when there will be no copy.
pub(super) fn header(u: &mut Up, now: u64) -> bool {
    let Some((0, len)) = queue().window() else {
        if u.s.asked.is_none() {
            ask(u, 0, now);
        }
        return false;
    };
    match writer(u, &staging()[..(len as usize).min(STAGE_LEN)]) {
        Ok(w) => {
            u.s.writer = Some(w);
            true
        }
        Err(e) => {
            super::failed(u, e);
            false
        }
    }
}

fn writer(u: &Up, held: &[u8]) -> Result<Writer, &'static str> {
    let v = u.s.active.ok_or("no_manifest")?;
    let avail = match u.s.src {
        Some(Source::Usb { total }) => total.min(layout::SLOT_C6_LEN),
        _ => layout::SLOT_C6_LEN,
    };
    let b = c6img::parse(held, avail).map_err(|_| "bundle_header")?;
    let (_, stage, kernel) = b.lichen().ok_or("bundle_layout")?;
    let span = |at, i: Image| Span { at, want: Expect { len: i.len, sha256: i.sha256 } };
    let (stage, kernel) = (span(stage.data_offset, v.stage()), span(kernel.data_offset, v.c6()));
    Writer::bundle(b.len, stage, kernel, layout::SLOT_C6_LEN).map_err(|e| e.name())
}

/// The copy is whole: the source has done its part.
pub(super) fn done(u: &mut Up) {
    let Phase::Copying { sha8, fw_id } = u.s.phase else { return };
    let len = u.s.writer.as_ref().map_or(0, |w| w.total());
    kreplyln!("p4up copy slot={} len={len}: read back ok", slot_name(u.s.slot));
    let_go(u);
    u.s.phase = Phase::Ready { sha8, fw_id, kept: true };
}

/// The copy failed: a source that stopped answering ends the C6 step, anything else only the copy.
pub(super) fn failed(u: &mut Up, sha8: [u8; 8], fw_id: u32, why: &'static str) {
    if matches!(why, "sd_timeout" | "upload_timeout") {
        let_go(u);
        pair_failed(u, sha8, fw_id, why);
    } else {
        give_up(u, sha8, fw_id, why);
    }
}

/// The slot gets no copy: its tail must not look like one, and the C6 install reads the source.
fn give_up(u: &mut Up, sha8: [u8; 8], fw_id: u32, why: &'static str) {
    kreplyln!("p4up nocopy reason={why}: slot={} keeps no radio image, the update goes on", slot_name(u.s.slot));
    let_go(u);
    // the header is written last, so there is one here only when its own read-back failed; a sector that cannot be erased
    // now holds nothing that reads as a bundle of this pair either (`c6img::parse`, `c6mgr::matches`). An image that
    // reaches the tail has its own bytes there.
    if why != "no_room" {
        let _ = erase_header(u.s.slot, layout::SLOT_C6_OFFSET);
    }
    u.s.phase = Phase::Ready { sha8, fw_id, kept: false };
}

/// The C6 install, from the copy or from the source, once nothing writes to the card. The signed hashes of the C6's
/// stage and kernel go with it, both checked before its first erase (a mismatch fails the install, so no TRIAL).
pub(super) fn install(u: &mut Up, sha8: [u8; 8], fw_id: u32, kept: bool) {
    let Some(v) = u.s.active else { return pair_failed(u, sha8, fw_id, "no_manifest") };
    let path;
    let from = match u.s.src {
        _ if kept => InstallSource::Slot,
        Some(Source::Sd { path: p, len }) => {
            path = p;
            InstallSource::Sd(core::str::from_utf8(&path[..usize::from(len)]).unwrap_or(""))
        }
        Some(Source::Usb { total }) => InstallSource::Usb { total },
        None => return pair_failed(u, sha8, fw_id, "source"),
    };
    let _ = c6::install_result(); // an older install's outcome is not this one's
    match c6::install_start(from, Some((v.stage(), v.c6()))) {
        Ok(()) => (u.s.phase, u.s.src) = (Phase::Pairing { sha8, fw_id }, None),
        Err("fs_busy") => {} // the card is being written (#951): the next pass tries again
        Err(e) => pair_failed(u, sha8, fw_id, e),
    }
}
