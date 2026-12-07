//! What Home needs from the system, as one seam: the app list, the status strip and the launch request. `SdkPlatform`
//! is the real thing over the public SDK clients (fs, system, proc); host tests use a scripted one, or `MockOs`.
use crate::apps::AppList;
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::abi::svc::{id, proc};
use lichen_sdk::client::Client;
use lichen_sdk::fs::Fs;
use lichen_sdk::system::System;
use lichen_sdk::{Error, Os};

/// The apps in flash: always there, whatever the SD card does (storage policy: flash holds the core apps only).
pub const CORE_APPS: [&str; 3] = ["Status", "Settings", "Updater"];
/// Where SD apps live, one directory per app.
pub const SD_APPS_DIR: &str = "/sd/apps";

/// The SD card as Home shows it. Never fatal: Home works without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sd {
    Ready,
    /// No card in the slot.
    Missing,
    /// A card is there but cannot be read, or the answer did not come.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub sd: Sd,
    /// None when there is no battery reading.
    pub battery_pct: Option<u8>,
}

/// Why a launch failed, in the words the screen needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchError {
    NoMemory,
    NotFound,
    Denied,
    Other,
}

impl From<Error> for LaunchError {
    fn from(e: Error) -> Self {
        match e {
            Error::NOMEM => LaunchError::NoMemory,
            Error::NOENT => LaunchError::NotFound,
            Error::PERM => LaunchError::Denied,
            _ => LaunchError::Other,
        }
    }
}

pub trait Platform {
    /// Refills `out` with the installed apps. Never fails: what cannot be read is left out.
    fn list_apps(&mut self, out: &mut AppList);
    fn status(&mut self) -> Status;
    /// Asks the process manager to start `name`; the new process's id.
    fn launch(&mut self, name: &str) -> Result<u32, LaunchError>;
    /// Ends process `pid`, one this platform started. `NotFound` when it is already gone.
    fn stop(&mut self, pid: u32) -> Result<(), LaunchError>;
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
        match self.fs.as_mut().map(|f| f.card()) {
            Some(Ok(c)) if !c.present => Sd::Missing,
            Some(Ok(c)) if c.mounted => Sd::Ready,
            _ => Sd::Unavailable,
        }
    }

    fn proc_call(&mut self, req: &proc::Request<'_>) -> Result<proc::Reply, LaunchError> {
        let c = self.proc.as_mut().ok_or(LaunchError::Denied)?;
        let mut buf = [0; lichen_sdk::abi::msg::MSG_MAX];
        Ok(c.call_plain::<_, proc::Reply>(req, &mut buf)?)
    }

    fn list_sd(fs: &mut Fs<O>, out: &mut AppList) {
        let Ok(dir) = fs.open(SD_APPS_DIR, open::DIR) else { return };
        while let Ok(Some(e)) = fs.read_dir(dir) {
            if e.kind == FileKind::Dir {
                out.push(e.name());
            }
        }
        let _ = fs.close(dir);
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn list_apps(&mut self, out: &mut AppList) {
        out.clear();
        for name in CORE_APPS {
            out.push(name);
        }
        if self.card_state() == Sd::Ready {
            if let Some(fs) = self.fs.as_mut() {
                Self::list_sd(fs, out);
            }
        }
    }

    fn status(&mut self) -> Status {
        let sd = self.card_state();
        let battery_pct =
            self.system.as_mut().and_then(|s| s.health().ok()).and_then(|h| battery_percent(h.battery_mv));
        Status { sd, battery_pct }
    }

    fn launch(&mut self, name: &str) -> Result<u32, LaunchError> {
        match self.proc_call(&proc::Request::Spawn { name, arg: 0 })? {
            proc::Reply::Spawned { pid } => Ok(pid),
            _ => Err(LaunchError::Other),
        }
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
