//! The words of the installed apps page (ui-standard 4: values are human, 5: a failure says why and what to do).
use crate::browse::DETAIL_LINES;
use crate::platform::{App, ByHand, UNPREPARED};
use crate::view::MARGIN;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::manifest::{cap, UNGATED_SERVICES};
use lichen_sdk::abi::svc::id;
use lichen_sdk::pkginstall::Question;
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

/// Capabilities in the low half, services (`told_services`) in the high half: what an app gets, as one set.
pub const fn gets(caps: u32, services: u32) -> u64 {
    caps as u64 | (services as u64) << 32
}

/// Everything a card app can get: its bit of `gets`, its name, and what it lets the app do.
pub const RIGHTS: [(u64, &str, &str); 10] = [
    (gets(cap::NET, 0), "network", "internet and Wi-Fi"),
    (gets(cap::LORA, 0), "LoRa radio", "send over LoRa"),
    (gets(0, 1 << id::LORA), "hear LoRa", "receive what is sent"),
    (gets(cap::LORA_CONFIG, 0), "radio settings", "change the frequency"),
    (gets(cap::LORA_SWEEP, 0), "radio scan", "measure the band"),
    (gets(0, 1 << id::SENSOR), "sensors", "read the sensors"),
    (gets(0, 1 << id::NET), "addresses", "see its network addresses"),
    (gets(cap::APP_SECRETS, 0), "stored secrets", "keep passwords"),
    (gets(cap::BACKGROUND, 0), "background", "run while closed"),
    (gets(cap::SPAWN, 0), "other apps", "start other apps"),
];

// a right a card app can hold and no name here would be allowed without being shown
const _: () = {
    let (mut named, mut i) = (0, 0);
    while i < RIGHTS.len() {
        named |= RIGHTS[i].0;
        i += 1;
    }
    let all = gets(cap::SD_CEILING, UNGATED_SERVICES);
    assert!(named & all == all);
};

/// What the app may use, in words, on as many lines as the screen's width needs (two; the second is empty when one does):
/// the user must be able to read everything they approve.
pub fn may_use(caps: u32, services: u32) -> [Line; 2] {
    let mut o = [Line::new(); 2];
    let _ = o[0].write_str("May use:");
    let (mut row, mut sep) = (0, " ");
    for (bit, word, _) in RIGHTS {
        if gets(caps, services) & bit == 0 {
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

/// A memory grant in words: whole megabytes as such, anything else in kilobytes, rounded up.
pub fn size(bytes: u32) -> Line {
    let mut l = Line::new();
    let _ = if bytes != 0 && bytes.is_multiple_of(1 << 20) {
        write!(l, "{} MB", bytes >> 20)
    } else {
        write!(l, "{} KB", bytes.div_ceil(1024))
    };
    l
}

/// The lines of the details view; the last is empty unless the rights took two.
pub fn details(a: &App) -> [Line; DETAIL_LINES] {
    let mut o = [Line::new(); DETAIL_LINES];
    let _ = o[0].write_str(state(a.health));
    // how many lines the rights took beyond the first: what follows them moves down
    let mut more = 0;
    if a.by_hand == ByHand::Unreadable {
        // silence would read as "it gets nothing"
        let _ = o[1].write_str("What it asks for could not be read.");
    } else if a.publisher.is_some() || a.by_hand == ByHand::Read {
        if let Some(p) = a.publisher {
            let _ = write!(o[1], "Version {}", a.version.as_str());
            let _ = write!(o[2], "Publisher {}", publisher_id(&p).as_str());
        } else {
            let _ = o[1].write_str("You are not asked about it: it gets all of this.");
        }
        let [first, second] = may_use(a.caps, a.services);
        more = usize::from(!second.as_str().is_empty());
        o[3] = first;
        if more == 1 {
            o[4] = second;
        }
        let _ = write!(o[4 + more], "Memory: {}, graphics {}", size(a.heap).as_str(), size(a.shm).as_str());
    }
    let _ = write!(o[5 + more], "Saved data is kept when it is removed.");
    o
}

/// The list of a card that has no place for apps (#985): why it is empty, and what to do about it.
pub const NOT_PREPARED: [&str; 2] =
    ["This SD card is not prepared for apps.", "Settings, Storage prepares it. That erases the card."];

/// Why a list did not work, and a remove where `remove_failure` has no words of its own.
pub fn failure(e: Error) -> &'static str {
    match e {
        UNPREPARED => NOT_PREPARED[0],
        Error::NODEV => "No SD card: insert one.",
        Error::IO => "The SD card cannot be read: blank, damaged or from another device.",
        Error::NOSYS => "Storage is not answering: restart the badge.",
        Error::NOSPC => "The SD card is full.",
        // a remove: the app runs, something else has the card
        Error::BUSY => "It is running: stop it first.",
        Error::AGAIN => "The badge is busy. Try again in a moment.",
        Error::PERM | Error::ACCES => "Not allowed to do this.",
        _ => "That did not work. Try again.",
    }
}

/// Why a remove did not work. The kernel's IO is the card's or that of the badge's own memory, which holds the note of the
/// removal and what the app kept; its AGAIN is also an earlier removal that cannot be finished (#892).
pub fn remove_failure(e: Error) -> &'static str {
    match e {
        Error::IO => "The SD card or the badge's memory failed. Restart the badge.",
        Error::AGAIN => "Busy or an earlier removal is unfinished. Try again or restart.",
        e => failure(e),
    }
}

/// A publisher id as the pages show it: sixteen hex digits.
pub fn publisher_id(id: &[u8; 8]) -> Line {
    let mut l = Line::new();
    // without `{:02x}`: the padding code behind it is half a kilobyte of the image (#968)
    for b in id {
        for nibble in [b >> 4, b & 15] {
            let _ = l.write_char(char::from(b"0123456789abcdef"[usize::from(nibble)]));
        }
    }
    l
}

const CHANGED: &str = "The card changed while you were asked. Install it again.";

/// Why an install ended, in words (R5): what happened and what to do. A table, not a match: one scan, no string
/// compare per arm.
const FAILURES: [(&str, &str); 17] = [
    ("publisher_revoked", "Not installed: the publisher is no longer trusted."),
    ("package_changed", CHANGED),
    ("record_changed", CHANGED),
    ("not_confirmed", "Not installed: the publisher was not trusted."),
    ("asker_ended", "Not installed: the page was closed."),
    ("pkg_format", "The package is damaged. Copy it to the card again."),
    ("pkg_name", "The file is not named after the app in it. Give it that name."),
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
    match (reason, asked) {
        ("not_confirmed", Some(Question::NewApp)) => return "Not installed: you did not allow it.",
        ("not_confirmed", Some(Question::MoreRights)) => return "Not updated: the installed version stays.",
        // the yes was saved before the card was read again
        ("package_changed" | "record_changed", Some(Question::Publisher)) => {
            return "Card changed. The publisher is trusted now: install again.";
        }
        _ => {}
    }
    // the other ways a package is damaged, and a read that failed, share two sentences
    let reason = match reason {
        "pkg_elf" | "pkg_elf_manifest" | "pkg_hash" => "pkg_format",
        "pkg_read" | "pkg_rec_read" => return "The package could not be read from the card.",
        r => r,
    };
    FAILURES.iter().find(|f| f.0 == reason).map_or("That did not work. Try again.", |f| f.1)
}

/// The app is installed, but the badge could not note that it may read what is kept for it (`secret_pin`, the one reason
/// an install that is done can have).
pub const fn installed_but(update: bool) -> &'static str {
    if update {
        "Installed, but it cannot read what the old version kept: install it again."
    } else {
        "Installed, but it cannot keep passwords: install it again."
    }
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
