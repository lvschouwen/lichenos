//! What Home needs from the system, as one seam: the app list, the status strip and the launch request. `SdkPlatform`
//! is the real thing over the public SDK clients (fs, system, proc); host tests use a scripted one, or `MockOs`.
use crate::apps::AppList;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::msg::MSG_MAX;
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::abi::svc::{id, proc};
use lichen_sdk::apps;
use lichen_sdk::client::Client;
use lichen_sdk::fs::Fs;
use lichen_sdk::system::System;
use lichen_sdk::utc::zone::{Name, Zone};
use lichen_sdk::{Error, Os};

/// The apps in flash: always there, whatever the SD card does (storage policy: flash holds the core apps only).
pub const CORE_APPS: [&str; 8] = ["Apps", "Status", "Settings", "Updater", "Wi-Fi", "Files", "Logs", "Notices"];
/// The core app in which the person may choose another one to open (#956).
pub const NOTICES: &str = "Notices";
/// Where installed apps live, one directory per app (`/apps/<id>/app.elf` and its record, #640).
pub const APPS_DIR: &str = "/sd/apps";

/// Whether the kernel would start an app of this name (`kcore::procman::sd_name_ok`: 1..=32 of `[a-z0-9._-]`, no dot at the end). A directory
/// a hand copy named otherwise (capitals, spaces) has an ELF but every launch of it is refused, so Home leaves it out
/// instead of offering a card that can only fail.
pub fn launchable_name(name: &str) -> bool {
    (1..=lichen_sdk::abi::svc::proc::NAME_MAX).contains(&name.len())
        && !name.ends_with('.')
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

/// The SD card as Home shows it. Never fatal: Home works without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sd {
    Ready,
    /// No card in the slot.
    Missing,
    /// A card is there but Lichen cannot mount it (blank, damaged or from another device).
    Unreadable,
    /// A card with files only: it has no system volume, so no place for apps (#985). Settings, Storage prepares it.
    Unprepared,
    /// The storage service did not answer.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub sd: Sd,
    /// None when there is no battery reading.
    pub battery_pct: Option<u8>,
    /// None while the OS clock has never been set (nothing to show, nothing to guess).
    pub clock: Option<ClockFace>,
    /// The radios, for the strip (#863).
    pub radio: Radio,
}

/// The Wi-Fi station as the strip says it. `None` while the system service did not answer: nothing is claimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiBar {
    Off,
    Searching,
    Connecting,
    /// Joined, with the signal in dBm.
    Connected(i8),
}

/// LoRa as the strip says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoraBar {
    Off,
    On,
    Fault,
    /// Airplane mode: every radio is off by the owner's choice.
    Airplane,
}

/// What the strip knows of the radios.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Radio {
    pub wifi: Option<WifiBar>,
    pub lora: Option<LoraBar>,
}

/// The time of day the strip shows: local by the `time.zone` setting, UTC when the setting is empty or unreadable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockFace {
    pub hour: u8,
    pub minute: u8,
    /// The local date, for the clock screensaver (#948).
    pub year: u16,
    pub month: u8,
    pub day: u8,
    /// The zone's abbreviation ("CEST", "UTC").
    pub abbr: Name,
}

/// The clock face of a UTC reading in the zone `tz` names. A zone that does not parse falls back to UTC.
pub fn clock_face(utc_us: u64, tz: &str) -> ClockFace {
    let zone = Zone::parse(tz).or_else(|_| Zone::parse("UTC0")).expect("UTC0 is a valid zone");
    let l = zone.local(utc_us);
    let t = l.time;
    let year = t.year.clamp(0, u16::MAX as i32) as u16;
    ClockFace { hour: t.hour, minute: t.minute, year, month: t.month, day: t.day, abbr: l.abbr }
}

/// Why a launch failed, in the words the screen needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchError {
    NoMemory,
    NotFound,
    Denied,
    /// Another card app is in the way: both card-app slots are held, it is this app, or no place is free or freed in time
    /// (#880).
    Busy,
    /// A running card app has the one place this app was built for (#756): a build of it that can move fits beside that one.
    PlaceTaken,
    Other,
}

impl From<Error> for LaunchError {
    fn from(e: Error) -> Self {
        match e {
            Error::NOMEM => LaunchError::NoMemory,
            Error::NOENT => LaunchError::NotFound,
            Error::PERM => LaunchError::Denied,
            Error::BUSY => LaunchError::Busy,
            Error::ADDRINUSE => LaunchError::PlaceTaken,
            _ => LaunchError::Other,
        }
    }
}

/// What a poll of a started process found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Child {
    Running,
    /// It ended by itself with code 0.
    Exited,
    /// It ended with a non-zero code, a fault, a budget stop or a kill.
    Failed,
    /// The manager cannot say (no STATE op yet, a transient error): keep the child, never block.
    Unknown,
    /// The manager's answer made no sense (a protocol error): as `Unknown`, but worth telling the user once.
    Broken,
}

/// What the kernel says covers the screen: the pocket lock (#863), on or off with how far the unlocking hold (Esc and
/// Backspace) has got, and the clock screensaver (#948).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cover {
    pub locked: bool,
    pub progress: u8,
    pub saver: bool,
}

pub trait Platform {
    /// What covers the screen. A platform without a lock or a screensaver has nothing.
    fn cover(&mut self) -> Cover {
        Cover::default()
    }
    /// The notices waiting, summed over every app that left one (#880), for the clock.
    fn unread(&mut self) -> u16 {
        0
    }
    /// Refills `out` with the installed apps; what cannot be read is left out. False when the list is not the whole one,
    /// because the storage service stopped answering before its end (#958).
    fn list_apps(&mut self, out: &mut AppList) -> bool;
    fn status(&mut self) -> Status;
    /// Asks the process manager to start `name`; the new process's id.
    fn launch(&mut self, name: &str) -> Result<u32, LaunchError>;
    /// Asks the proc STATE op whether `pid` has ended (it answers at once, never a pending wait). A pid the manager
    /// no longer knows has ended.
    fn poll(&mut self, pid: u32) -> Child;
    /// Ends process `pid`, one this platform started. `NotFound` when it is already gone.
    fn stop(&mut self, pid: u32) -> Result<(), LaunchError>;
    /// Whether app `name` may keep running when another is launched (#880): an installed app that holds
    /// `cap::BACKGROUND`, which the user approved at install. A core app is never parked.
    fn background_ok(&mut self, _name: &str) -> bool {
        false
    }
    /// Whether a start of `name` can be expected to work, asked before a running app is stopped for it (#880): a core
    /// app, or an app whose files are whole. Room in memory cannot be asked.
    fn can_start(&mut self, _name: &str) -> bool {
        true
    }
    /// The count the background process `pid` left for the strip (the system notices, `cap::SHELL`), 0 for none.
    fn notice(&mut self, _pid: u32) -> u16 {
        0
    }
}

/// Battery percent from millivolts (a linear 3.3 V to 4.2 V Li-ion estimate), None for "no reading" (0 mV).
pub fn battery_percent(mv: u16) -> Option<u8> {
    const EMPTY: u32 = 3300;
    const FULL: u32 = 4200;
    if mv == 0 {
        return None;
    }
    let mv = (mv as u32).clamp(EMPTY, FULL);
    Some(((mv - EMPTY) * 100 / (FULL - EMPTY)) as u8)
}

/// The real platform. A service that cannot be reached leaves its part blank (no SD apps, no battery); only a
/// launch needs the process manager, and says so when it is missing.
pub struct SdkPlatform<O: Os> {
    fs: Option<Fs<O>>,
    system: Option<System<O>>,
    proc: Option<Client<O>>,
}

impl<O: Os> SdkPlatform<O> {
    pub fn connect(os: O) -> Self {
        SdkPlatform {
            fs: Fs::connect(os).ok(),
            system: System::connect(os).ok(),
            proc: Client::connect(os, id::PROC, None).ok(),
        }
    }

    fn card_state(&mut self) -> Sd {
        let Some(fs) = self.fs.as_mut() else { return Sd::Unavailable };
        match fs.card() {
            Ok(c) if !c.present => Sd::Missing,
            Ok(c) if !c.mounted => Sd::Unreadable,
            // preparing a card makes `/apps`, and nothing removes it
            Ok(_) if fs.stat(APPS_DIR).is_err_and(|e| e == Error::NOENT) => Sd::Unprepared,
            Ok(_) => Sd::Ready,
            Err(_) => Sd::Unavailable,
        }
    }

    /// The radios as the strip shows them; each part is `None` when its answer did not come.
    fn radio(&mut self) -> Radio {
        use lichen_sdk::system::{RadioState, WifiState};
        let Some(sys) = self.system.as_mut() else { return Radio::default() };
        let wifi = sys.net_status().ok().map(|n| match n.wifi {
            WifiState::Off => WifiBar::Off,
            WifiState::Scanning => WifiBar::Searching,
            WifiState::Connecting => WifiBar::Connecting,
            WifiState::Connected => WifiBar::Connected(n.rssi),
        });
        let lora = sys.radio_status().ok().map(|r| match (r.airplane, r.lora) {
            (true, _) => LoraBar::Airplane,
            (_, RadioState::Off) => LoraBar::Off,
            (_, RadioState::Fault) => LoraBar::Fault,
            _ => LoraBar::On,
        });
        Radio { wifi, lora }
    }

    /// The OS clock as a face; None until something set it.
    fn clock_face(&mut self) -> Option<ClockFace> {
        let sys = self.system.as_mut()?;
        let utc = sys.time().ok()?.utc_us()?;
        let mut tz = [0u8; 64];
        let n = sys.setting_get("time.zone", &mut tz).unwrap_or(0);
        Some(clock_face(utc, core::str::from_utf8(&tz[..n]).unwrap_or("")))
    }

    fn proc_call(&mut self, req: &proc::Request<'_>) -> Result<proc::Reply, Error> {
        let c = self.proc.as_mut().ok_or(Error::PERM)?;
        let mut buf = [0; MSG_MAX];
        c.call_plain::<_, proc::Reply>(req, &mut buf)
    }

    /// The notices' counts summed: process `pid`'s, or everybody's.
    fn notice_sum(&mut self, pid: Option<u32>) -> u16 {
        let Some(sys) = self.system.as_mut() else { return 0 };
        (0..lichen_sdk::abi::svc::system::NOTICES_MAX as u8)
            .map_while(|i| sys.notice(i).ok())
            .filter(|n| pid.is_none_or(|p| p == n.pid))
            .fold(0, |sum, n| sum.saturating_add(n.count))
    }

    /// The installed apps: only those that can start. A torn install, a removed app and a corrupt record are left out
    /// (the kernel would refuse the launch, `apps::launch`); an ELF placed by hand has no record and is listed. False when
    /// the listing broke off; one app whose files do not read is left out, and the listing goes on.
    fn list_installed(fs: &mut Fs<O>, out: &mut AppList) -> bool {
        let dir = match fs.open(APPS_DIR, open::DIR) {
            Ok(dir) => dir,
            // a card nothing was ever installed on
            Err(e) => return e == Error::NOENT,
        };
        let whole = loop {
            let e = match fs.read_dir(dir) {
                Ok(Some(e)) => e,
                Ok(None) => break true,
                Err(_) => break false,
            };
            if e.kind != FileKind::Dir || e.truncated || !launchable_name(e.name()) {
                continue;
            }
            match apps::info(fs, e.name()) {
                Ok(i) if matches!(i.health, Health::Ready | Health::Unregistered) => {
                    out.push(e.name());
                }
                // the service or the card is gone, not this one app: the next name would wait just as long
                Err(Error::TIMEDOUT | Error::NODEV | Error::REVOKED) => break false,
                _ => {}
            }
        };
        let _ = fs.close(dir);
        whole
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn cover(&mut self) -> Cover {
        match self.system.as_mut().and_then(|s| s.screen_state().ok()) {
            Some(c) => Cover { locked: c.locked, progress: c.progress, saver: c.saver },
            None => Cover::default(),
        }
    }
    fn unread(&mut self) -> u16 {
        self.notice_sum(None)
    }
    fn list_apps(&mut self, out: &mut AppList) -> bool {
        out.clear();
        for name in CORE_APPS {
            out.push(name);
        }
        match (self.card_state(), self.fs.as_mut()) {
            (Sd::Ready, Some(fs)) => Self::list_installed(fs, out),
            (Sd::Missing | Sd::Unreadable | Sd::Unprepared, _) => true,
            _ => false,
        }
    }

    fn status(&mut self) -> Status {
        let sd = self.card_state();
        let battery_pct =
            self.system.as_mut().and_then(|s| s.health().ok()).and_then(|h| battery_percent(h.battery_mv));
        let clock = self.clock_face();
        let radio = self.radio();
        Status { sd, battery_pct, clock, radio }
    }

    fn launch(&mut self, name: &str) -> Result<u32, LaunchError> {
        match self.proc_call(&proc::Request::Spawn { name, arg: 0 })? {
            proc::Reply::Spawned { pid } => Ok(pid),
            _ => Err(LaunchError::Other),
        }
    }

    fn poll(&mut self, pid: u32) -> Child {
        match self.proc_call(&proc::Request::State { pid }) {
            Ok(proc::Reply::State(proc::State::Running)) => Child::Running,
            Ok(proc::Reply::State(proc::State::Exited { code: 0 })) => Child::Exited,
            Ok(proc::Reply::State(_)) => Child::Failed,
            Ok(_) => Child::Broken,
            Err(Error::NOENT) => Child::Exited,  // the manager no longer knows it
            Err(Error::NOSYS) => Child::Unknown, // no STATE op yet (#634 inc 2): rely on FocusGained and Back
            Err(Error::PROTO) => Child::Broken,
            Err(_) => Child::Unknown,
        }
    }

    fn background_ok(&mut self, name: &str) -> bool {
        if CORE_APPS.contains(&name) {
            return false;
        }
        let Some(fs) = self.fs.as_mut() else { return false };
        apps::info(fs, name)
            .ok()
            .and_then(|i| i.record().map(|r| r.grants.caps & lichen_sdk::abi::manifest::cap::BACKGROUND != 0))
            .unwrap_or(false)
    }

    fn can_start(&mut self, name: &str) -> bool {
        let whole = |i: apps::AppInfo| matches!(i.health, Health::Ready | Health::Unregistered);
        CORE_APPS.contains(&name) || self.fs.as_mut().is_some_and(|fs| apps::info(fs, name).is_ok_and(whole))
    }

    fn notice(&mut self, pid: u32) -> u16 {
        self.notice_sum(Some(pid))
    }

    fn stop(&mut self, pid: u32) -> Result<(), LaunchError> {
        match self.proc_call(&proc::Request::Kill { pid })? {
            proc::Reply::KillSent => {}
            _ => return Err(LaunchError::Other),
        }
        // The kill is accepted, so the end follows at once: reap it (a caller may wait only for its own children).
        let _ = self.proc_call(&proc::Request::Wait { pid });
        Ok(())
    }
}
