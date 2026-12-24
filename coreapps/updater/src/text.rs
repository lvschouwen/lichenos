//! The words of the Updater (ui-standard 4: values are human, 5: a failure says why and what to do next, 9: one word
//! per thing, so Restart and never Reboot). The kernel's reasons are short protocol names; a reason this table does
//! not know is shown with its name, never hidden.
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::updater::{Phase, SlotState, UpdaterStatus, NO_SLOT};
use lichen_sdk::Error;

pub fn slot_name(s: u8) -> &'static str {
    match s {
        0 => "a",
        1 => "b",
        _ => "unknown",
    }
}

pub fn state_name(s: SlotState) -> &'static str {
    match s {
        SlotState::Empty => "Empty",
        SlotState::Trial => "On trial",
        SlotState::Good => "Confirmed",
        SlotState::Bad => "Failed to start",
        SlotState::Unknown => "unavailable",
    }
}

/// The other slot as a way back. It is empty from the first moment of an update until its image is complete, so after an
/// update that failed there is nothing to go back to. Unknown: it holds an image that was never chosen for a start.
pub fn other_slot(s: SlotState) -> &'static str {
    match s {
        SlotState::Empty => "Empty, nothing to go back to",
        SlotState::Unknown => "Not known",
        s => state_name(s),
    }
}

/// "Slot a, version 5".
pub fn running(st: &UpdaterStatus) -> Line {
    let mut l = Line::new();
    if st.slot == NO_SLOT {
        let _ = write!(l, "version {}", st.version);
    } else {
        let _ = write!(l, "Slot {}, version {}", slot_name(st.slot), st.version);
    }
    l
}

/// The slot the next start uses, and why.
pub fn next_start(st: &UpdaterStatus) -> Line {
    let mut l = Line::new();
    if st.preferred == NO_SLOT {
        let _ = l.write_str("unavailable");
    } else if st.preferred != st.slot && st.other == SlotState::Trial {
        let _ = write!(l, "Slot {} (new, on trial)", slot_name(st.preferred));
    } else {
        let _ = write!(l, "Slot {}", slot_name(st.preferred));
    }
    l
}

pub fn c6_pair(st: &UpdaterStatus) -> Line {
    let mut l = Line::new();
    if st.phase == Phase::Staged && st.c6_fw != 0 {
        let _ = write!(l, "Installed for slot {}", slot_name(st.preferred));
    } else {
        let _ = l.write_str("Unchanged");
    }
    l
}

/// The update row: where it is, with how far (ui-standard 5).
pub fn update(st: &UpdaterStatus) -> Line {
    let mut l = Line::new();
    let _ = match st.phase {
        Phase::Idle => l.write_str("Nothing running"),
        Phase::Manifest => l.write_str("Checking the signature"),
        Phase::Writing => write!(l, "Writing {}%", st.progress / 10),
        Phase::Verifying => l.write_str("Verifying the new system"),
        Phase::Pairing => write!(l, "Installing the C6 software {}%", st.progress / 10),
        Phase::Staged => l.write_str("Ready: restart to try it"),
        Phase::Failed => l.write_str("Failed"),
    };
    l
}

/// Two lines under the rows: what happened and what to do next (ui-standard 5, 11). Empty when there is nothing to say.
pub fn notice(st: &UpdaterStatus) -> [Line; 2] {
    let mut out = [Line::new(); 2];
    let (a, b) = match st.phase {
        Phase::Idle => (
            "To update: put the manifest, image and C6 bundle",
            "in /update/ on the SD card (manifest.sig, p4.bin, c6.bundle).",
        ),
        Phase::Manifest | Phase::Writing | Phase::Verifying | Phase::Pairing => {
            ("Do not remove the SD card or power off.", "The running system is not touched until you restart.")
        }
        Phase::Staged => {
            ("The new system is installed and will be tried", "at the next start. Restart when you are ready.")
        }
        Phase::Failed => return reason(st.reason.as_str()),
    };
    let _ = out[0].write_str(a);
    let _ = out[1].write_str(b);
    out
}

/// The kernel's short reasons in plain words: what happened, and what to do about it (ui-standard 5). A reason that only
/// a fault in the software can give is not here: the page names it, so that it can be reported. `tests/reasons.rs` reads
/// the kernel's source and fails for a reason that is in neither place.
pub const REASONS: &[(&[&str], &str, &str)] = &[
    (
        &["sig_unknown_key"],
        "No key for this update, or its key is no longer good.",
        "Try a newer update. A new key comes over the USB cable.",
    ),
    (&["keys_read"], "The badge could not read its release keys.", "Nothing was changed. Try again."),
    (&["sig_bad"], "The update's signature is wrong.", "It was not installed. Get the update again."),
    (&["sig_rollback"], "This update is older than the system running.", "Updates only go forward. Use a newer one."),
    (&["sig_too_old"], "This update is too old for this badge.", "Use a newer one."),
    (&["sig_hash"], "The files do not match their signature.", "Copy the files to the card again."),
    (&["sig_version"], "The update's version does not match its image.", "It was not installed. Get the update again."),
    (&["sig_length", "sig_format"], "manifest.sig is not a valid update manifest.", "Copy it to /update/ again."),
    (&["sig_link_major"], "The update needs another C6 software generation.", "Use the matching update."),
    (&["link_major"], "This version cannot be installed by an update.", "Install it with the USB cable."),
    (&["manifest_read"], "Could not read /update/manifest.sig.", "Check the SD card and the file, then try again."),
    (&["no_file"], "A file of the update is not on the card.", "/update/ needs manifest.sig, p4.bin and c6.bundle."),
    (&["nofs", "notready"], "The SD card is not available.", "Insert it and try again."),
    (&["sd_read", "sd_timeout", "window_lost"], "The card could not be read.", "Check the card and try again."),
    (&["short"], "The card ended before the image did.", "Copy p4.bin and c6.bundle to /update/ again."),
    (&["digest"], "The system image is damaged.", "Copy p4.bin to /update/ again."),
    (
        &[
            "not_image",
            "too_long",
            "image",
            "image_len",
            "p4_image",
            "p4_no_manifest",
            "p4_manifest_ambiguous",
            "no_c6_manifest",
            "c6_manifest_ambiguous",
            "no_version",
            "version_ambiguous",
        ],
        "p4.bin is not a valid system image.",
        "Copy it to /update/ again.",
    ),
    (
        &["bundle_header", "bundle_layout", "stage_body", "stage_window", "kernel_body", "plan_stage", "plan_kernel"],
        "c6.bundle is not a valid C6 bundle.",
        "Copy it to /update/ again.",
    ),
    (
        &["c6_pair", "stage_major", "fw_id", "stage", "kernel"],
        "The files on the card are from different updates.",
        "Copy all three files of one update to /update/.",
    ),
    (
        &["flash", "arm", "flash_busy", "flash_read", "readback", "bootstate", "changed"],
        "The badge could not read or write its memory.",
        "Try again. If it stays, report it.",
    ),
    (
        &[
            "record",
            "exhausted",
            "stage_md5",
            "kernel_md5",
            "selected",
            "not_selected",
            "wrong_chip",
            "secure_boot",
            "flash_encryption",
            "secure_download",
            "md5",
            "rom_timeout",
            "rom_status",
            "rom_short",
            "rom_rejected",
            "rom_stray",
            "rom_bad_reply",
            "rom_unexpected",
            "uart",
        ],
        "The radio chip did not take its new software.",
        "The running system is unchanged. Try again.",
    ),
    (
        &["not_confirmed", "not_good", "not_healthy", "on_trial", "p4_trial", "unchecked"],
        "This start has not been confirmed yet.",
        "Wait a minute, then try again.",
    ),
    (&["trial_pending"], "An update waits for its first start.", "Restart to try it, then come back."),
    (&["no_bootinfo", "layout"], "The badge cannot tell which system it runs.", "Restart it. If it stays, report it."),
    (
        &["busy", "fs_busy", "installing", "c6_installing"],
        "Something else is using the card.",
        "Try again in a moment.",
    ),
    (&["aborted"], "The update was cancelled.", "The running system is unchanged."),
];

/// The two lines for a reason; one that the table lacks is shown by its name, never hidden.
pub fn reason(r: &str) -> [Line; 2] {
    let mut out = [Line::new(); 2];
    match REASONS.iter().find(|(names, _, _)| names.contains(&r)) {
        Some((_, what, next)) => {
            let _ = out[0].write_str(what);
            let _ = out[1].write_str(next);
        }
        None => {
            let _ = out[0].write_str("The update stopped. Try again.");
            let _ = write!(out[1], "If it stays, report this reason: {r}");
        }
    }
    out
}

/// Why a start, cancel or restart was refused (ui-standard 5).
pub fn refusal(e: Error) -> [Line; 2] {
    let (a, b) = match e {
        Error::BUSY => ("An update is already running.", "Wait for it, or cancel it."),
        Error::NODEV => ("The SD card service is not available.", "Insert the card and try again."),
        Error::AGAIN => ("Not ready yet.", "Try again in a moment."),
        Error::PERM => ("The Updater is not allowed to do this.", ""),
        Error::INVAL => ("A path on the card is not valid.", ""),
        Error::NOENT => ("There is no update running.", ""),
        _ => ("The badge did not accept this.", ""),
    };
    let mut out = [Line::new(); 2];
    let _ = out[0].write_str(a);
    let _ = out[1].write_str(b);
    out
}
