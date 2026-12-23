//! The words of the installed apps page (ui-standard 4: values are human, 5: a failure says why and what to do).
use crate::browse::DETAIL_LINES;
use crate::platform::App;
use crate::view::MARGIN;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::pkginstall::{PkgStatus, Question};
use lichen_sdk::Error;
use lichen_ui::{Surface, TextSize};

/// The width of a detail line on the 720 px screen (ui-standard R6: nothing is cut at the edge).
const WIDTH: i32 = 720 - 2 * MARGIN;

/// The row's value: the version, or what is wrong.
pub fn summary(a: &App) -> Line {
    let mut l = Line::new();
    let _ = match a.health {
        Health::Ready => write!(l, "version {}", a.version.as_str()),
        Health::Unregistered => l.write_str("not signed"),
        Health::Torn | Health::Dangling => l.write_str("incomplete"),
        Health::BadRecord => l.write_str("damaged"),
        Health::Removed | Health::Absent => l.write_str("removed"),
    };
    l
}

fn state(h: Health) -> &'static str {
    match h {
        Health::Ready => "Installed from a signed package.",
        Health::Unregistered => "Copied by hand: not signed.",
        Health::Torn => "The install was interrupted: install it again.",
        Health::Dangling => "Files are missing: install it again.",
        Health::BadRecord => "Its record is damaged.",
        Health::Removed | Health::Absent => "Removed.",
    }
}

/// Every right a card app can hold: its bit, its name, and what it lets the app do.
pub const RIGHTS: [(u32, &str, &str); 7] = [
    (cap::NET, "network", "internet and Wi-Fi"),
    (cap::LORA, "LoRa radio", "send over LoRa"),
    (cap::LORA_CONFIG, "radio settings", "change the frequency"),
    (cap::LORA_SWEEP, "radio scan", "measure the band"),
    (cap::APP_SECRETS, "stored secrets", "keep passwords"),
    (cap::BACKGROUND, "background", "run while closed"),
    (cap::SPAWN, "other apps", "start other apps"),
];

/// What the app may use, in words, on as many lines as the screen's width needs (two; the second is empty when one does):
/// the user must be able to read everything they approve.
pub fn may_use(caps: u32) -> [Line; 2] {
    let mut o = [Line::new(); 2];
    let _ = o[0].write_str("May use:");
    let (mut row, mut sep) = (0, " ");
    for (bit, word, _) in RIGHTS {
        if caps & bit == 0 {
            continue;
        }
        // measured with the comma a break would leave behind
        let mut next = o[row];
        let _ = write!(next, "{sep}{word},");
        if row == 0 && Surface::text_width(next.as_str(), TextSize::Body) > WIDTH {
            let _ = o[0].write_str(",");
            row = 1;
            let _ = o[1].write_str(word);
        } else {
            let _ = write!(o[row], "{sep}{word}");
        }
        sep = ", ";
    }
    if sep == " " {
        let _ = o[0].write_str(" nothing extra");
    }
    o
}

/// The lines of the details view; the last is empty unless the rights took two.
pub fn details(a: &App) -> [Line; DETAIL_LINES] {
    let mut o = [Line::new(); DETAIL_LINES];
    let _ = o[0].write_str(state(a.health));
    // how many lines the rights took beyond the first: what follows them moves down
    let mut more = 0;
    if let Some(p) = a.publisher {
        let _ = write!(o[1], "Version {}", a.version.as_str());
        let _ = o[2].write_str("Publisher ");
        for b in p {
            let _ = write!(o[2], "{b:02x}");
        }
        let [first, second] = may_use(a.caps);
        more = usize::from(!second.as_str().is_empty());
        o[3] = first;
        if more == 1 {
            o[4] = second;
        }
        let _ = write!(o[4 + more], "Memory: {} KiB, graphics {} KiB", a.heap / 1024, a.shm / 1024);
    }
    let _ = write!(o[5 + more], "Saved data is kept when it is removed.");
    o
}

/// Why a list or a remove did not work.
pub fn failure(e: Error) -> &'static str {
    match e {
        Error::NODEV => "No SD card: insert one.",
        Error::IO => "The SD card cannot be read: blank, damaged or from another device.",
        Error::NOSYS => "Storage is not answering: restart the badge.",
        Error::NOSPC => "The SD card is full.",
        // `apps::remove` on a record that does not decode
        Error::INVAL => "Its record is damaged: clear it on the console.",
        Error::PERM | Error::ACCES => "Not allowed to do this.",
        _ => "That did not work. Try again.",
    }
}

/// A publisher id as the pages show it: sixteen hex digits.
pub fn publisher_id(id: &[u8; 8]) -> Line {
    let mut l = Line::new();
    for b in id {
        let _ = write!(l, "{b:02x}");
    }
    l
}

/// The trust question, as lines (ui-standard 4: no codes; the title is the publisher's own word and is marked so). Only
/// the key scan of the kernel can answer it, so the last two lines say which key does.
pub fn question(st: &PkgStatus) -> [Line; DETAIL_LINES] {
    let mut o = [Line::new(); DETAIL_LINES];
    let _ = write!(o[0], "Publisher {}", publisher_id(&st.publisher).as_str());
    let _ = write!(o[1], "Calls it \"{}\" {} (its own words)", st.title.as_str(), st.version.as_str());
    let [first, second] = may_use(st.caps);
    o[2] = first;
    let more = usize::from(!second.as_str().is_empty());
    if more == 1 {
        o[3] = second;
    }
    let _ = o[3 + more].write_str("You have not trusted this publisher before.");
    let _ = o[4 + more].write_str("Enter: trust it and install.");
    let _ = o[5 + more].write_str("Any other key: do not install.");
    o
}

const CHANGED: &str = "The card changed while you were asked. Install it again.";

/// Why an install ended, in words (R5): what happened and what to do. A table, not a match: one scan, no string
/// compare per arm.
const FAILURES: [(&str, &str); 16] = [
    ("publisher_revoked", "Not installed: the publisher is no longer trusted."),
    ("package_changed", CHANGED),
    ("record_changed", CHANGED),
    ("not_confirmed", "Not installed: the publisher was not trusted."),
    ("asker_ended", "Not installed: the page was closed."),
    ("pkg_format", "The package is damaged. Copy it to the card again."),
    ("pkg_sig_bad", "The signature is not valid. The package was refused."),
    ("pkg_too_new", "This package needs a newer Lichen OS."),
    ("pkg_unknown_cap", "This package asks for something this Lichen OS does not have. Update the OS first."),
    ("pkg_downgrade", "A newer version is installed already."),
    ("pkg_same_version", "This version is installed already."),
    ("pkg_publisher", "The installed app is from another publisher. Remove it first."),
    ("publisher_conflict", "That publisher's key differs from one already trusted. Refused."),
    ("publishers_full", "Eight publishers are trusted already. Revoke one first."),
    ("save_failed", "The publisher could not be saved, so nothing was installed."),
    ("write_failed", "Writing to the SD card failed. Install it again."),
];

/// `asked` is the question the install put, if it put one: a "no" means something else for each.
pub fn install_failure(reason: &str, asked: Option<Question>) -> &'static str {
    if reason == "not_confirmed" {
        match asked {
            Some(Question::NewApp) => return "Not installed: you did not allow it.",
            Some(Question::MoreRights) => return "Not updated: the installed version stays.",
            _ => {}
        }
    }
    // the other ways a package is damaged, and a read that failed, share two sentences
    let reason = match reason {
        "pkg_elf" | "pkg_elf_manifest" | "pkg_name" | "pkg_hash" => "pkg_format",
        "pkg_read" | "pkg_rec_read" => return "The package could not be read from the card.",
        r => r,
    };
    FAILURES.iter().find(|f| f.0 == reason).map_or("That did not work. Try again.", |f| f.1)
}

/// Why starting an install did not work.
pub fn install_start(e: Error) -> &'static str {
    match e {
        Error::BUSY => "Another install is running. Wait for it.",
        Error::NODEV => "No SD card: insert one.",
        Error::IO => "The SD card cannot be read: blank, damaged or from another device.",
        Error::NOSYS => "Storage is not answering: restart the badge.",
        Error::AGAIN => "The badge is busy. Try again in a moment.",
        Error::PERM | Error::ACCES => "Not allowed to do this.",
        _ => "That did not work. Try again.",
    }
}

/// Why a revoke did not work (the publisher is still trusted).
pub fn revoke_failure(e: Error) -> &'static str {
    match e {
        Error::IO => "It could not be saved: still trusted.",
        Error::PERM | Error::ACCES => "Not allowed to do this.",
        _ => "That did not work: still trusted.",
    }
}
