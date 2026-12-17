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
        Phase::Pairing => l.write_str("Installing the C6 software"),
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

/// The refusal in plain words, and what to do about it (ui-standard 5).
pub fn reason(r: &str) -> [Line; 2] {
    let (a, b) = match r {
        "sig_unknown_key" => {
            ("This build has no key for updates yet.", "It accepts no update until the owner's key is installed.")
        }
        "sig_bad" => ("The update's signature is wrong.", "It was not installed. Get the update again."),
        "sig_rollback" => {
            ("This update is older than the system running.", "Updates only go forward. Use a newer one.")
        }
        "sig_too_old" => ("This update is too old for this badge.", "Use a newer one."),
        "sig_hash" => ("The image does not match its signature.", "Copy the files to the card again."),
        "sig_version" => {
            ("The update's version does not match its image.", "It was not installed. Get the update again.")
        }
        "sig_length" | "sig_format" => ("manifest.sig is not a valid update manifest.", "Copy it to /update/ again."),
        "sig_link_major" => ("The update needs another C6 software generation.", "Use the matching update."),
        "manifest_read" => ("Could not read /update/manifest.sig.", "Check the SD card and the file, then try again."),
        "not_confirmed" | "not_good" => ("This start has not been confirmed yet.", "Wait a minute, then try again."),
        "nofs" | "notready" => ("The SD card is not available.", "Insert it and try again."),
        "short" | "sd_timeout" | "window_lost" => {
            ("The card ended before the image did.", "Check p4.bin and try again.")
        }
        "image"
        | "image_len"
        | "p4_image"
        | "p4_no_manifest"
        | "p4_manifest_ambiguous"
        | "no_c6_manifest"
        | "c6_manifest_ambiguous"
        | "no_version"
        | "version_ambiguous" => ("p4.bin is not a valid system image.", "Copy it to /update/ again."),
        "sd_read" => ("The card could not be read.", "Check the card and try again."),
        "bundle_header" | "bundle_layout" => ("c6.bundle is not a valid C6 bundle.", "Copy it to /update/ again."),
        "aborted" => ("The update was cancelled.", "The running system is unchanged."),
        "busy" | "c6_installing" => ("Something else is using the card.", "Try again in a moment."),
        _ => ("The update stopped.", ""),
    };
    let mut out = [Line::new(); 2];
    let _ = out[0].write_str(a);
    if b.is_empty() {
        // an unknown reason is shown as it is
        let _ = write!(out[1], "Reason: {r}");
    } else {
        let _ = out[1].write_str(b);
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
