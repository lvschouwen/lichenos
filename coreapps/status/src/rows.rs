//! The rows of the Status list: a fixed label each and a value written from the snapshot in plain words.
use crate::platform::{Snapshot, Storage};
use core::fmt::{self, Write};
use lichen_home::home::Line;
use lichen_sdk::abi::svc::system::C6_RECOVERY_HELD;
use lichen_sdk::system::{
    LinkState, RadioState, SyncInfo, SyncOutcome, TimeSource, UpdateState, WallTime, WifiState, NO_SLOT,
};
use lichen_sdk::updater::{Phase, SlotState, UpdaterStatus};

pub const LABELS: [&str; 19] = [
    "Build",
    "Boot slot",
    "Clock",
    "Uptime",
    "CPU",
    "Flash",
    "PSRAM free",
    "Apps running",
    "App faults",
    "Temperature",
    "Battery",
    "C6 radio chip",
    "Wi-Fi",
    "LoRa",
    "Updates",
    "SD card",
    "Storage service",
    "Power",
    "About",
];
/// The row that opens the Power screen (#859).
pub const POWER_ROW: usize = 17;
/// The row that opens the About page, and the Battery row that opens the Battery page (#863).
pub const ABOUT_ROW: usize = 18;
pub const BATTERY_ROW: usize = 10;
pub const COUNT: usize = LABELS.len();
const NA: &str = "unavailable";

fn mib(l: &mut Line, bytes: u32) -> fmt::Result {
    write!(l, "{} MiB", bytes / (1 << 20))
}

/// Free memory, or "not reported": a zero from the kernel means it has no reader for that figure yet.
fn free_mem(l: &mut Line, free: u32) -> fmt::Result {
    if free == 0 {
        l.write_str("not reported")
    } else if free >= 1 << 20 {
        mib(l, free)
    } else {
        write!(l, "{} KiB", free / 1024)
    }
}

/// The year, month and day of a count of days since 1970-01-01 (the proleptic Gregorian calendar, by 400-year eras
/// starting at 1 March so that the leap day ends a year).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(month <= 2), month, doy - (153 * mp + 2) / 5 + 1)
}

/// The clock and where its time came from; an unset clock says why (R3: a missing value explains itself).
fn clock(l: &mut Line, t: &WallTime, sync: Option<&SyncInfo>) -> fmt::Result {
    let Some(us) = t.utc_us() else {
        l.write_str("not set")?;
        return match sync.map(|i| i.outcome) {
            Some(SyncOutcome::NoNetwork) => l.write_str(": waiting for the network"),
            Some(SyncOutcome::Failed) => l.write_str(": no time server answered"),
            Some(SyncOutcome::Kod) => l.write_str(": the time server refused"),
            _ => Ok(()),
        };
    };
    let s = us / 1_000_000;
    let (y, m, d) = civil(s / 86_400);
    write!(l, "{y}-{m:02}-{d:02} {:02}:{:02} UTC", s / 3600 % 24, s / 60 % 60)?;
    match t.source {
        TimeSource::Manual => l.write_str(", set by hand"),
        TimeSource::Network | TimeSource::NetworkAuth => l.write_str(", from the network"),
        TimeSource::Rtc | TimeSource::None => Ok(()),
    }
}

pub fn uptime(l: &mut Line, us: u64) -> fmt::Result {
    let s = us / 1_000_000;
    let (d, h, m) = (s / 86_400, s / 3600 % 24, s / 60 % 60);
    match (d, h) {
        (0, 0) => write!(l, "{m} min {} s", s % 60),
        (0, _) => write!(l, "{h} h {m} min"),
        _ => write!(l, "{d} d {h} h {m} min"),
    }
}

/// The value of row `i` (an index past the list gives an empty line).
pub fn value(i: usize, s: &Snapshot) -> Line {
    let mut l = Line::new();
    // `Line` cuts instead of failing, so the write results carry nothing
    let _ = fill(&mut l, i, s);
    l
}

fn fill(l: &mut Line, i: usize, s: &Snapshot) -> fmt::Result {
    match i {
        0 => match &s.info {
            Some(v) => write!(l, "{}", v.build.as_str()),
            None => l.write_str(NA),
        },
        1 => match &s.info {
            Some(v) if v.slot == NO_SLOT => l.write_str("none (loaded into RAM)"),
            Some(v) => {
                l.write_str(if v.slot == 0 { "A" } else { "B" })?;
                match &s.updater {
                    Some(u) => write!(l, ", {}", slot_state(u.running)),
                    None => Ok(()),
                }
            }
            None => l.write_str(NA),
        },
        2 => match &s.time {
            Some(t) => clock(l, t, s.sync.as_ref()),
            None => l.write_str(NA),
        },
        3 => match &s.info {
            Some(v) => uptime(l, v.uptime_us),
            None => l.write_str(NA),
        },
        4 => match &s.info {
            Some(v) => write!(l, "{} MHz", v.cpu_mhz),
            None => l.write_str(NA),
        },
        5 => match &s.info {
            Some(v) => mib(l, v.flash_bytes),
            None => l.write_str(NA),
        },
        6 => match (&s.health, &s.info) {
            (Some(h), Some(i)) if h.psram_free != 0 => {
                write!(l, "{} of {} MiB", h.psram_free / (1 << 20), i.psram_bytes / (1 << 20))
            }
            (Some(h), _) => free_mem(l, h.psram_free),
            _ => l.write_str(NA),
        },
        7 => match &s.health {
            Some(h) => write!(l, "{}", h.procs),
            None => l.write_str(NA),
        },
        8 => match &s.health {
            Some(h) => write!(l, "{}", h.faults),
            None => l.write_str(NA),
        },
        9 => match &s.health {
            Some(h) if h.temp_mc != 0 => write!(l, "{}.{} C", h.temp_mc / 1000, (h.temp_mc.abs() % 1000) / 100),
            Some(_) => l.write_str("not reported"),
            None => l.write_str(NA),
        },
        10 => match &s.health {
            Some(h) if h.battery_mv != 0 => {
                let pct = lichen_home::platform::battery_percent(h.battery_mv).unwrap_or(0);
                write!(l, "{pct}% ({} mV)", h.battery_mv)
            }
            Some(_) => l.write_str("not reported"),
            None => l.write_str(NA),
        },
        11 if s.recovery() => l.write_str(match &s.c6 {
            Some(c) if c.fw.as_str() == C6_RECOVERY_HELD => "stopped, no Wi-Fi or LoRa",
            _ => "recovery only, no Wi-Fi or LoRa",
        }),
        12 | 13 if s.recovery() => l.write_str("not available"),
        11 => match &s.c6 {
            Some(c) => c6(l, c.state, c.fw.as_str(), c.resets),
            None => l.write_str(NA),
        },
        12 => match &s.net {
            Some(n) => wifi(l, n.wifi, n.rssi, n.has_ip),
            None => l.write_str(NA),
        },
        13 => match &s.radio {
            Some(r) => lora(l, r.lora, r.freq_khz, r.airplane),
            None => l.write_str(NA),
        },
        14 => match (&s.updater, &s.update) {
            (Some(u), _) => updater(l, u),
            (None, Some(u)) => update(l, u.state, u.progress, u.staged.as_str()),
            (None, None) => l.write_str(NA),
        },
        15 => match s.storage {
            Some(Storage::Ready { capacity }) => write!(l, "ready, {} MiB", capacity >> 20),
            Some(Storage::Missing) => l.write_str("no card"),
            Some(Storage::Unreadable) => l.write_str("not readable"),
            None => l.write_str(NA),
        },
        16 => match &s.health {
            // #831: fs failed for good after it reached the medium; GOOD did not wait for it
            Some(h) if h.storage_degraded => l.write_str("failed, the OS runs without storage"),
            Some(_) => l.write_str("ok"),
            None => l.write_str(NA),
        },
        // not a reading: the row that opens the Power screen (#859)
        POWER_ROW => l.write_str("Restart or power off"),
        ABOUT_ROW => l.write_str("Build and versions"),
        _ => Ok(()),
    }
}

fn c6(l: &mut Line, st: LinkState, fw: &str, resets: u32) -> fmt::Result {
    l.write_str(match st {
        LinkState::Off => "link off",
        LinkState::Booting => "starting",
        LinkState::Up => "up",
        LinkState::Fault => "fault",
    })?;
    if st == LinkState::Up && !fw.is_empty() {
        write!(l, ", {fw}")?;
    }
    if resets > 0 {
        write!(l, ", {resets} resets")?;
    }
    Ok(())
}

fn wifi(l: &mut Line, st: WifiState, rssi: i8, has_ip: bool) -> fmt::Result {
    match st {
        WifiState::Off => l.write_str("off"),
        WifiState::Scanning => l.write_str("searching"),
        WifiState::Connecting => l.write_str("connecting"),
        WifiState::Connected if has_ip => write!(l, "connected, {rssi} dBm"),
        WifiState::Connected => write!(l, "linked, no address yet, {rssi} dBm"),
    }
}

fn lora(l: &mut Line, st: RadioState, khz: u32, airplane: bool) -> fmt::Result {
    if airplane {
        return l.write_str("airplane mode");
    }
    l.write_str(match st {
        RadioState::Off => "off",
        RadioState::Idle => "idle",
        RadioState::Rx => "receiving",
        RadioState::Tx => "sending",
        RadioState::Fault => "fault",
    })?;
    if st != RadioState::Off && khz != 0 {
        write!(l, ", {}.{:03} MHz", khz / 1000, khz % 1000)?;
    }
    Ok(())
}

fn slot_state(s: SlotState) -> &'static str {
    match s {
        SlotState::Empty => "empty",
        SlotState::Trial => "on trial",
        SlotState::Good => "confirmed",
        SlotState::Bad => "failed to start",
        SlotState::Unknown => "state unknown",
    }
}

/// The update as the kernel reports it (#640): where it is, and what it needs from the owner (ui-standard 4, 5).
fn updater(l: &mut Line, u: &UpdaterStatus) -> fmt::Result {
    match u.phase {
        Phase::Idle => write!(l, "up to date, version {}", u.version),
        Phase::Manifest => l.write_str("checking the signature"),
        Phase::Writing => write!(l, "writing, {}%", u.progress / 10),
        Phase::Verifying => l.write_str("verifying"),
        Phase::Pairing => l.write_str("installing the C6 software"),
        Phase::Staged => l.write_str("ready, restart to try it"),
        Phase::Failed => write!(l, "last update failed ({})", u.reason.as_str()),
    }
}

fn update(l: &mut Line, st: UpdateState, pct: u8, staged: &str) -> fmt::Result {
    match st {
        UpdateState::Idle => l.write_str("up to date"),
        UpdateState::Checking => l.write_str("checking"),
        UpdateState::Downloading => write!(l, "downloading, {pct}%"),
        UpdateState::Staged => write!(l, "ready to install {staged}"),
        UpdateState::Applying => write!(l, "installing, {pct}%"),
        UpdateState::Failed => l.write_str("last update failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::civil;

    #[test]
    fn days_turn_into_dates_across_leap_years() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_782), (2024, 2, 29));
        assert_eq!(civil(19_783), (2024, 3, 1));
        assert_eq!(civil(20_818), (2026, 12, 31));
        assert_eq!(civil(20_819), (2027, 1, 1));
    }
}
