//! The packages on the card, as the install page lists them (#985): the folder `packages`, which a computer can write, and
//! the package beside an app in `/apps`, which the development console leaves. The kernel looks in the same order.
use crate::platform::{app_path, Short, APPS_DIR, MAX_APPS, PATH_CAP};
use alloc::vec::Vec;
use lichen_home::platform::launchable_name;
use lichen_sdk::abi::err;
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::abi::svc::proc::NAME_MAX;
use lichen_sdk::fs::{FileId, Fs};
use lichen_sdk::{Error, Os};

/// How many packages the install page shows: as many as the page of installed apps.
pub const MAX_PACKAGES: usize = MAX_APPS;
/// How many entries of one folder are looked at: what else a computer puts there must not hold the page up.
pub const MAX_ENTRIES: usize = 2000;
/// The FAT part's `packages` as the fs service names it.
const FOLDER: &str = "/sd/packages";
const EXT: &str = ".pkg";
/// The longest name a row has room for beside its value.
const SHOWN: usize = 44;
// one block of the app's small heap, as the list of apps
const _: () = assert!(core::mem::size_of::<Package>() * MAX_PACKAGES <= 16 * 1024);

/// One package file.
#[derive(Clone, Copy)]
pub struct Package {
    /// The app's id; for a file whose name cannot be an app's, that file name.
    pub name: Short<SHOWN>,
    /// The file is named as an app is: it can be installed.
    pub named: bool,
}

impl Package {
    pub fn app(id: &str) -> Package {
        Package { name: Short::new(id), named: true }
    }

    /// What the file `name` in the folder is: None for one that is no package. The FAT part does not tell capitals from
    /// small letters, so `CALC.PKG` is calc's. A name with a dot in front is a computer's own note beside the file.
    pub fn of_file(name: &str) -> Option<Package> {
        let (stem, ext) = name.split_at_checked(name.len().checked_sub(EXT.len())?)?;
        if !ext.eq_ignore_ascii_case(EXT) || name.starts_with('.') {
            return None;
        }
        let mut id = [0u8; NAME_MAX];
        let id = id.get_mut(..stem.len()).map(|b| {
            b.copy_from_slice(stem.as_bytes());
            b.make_ascii_lowercase();
            &*b
        });
        match id.and_then(|b| core::str::from_utf8(b).ok()).filter(|s| launchable_name(s)) {
            Some(id) => Some(Package::app(id)),
            None => Some(Package { name: Short::cut(name), named: false }),
        }
    }
}

/// The list, and whether there is more than it holds.
#[derive(Default)]
pub struct Packages {
    pub list: Vec<Package>,
    pub more: bool,
}

impl Packages {
    /// Adds `p`, an app that is listed already only once.
    pub fn add(&mut self, p: Package) {
        if p.named && self.list.iter().any(|q| q.named && q.name.as_str() == p.name.as_str()) {
            return;
        }
        if self.list.len() < MAX_PACKAGES {
            self.list.push(p);
        } else {
            self.more = true;
        }
    }
}

/// Every package on the card, the folder's first.
pub(crate) fn read<O: Os>(fs: &mut Fs<O>) -> Result<Packages, Error> {
    let mut out = Packages { list: Vec::with_capacity(MAX_PACKAGES), more: false }; // in one block
    for (path, beside_apps) in [(FOLDER, false), (APPS_DIR, true)] {
        let dir = match fs.open(path, open::READ | open::DIR) {
            Ok(d) => d,
            // no such folder, or a file with its name
            Err(Error::NOENT | Error(err::ENOTDIR)) => continue,
            Err(e) => return Err(e),
        };
        // closed on every way out
        let read = read_folder(fs, dir, beside_apps, &mut out);
        let _ = fs.close(dir);
        read?;
    }
    Ok(out)
}

fn read_folder<O: Os>(fs: &mut Fs<O>, dir: FileId, beside_apps: bool, out: &mut Packages) -> Result<(), Error> {
    for _ in 0..MAX_ENTRIES {
        if out.more {
            return Ok(());
        }
        let Some(e) = fs.read_dir(dir)? else { return Ok(()) };
        if e.truncated || (e.kind == FileKind::Dir) != beside_apps {
            continue;
        }
        if !beside_apps {
            Package::of_file(e.name()).into_iter().for_each(|p| out.add(p));
            continue;
        }
        let mut p = [0u8; PATH_CAP];
        let Ok(path) = app_path(e.name(), "app.pkg", &mut p) else { continue };
        if fs.stat(path).is_ok() {
            out.add(Package::app(e.name()));
        }
    }
    out.more = true;
    Ok(())
}
