//! The words of the installed apps page (ui-standard 4: values are human, 5: a failure says why and what to do).
use crate::platform::App;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::Error;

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

/// What the app may use, in words.
pub fn may_use(caps: u32) -> Line {
    let mut l = Line::new();
    let _ = l.write_str("May use: ");
    let mut any = false;
    for (bit, word) in [
        (cap::NET, "network"),
        (cap::LORA, "LoRa radio"),
        (cap::APP_SECRETS, "stored secrets"),
        (cap::SPAWN, "other apps"),
    ] {
        if caps & bit != 0 {
            let _ = write!(l, "{}{word}", if any { ", " } else { "" });
            any = true;
        }
    }
    if !any {
        let _ = l.write_str("nothing extra");
    }
    l
}

/// The lines of the details view.
pub fn details(a: &App) -> [Line; 6] {
    let mut o = [Line::new(); 6];
    let _ = o[0].write_str(state(a.health));
    if let Some(p) = a.publisher {
        let _ = write!(o[1], "Version {}", a.version.as_str());
        let _ = o[2].write_str("Publisher ");
        for b in p {
            let _ = write!(o[2], "{b:02x}");
        }
        o[3] = may_use(a.caps);
        let _ = write!(o[4], "Memory: {} KiB, graphics {} KiB", a.heap / 1024, a.shm / 1024);
    }
    let _ = write!(o[5], "Saved data is kept when it is removed.");
    o
}

/// Why a list or a remove did not work.
pub fn failure(e: Error) -> &'static str {
    match e {
        Error::NODEV => "The SD card is not available.",
        Error::NOSPC => "The SD card is full.",
        // `apps::remove` on a record that does not decode
        Error::INVAL => "Its record is damaged: clear it on the console.",
        Error::PERM | Error::ACCES => "Not allowed to do this.",
        _ => "That did not work. Try again.",
    }
}
