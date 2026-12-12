//! What the page reads and does, as one seam: the installed apps (from their records) and remove.
use alloc::vec::Vec;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::{Health, ID_LEN};
use lichen_sdk::apps::{self, AppInfo};
use lichen_sdk::fs::Fs;
use lichen_sdk::{Error, Os};

/// How many apps the page shows.
pub const MAX_APPS: usize = 16;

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

impl App {
    pub fn from_info(i: &AppInfo) -> App {
        let line = |s: &str| {
            let mut l = Line::new();
            let _ = core::fmt::Write::write_str(&mut l, s);
            l
        };
        let mut a = App {
            id: line(i.id()),
            title: line(i.id()),
            health: i.health,
            version: Line::new(),
            publisher: None,
            caps: 0,
            heap: 0,
            shm: 0,
        };
        if let Some(r) = i.record() {
            if !r.title.is_empty() {
                a.title = line(r.title);
            }
            a.version = line(r.version);
            a.publisher = Some(r.publisher);
            (a.caps, a.heap, a.shm) = (r.grants.caps, r.grants.limits.heap_max, r.grants.limits.shm_max);
        }
        a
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

impl<O: Os> Platform for SdkPlatform<O> {
    fn list(&mut self) -> Result<Vec<App>, Error> {
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        let mut infos = alloc::vec![AppInfo::default(); MAX_APPS];
        let n = match apps::list(fs, &mut infos) {
            Ok(n) => n,
            Err(Error::NOENT) => 0,
            Err(e) => return Err(e),
        };
        Ok(infos[..n].iter().map(App::from_info).collect())
    }

    fn remove(&mut self, id: &str) -> Result<(), Error> {
        // the page cannot know whether another launcher runs the app; removing a running app's file does not touch the
        // process, which holds its image in memory
        apps::remove(self.fs.as_mut().ok_or(Error::NODEV)?, id, false)
    }
}
