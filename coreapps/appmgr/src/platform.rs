//! What the page reads and does, as one seam: the installed apps (from their records) and remove.
use alloc::vec::Vec;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::{self, AppRecord, Health, Phase, ELF_FILE, ID_LEN, MAX_LEN, REC_FILE};
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::fs::Fs;
use lichen_sdk::{Error, Os};

/// How many apps the page shows.
pub const MAX_APPS: usize = 16;
const APPS_DIR: &str = "/apps";

/// One installed app as the page shows it.
#[derive(Clone, Copy)]
pub struct App {
    pub id: Line,
    /// The record's title, else the id.
    pub title: Line,
    pub health: Health,
    /// Empty for an app with no readable record.
    pub version: Line,
    pub publisher: Option<[u8; ID_LEN]>,
    /// The capability bits granted at install (`abi::manifest::cap`).
    pub caps: u32,
    pub heap: u32,
    pub shm: u32,
}

fn line(s: &str) -> Line {
    let mut l = Line::new();
    let _ = core::fmt::Write::write_str(&mut l, s);
    l
}

impl App {
    /// The app `id` whose record file held `rec`: None when there is no record (placed by hand); Some of undecodable
    /// bytes is a damaged record. A removed app (its tombstone) is not an app: None.
    pub fn from_record(id: &str, rec: Option<&[u8]>) -> Option<App> {
        let mut a = App {
            id: line(id),
            title: line(id),
            health: Health::Unregistered,
            version: Line::new(),
            publisher: None,
            caps: 0,
            heap: 0,
            shm: 0,
        };
        let Some(bytes) = rec else { return Some(a) };
        let Ok(r) = AppRecord::decode(bytes) else {
            a.health = Health::BadRecord;
            return Some(a);
        };
        a.health = match r.phase {
            Phase::Installed => Health::Ready,
            Phase::Installing => Health::Torn,
            Phase::Removed => return None,
        };
        if !r.title.is_empty() {
            a.title = line(r.title);
        }
        a.version = line(r.version);
        a.publisher = Some(r.publisher);
        (a.caps, a.heap, a.shm) = (r.grants.caps, r.grants.limits.heap_max, r.grants.limits.shm_max);
        Some(a)
    }
}

pub trait Platform {
    /// The installed apps (at most `MAX_APPS`); a card with no `/apps` yet has none.
    fn list(&mut self) -> Result<Vec<App>, Error>;
    fn remove(&mut self, id: &str) -> Result<(), Error>;
}

/// The real platform over the SDK's fs client; a system app's fs policy covers `/apps`.
pub struct SdkPlatform<O: Os> {
    fs: Option<Fs<O>>,
}

impl<O: Os> SdkPlatform<O> {
    pub fn connect(os: O) -> Self {
        SdkPlatform { fs: Fs::connect(os).ok() }
    }
}

const PATH_CAP: usize = 48;

fn path<'a>(id: &str, file: &str, buf: &'a mut [u8; PATH_CAP]) -> Result<&'a str, Error> {
    let n = apprec::path(id, file, buf).ok_or(Error::INVAL)?;
    core::str::from_utf8(&buf[..n]).map_err(|_| Error::INVAL)
}

impl<O: Os> SdkPlatform<O> {
    /// The record file of `id` into `buf`: its length, None when there is none. One too long to be a record reads as
    /// `Some(0)`, which no decode accepts.
    fn record(&mut self, id: &str, buf: &mut [u8; MAX_LEN]) -> Result<Option<usize>, Error> {
        let mut p = [0u8; PATH_CAP];
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        match fs.read_file(path(id, REC_FILE, &mut p)?, buf) {
            Ok(n) => Ok(Some(n)),
            Err(Error::TOO_BIG) => Ok(Some(0)),
            Err(Error::NOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn list(&mut self) -> Result<Vec<App>, Error> {
        let mut out = Vec::new();
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        let dir = match fs.open(APPS_DIR, open::READ | open::DIR) {
            Ok(d) => d,
            Err(Error::NOENT) => return Ok(out),
            Err(e) => return Err(e),
        };
        while out.len() < MAX_APPS {
            let Some(e) = self.fs.as_mut().ok_or(Error::NODEV)?.read_dir(dir)? else { break };
            if e.kind != FileKind::Dir || e.truncated {
                continue;
            }
            let mut buf = [0u8; MAX_LEN];
            // a name no record path can be made of (too long) is no app of ours
            let Ok(n) = self.record(e.name(), &mut buf) else { continue };
            out.extend(App::from_record(e.name(), n.map(|n| &buf[..n])));
        }
        let _ = self.fs.as_mut().ok_or(Error::NODEV)?.close(dir);
        Ok(out)
    }

    /// The tombstone first (the version floor stays, `apprec` module doc), then the ELF. A record that does not decode is
    /// refused (only the dev console's `pkg app forget` clears it); an app placed by hand only loses its ELF. The page
    /// cannot know whether another launcher runs the app: removing its file does not touch the process, which holds its
    /// image in memory. Data under `/data/<id>` is kept.
    fn remove(&mut self, id: &str) -> Result<(), Error> {
        let (mut buf, mut p) = ([0u8; MAX_LEN], [0u8; PATH_CAP]);
        if let Some(n) = self.record(id, &mut buf)? {
            let old = AppRecord::decode(&buf[..n]).map_err(|_| Error::INVAL)?;
            if old.phase != Phase::Removed {
                let mut out = [0u8; MAX_LEN];
                let len = apprec::removed(&old).encode(&mut out).map_err(|_| Error::INVAL)?;
                let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
                // written in place: a cut here leaves a record nothing decodes, which refuses the app and every install
                // over it until the dev console clears it, so the floor is never lost quietly
                fs.write_file(path(id, REC_FILE, &mut p)?, &out[..len])?;
            }
        }
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        match fs.remove(path(id, ELF_FILE, &mut p)?) {
            Ok(()) | Err(Error::NOENT) => Ok(()),
            Err(e) => Err(e),
        }
    }
}
