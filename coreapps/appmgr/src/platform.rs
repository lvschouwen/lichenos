//! What the page reads and does, as one seam: the installed apps (from their records) and remove.
use crate::elfask;
use alloc::vec::Vec;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::{self, AppRecord, Health, Phase, ELF_FILE, ID_LEN, MAX_LEN, REC_FILE, TITLE_MAX};
use lichen_sdk::abi::manifest::{told_services, VERSION_MAX};
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::abi::svc::proc::NAME_MAX;
use lichen_sdk::fs::{FileId, Fs};
use lichen_sdk::pkginstall::{PkgStatus, PUBLISHERS_MAX};
use lichen_sdk::secret::Secret;
use lichen_sdk::system::{clip, System};
use lichen_sdk::{Error, Os};

/// How many apps the page shows: all that Home can list and many more (#975).
pub const MAX_APPS: usize = 4 * lichen_home::apps::MAX_APPS;
// A core app's heap is what its 64 KiB data place leaves beside the stack, whatever its manifest asks for: the list is
// one small block, made once and read into again.
const _: () = assert!(core::mem::size_of::<App>() * (MAX_APPS + 1) <= 16 * 1024);
/// The volume's `/apps` as the fs service names it (#891): it maps only paths under `/sd`.
const APPS_DIR: &str = "/sd/apps";
const PATH_CAP: usize = 9 + NAME_MAX + 1 + 8;

/// `/sd/apps/<id>/<file>` into `buf`. EINVAL for an id that is no one path component.
fn app_path<'a>(id: &str, file: &str, buf: &'a mut [u8; PATH_CAP]) -> Result<&'a str, Error> {
    const MOUNT: &[u8] = b"/sd";
    buf[..MOUNT.len()].copy_from_slice(MOUNT);
    let n = apprec::path(id, file, &mut buf[MOUNT.len()..]).ok_or(Error::INVAL)?;
    core::str::from_utf8(&buf[..MOUNT.len() + n]).map_err(|_| Error::INVAL)
}

/// The card is there and mounted, else why not (R5, R11): NODEV no card, IO a card that cannot be read, NOSYS no answer.
/// Asked first, because the volume's own errors do not tell an empty card from an absent one.
fn card_ready<O: Os>(fs: Option<&mut Fs<O>>) -> Result<(), Error> {
    match fs.ok_or(Error::NOSYS)?.card() {
        Ok(c) if !c.present => Err(Error::NODEV),
        Ok(c) if !c.mounted => Err(Error::IO),
        Ok(_) => Ok(()),
        Err(_) => Err(Error::NOSYS),
    }
}

/// Text of at most `N` bytes, cut at a character boundary: an `App` is kept small.
#[derive(Clone, Copy)]
pub struct Short<const N: usize> {
    buf: [u8; N],
    len: u8,
}

impl<const N: usize> Short<N> {
    pub fn new(s: &str) -> Self {
        let s = clip(s, N);
        let mut buf = [0; N];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        Short { buf, len: s.len() as u8 }
    }
    pub fn as_str(&self) -> &str {
        // copied whole from a `&str`, cut at a character boundary
        core::str::from_utf8(&self.buf[..usize::from(self.len)]).unwrap_or("")
    }
}

/// What is known of the rights of an app copied by hand, which has no record to say them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ByHand {
    /// Not asked yet, or an app with a record.
    Unread,
    /// Its ELF said what it asks for: `caps`, `services`, `heap` and `shm` are that.
    Read,
    Unreadable,
}

/// One installed app as the page shows it.
#[derive(Clone, Copy)]
pub struct App {
    pub id: Short<NAME_MAX>,
    /// The record's title, else the id.
    pub title: Short<TITLE_MAX>,
    pub health: Health,
    /// Empty for an app with no readable record.
    pub version: Short<VERSION_MAX>,
    pub publisher: Option<[u8; ID_LEN]>,
    /// The capability bits granted at install (`abi::manifest::cap`).
    pub caps: u32,
    /// The services granted that give something without a capability (`told_services`).
    pub services: u32,
    /// The memory granted in bytes: the heap block if it has one.
    pub heap: u32,
    pub shm: u32,
    pub by_hand: ByHand,
}

pub(crate) fn line(s: &str) -> Line {
    let mut l = Line::new();
    let _ = core::fmt::Write::write_str(&mut l, s);
    l
}

impl App {
    /// The app `id` whose record file held `rec` (None: no record, placed by hand) and whose ELF is there (`elf`). None
    /// when it is no app: a removed one (its tombstone), or a directory a remove left empty. Undecodable bytes are a
    /// damaged record.
    pub fn from_record(id: &str, rec: Option<&[u8]>, elf: bool) -> Option<App> {
        let mut a = App {
            id: Short::new(id),
            title: Short::new(id),
            health: Health::Unregistered,
            version: Short::new(""),
            publisher: None,
            caps: 0,
            services: 0,
            heap: 0,
            shm: 0,
            by_hand: ByHand::Unread,
        };
        let Some(bytes) = rec else { return elf.then_some(a) };
        let Ok(r) = AppRecord::decode(bytes) else {
            a.health = Health::BadRecord;
            return Some(a);
        };
        a.health = match r.phase {
            Phase::Installed if elf => Health::Ready,
            Phase::Installed => Health::Dangling,
            Phase::Installing => Health::Torn,
            Phase::Removed => return None,
        };
        if !r.title.is_empty() {
            a.title = Short::new(r.title);
        }
        a.version = Short::new(r.version);
        a.publisher = Some(r.publisher);
        (a.caps, a.shm) = (r.grants.caps, r.grants.limits.shm_max);
        a.services = told_services(r.grants.services, a.caps);
        a.heap = r.grants.heap_block.max(r.grants.limits.heap_max);
        Some(a)
    }
}

pub trait Platform {
    /// The installed apps into the empty `out`: at most `MAX_APPS`, and one more when there are more, so a list of that
    /// capacity never grows. A card with no `/sd/apps` yet has none.
    fn list(&mut self, out: &mut Vec<App>) -> Result<(), Error>;
    /// Fill in what an app copied by hand asks for (`App::by_hand`), when its details are opened.
    fn ask(&mut self, a: &mut App);
    fn remove(&mut self, id: &str) -> Result<(), Error>;
}

/// The real platform over the SDK's fs client; a system app's fs policy covers `/apps`.
pub struct SdkPlatform<O: Os> {
    fs: Option<Fs<O>>,
    /// None where there is no secret service: no app can have kept anything there.
    secrets: Option<Secret<O>>,
}

impl<O: Os> SdkPlatform<O> {
    pub fn connect(os: O) -> Self {
        SdkPlatform { fs: Fs::connect(os).ok(), secrets: Secret::connect(os).ok() }
    }
}

impl<O: Os> SdkPlatform<O> {
    /// The record file of `id` into `buf`: its length, None when there is none. One too long to be a record reads as
    /// `Some(0)`, which no decode accepts.
    fn record(&mut self, id: &str, buf: &mut [u8; MAX_LEN]) -> Result<Option<usize>, Error> {
        let mut p = [0u8; PATH_CAP];
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        match fs.read_file(app_path(id, REC_FILE, &mut p)?, buf) {
            Ok(n) => Ok(Some(n)),
            Err(Error::TOO_BIG) => Ok(Some(0)),
            Err(Error::NOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl<O: Os> SdkPlatform<O> {
    fn read_apps(&mut self, dir: FileId, out: &mut Vec<App>) -> Result<(), Error> {
        // one past the end says that there are more
        while out.len() <= MAX_APPS {
            let Some(e) = self.fs.as_mut().ok_or(Error::NODEV)?.read_dir(dir)? else { break };
            if e.kind != FileKind::Dir || e.truncated {
                continue;
            }
            let mut buf = [0u8; MAX_LEN];
            // a name no record path can be made of (too long) is no app of ours
            let Ok(n) = self.record(e.name(), &mut buf) else { continue };
            let mut p = [0u8; PATH_CAP];
            let path = app_path(e.name(), ELF_FILE, &mut p)?;
            let elf = match self.fs.as_mut().ok_or(Error::NODEV)?.stat(path) {
                Ok(_) => true,
                Err(Error::NOENT) => false,
                Err(err) => return Err(err),
            };
            out.extend(App::from_record(e.name(), n.map(|n| &buf[..n]), elf));
        }
        Ok(())
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn list(&mut self, out: &mut Vec<App>) -> Result<(), Error> {
        card_ready(self.fs.as_mut())?;
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        let dir = match fs.open(APPS_DIR, open::READ | open::DIR) {
            Ok(d) => d,
            Err(Error::NOENT) => return Ok(()),
            Err(e) => return Err(e),
        };
        // closed on every way out
        let read = self.read_apps(dir, out);
        let _ = self.fs.as_mut().ok_or(Error::NODEV)?.close(dir);
        read
    }

    fn ask(&mut self, a: &mut App) {
        a.by_hand = ByHand::Unreadable;
        let mut p = [0u8; PATH_CAP];
        let (Ok(path), Some(fs)) = (app_path(a.id.as_str(), ELF_FILE, &mut p), self.fs.as_mut()) else { return };
        let Ok(f) = fs.open(path, open::READ) else { return };
        if let Some(m) = elfask::asked(fs, f) {
            (a.caps, a.heap, a.shm) = (m.caps, m.heap, m.shm);
            (a.services, a.by_hand) = (told_services(m.services, m.caps), ByHand::Read);
        }
        let _ = fs.close(f);
    }

    /// What the app kept in the secret service goes first (#772: a remove that then fails can be run again, one that
    /// left secrets behind could not be noticed). Then the tombstone (the version floor stays, `apprec` module doc), then the ELF. A record that does not decode is
    /// refused (only the dev console's `pkg app forget` clears it); an app placed by hand only loses its ELF. The page
    /// cannot know whether another launcher runs the app: removing its file does not touch the process, which holds its
    /// image in memory. Data under `/data/<id>` is kept.
    fn remove(&mut self, id: &str) -> Result<(), Error> {
        let (mut buf, mut p) = ([0u8; MAX_LEN], [0u8; PATH_CAP]);
        if let Some(s) = &mut self.secrets {
            s.purge_app(id)?;
        }
        if let Some(n) = self.record(id, &mut buf)? {
            let old = AppRecord::decode(&buf[..n]).map_err(|_| Error::INVAL)?;
            if old.phase != Phase::Removed {
                let mut out = [0u8; MAX_LEN];
                let len = apprec::removed(&old).encode(&mut out).map_err(|_| Error::INVAL)?;
                let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
                // written in place: a cut here leaves a record nothing decodes, which refuses the app and every install
                // over it until the dev console clears it, so the floor is never lost quietly
                fs.write_file(app_path(id, REC_FILE, &mut p)?, &out[..len])?;
            }
        }
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        match fs.remove(app_path(id, ELF_FILE, &mut p)?) {
            Ok(()) | Err(Error::NOENT) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// How many packages the install page shows: as many as the page of installed apps.
pub const MAX_PACKAGES: usize = MAX_APPS;
/// An app's id, which is the name of its folder on the card.
pub type AppId = Short<NAME_MAX>;
/// A publisher id as the pages show it.
pub type PublisherId = [u8; lichen_sdk::abi::svc::pkginstall::ID_LEN];

/// What the install page reads and asks of the kernel: the packages on the card and the install job. Nothing here
/// answers the trust question: that is the kernel's own key scan, so there is no method for it (#864).
pub trait Installer {
    /// The app ids whose `/apps/<id>/app.pkg` is on the card: at most `MAX_PACKAGES`, and one more when there are more.
    fn packages(&mut self) -> Result<Vec<AppId>, Error>;
    /// Start installing `id`'s package; Ok only means it started.
    fn install(&mut self, id: &str) -> Result<(), Error>;
    fn status(&mut self) -> Result<PkgStatus, Error>;
    /// Whether `id` is installed now (its ELF is on the card): the install then is an update.
    fn installed(&mut self, id: &str) -> bool;
}

/// The trusted publishers: list and revoke. There is no way to add one here.
pub trait Trust {
    /// At most `PUBLISHERS_MAX` ids.
    fn list(&mut self) -> Result<Vec<PublisherId>, Error>;
    fn revoke(&mut self, id: PublisherId) -> Result<(), Error>;
}

/// The three platforms of the Apps app, made when a page opens and dropped when it closes.
pub trait Make {
    type Apps: Platform;
    type Install: Installer;
    type Trust: Trust;
    fn apps(&self) -> Self::Apps;
    fn install(&self) -> Self::Install;
    fn trust(&self) -> Self::Trust;
}

/// The real ones over the SDK.
pub struct SdkMake<O: Os>(pub O);

impl<O: Os> Make for SdkMake<O> {
    type Apps = SdkPlatform<O>;
    type Install = SdkSystem<O>;
    type Trust = SdkSystem<O>;
    fn apps(&self) -> SdkPlatform<O> {
        SdkPlatform::connect(self.0)
    }
    fn install(&self) -> SdkSystem<O> {
        SdkSystem::connect(self.0)
    }
    fn trust(&self) -> SdkSystem<O> {
        SdkSystem::connect(self.0)
    }
}

/// The system service's install and publisher calls, with the card's `/apps` for the package list.
pub struct SdkSystem<O: Os> {
    sys: Option<System<O>>,
    fs: Option<Fs<O>>,
}

impl<O: Os> SdkSystem<O> {
    pub fn connect(os: O) -> Self {
        SdkSystem { sys: System::connect(os).ok(), fs: Fs::connect(os).ok() }
    }
    fn sys(&mut self) -> Result<&mut System<O>, Error> {
        self.sys.as_mut().ok_or(Error::NODEV)
    }
}

fn read_packages<O: Os>(fs: &mut Fs<O>, dir: FileId, out: &mut Vec<AppId>) -> Result<(), Error> {
    while out.len() <= MAX_PACKAGES {
        let Some(e) = fs.read_dir(dir)? else { break };
        if e.kind != FileKind::Dir || e.truncated {
            continue;
        }
        let mut p = [0u8; PATH_CAP];
        let Ok(path) = app_path(e.name(), "app.pkg", &mut p) else { continue };
        if fs.stat(path).is_ok() {
            out.push(Short::new(e.name()));
        }
    }
    Ok(())
}

impl<O: Os> Installer for SdkSystem<O> {
    fn packages(&mut self) -> Result<Vec<AppId>, Error> {
        card_ready(self.fs.as_mut())?;
        let mut out = Vec::with_capacity(MAX_PACKAGES + 1); // about 4 KB, in one block
        let fs = self.fs.as_mut().ok_or(Error::NODEV)?;
        let dir = match fs.open(APPS_DIR, open::READ | open::DIR) {
            Ok(d) => d,
            Err(Error::NOENT) => return Ok(out),
            Err(e) => return Err(e),
        };
        let read = read_packages(fs, dir, &mut out);
        let _ = fs.close(dir);
        read.map(|()| out)
    }
    fn install(&mut self, id: &str) -> Result<(), Error> {
        self.sys()?.pkg_install(id)
    }
    fn status(&mut self) -> Result<PkgStatus, Error> {
        self.sys()?.pkg_status()
    }
    fn installed(&mut self, id: &str) -> bool {
        let mut p = [0u8; PATH_CAP];
        let Some(fs) = self.fs.as_mut() else { return false };
        app_path(id, ELF_FILE, &mut p).is_ok_and(|path| fs.stat(path).is_ok())
    }
}

impl<O: Os> Trust for SdkSystem<O> {
    fn list(&mut self) -> Result<Vec<PublisherId>, Error> {
        let mut out = Vec::new();
        let sys = self.sys()?;
        for index in 0..PUBLISHERS_MAX as u8 {
            match sys.publisher(index)? {
                (_, Some(id)) => out.push(id),
                (_, None) => break,
            }
        }
        Ok(out)
    }
    fn revoke(&mut self, id: PublisherId) -> Result<(), Error> {
        self.sys()?.publisher_revoke(id)
    }
}
