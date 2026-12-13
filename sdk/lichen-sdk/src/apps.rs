//! Installed apps (#640, #864): what is on the card under `/apps/<id>/`, in what state, with which grants, and the
//! launch, terminate and remove a launcher (Home) or Settings page offers on top. A thin layer over `Fs` and `Proc`:
//! the record format and every decision are `lichen_abi::apprec`, shared with the kernel's install.
//!
//! Installing is not here: a package passes the kernel's signature check on its way to the card (the console's `fs put`
//! of `app.pkg`), and an app never writes a record itself. The record is display data (`apprec` module doc); the
//! launch cuts the real caps from the ELF's own manifest.
use crate::abi::apprec::{self, AppRecord, Health, RecFile, RemoveRefusal, ELF_FILE, MAX_LEN, REC_FILE};
use crate::abi::svc::fs::{open, FileKind};
use crate::abi::svc::proc::NAME_MAX;
use crate::fs::Fs;
use crate::os::{Error, Os, Result};
use crate::proc::{Proc, Status};

/// The card as the fs service names it: what the kernel's volume path `/apps/...` (`apprec::path`) is to a client.
const MOUNT: &str = "/sd";
const APPS: &str = "/sd/apps";
const PATH_CAP: usize = MOUNT.len() + 6 + NAME_MAX + 1 + 8;

/// One installed (or half-installed) app, owned: its id, the health, and the record bytes when there are some.
#[derive(Clone, Copy, Debug)]
pub struct AppInfo {
    id: [u8; NAME_MAX],
    id_len: u8,
    pub health: Health,
    rec: [u8; MAX_LEN],
    rec_len: u8,
    /// The record file exists but is too long to be one (`MAX_LEN`): kept apart because no bytes are held for it.
    oversize: bool,
}

impl AppInfo {
    const EMPTY: AppInfo = AppInfo {
        id: [0; NAME_MAX],
        id_len: 0,
        health: Health::Absent,
        rec: [0; MAX_LEN],
        rec_len: 0,
        oversize: false,
    };
    pub fn id(&self) -> &str {
        core::str::from_utf8(&self.id[..self.id_len as usize]).unwrap_or("")
    }
    /// The record (publisher, versions, title, grants), None for an unregistered app or an unreadable record.
    pub fn record(&self) -> Option<AppRecord<'_>> {
        AppRecord::decode(&self.rec[..self.rec_len as usize]).ok()
    }
    fn rec_bytes(&self) -> Option<&[u8]> {
        (self.rec_len > 0 || self.oversize).then(|| &self.rec[..self.rec_len as usize])
    }
}

impl Default for AppInfo {
    fn default() -> Self {
        Self::EMPTY
    }
}

fn path<'a>(id: &str, file: &str, buf: &'a mut [u8; PATH_CAP]) -> Result<&'a str> {
    let m = MOUNT.len();
    buf[..m].copy_from_slice(MOUNT.as_bytes());
    let n = apprec::path(id, file, &mut buf[m..]).ok_or(Error::INVAL)?;
    core::str::from_utf8(&buf[..m + n]).map_err(|_| Error::INVAL)
}

/// The state of app `id`. ENOENT when there is neither a record nor an ELF.
pub fn info<O: Os>(fs: &mut Fs<O>, id: &str) -> Result<AppInfo> {
    let mut buf = [0u8; PATH_CAP];
    let mut me = AppInfo::EMPTY;
    let n = id.len();
    me.id.get_mut(..n).ok_or(Error::NAMETOOLONG)?.copy_from_slice(id.as_bytes());
    me.id_len = n as u8;
    let elf = match fs.stat(path(id, ELF_FILE, &mut buf)?) {
        Ok(s) if s.kind == FileKind::File => Some(u32::try_from(s.size).unwrap_or(u32::MAX)),
        Ok(_) | Err(Error::NOENT) => None,
        Err(e) => return Err(e),
    };
    match fs.read_file(path(id, REC_FILE, &mut buf)?, &mut me.rec) {
        Ok(len) => me.rec_len = len as u8,
        // a record too long to be one is a bad record, as for the kernel (it refuses to launch it); a missing file is none
        Err(Error::TOO_BIG) => me.oversize = true,
        Err(Error::NOENT) => {}
        Err(e) => return Err(e),
    }
    let decoded = me.record();
    let file = match (&decoded, me.rec_bytes()) {
        (Some(r), _) => RecFile::Ok(r),
        (None, Some(_)) => RecFile::Bad,
        (None, None) => RecFile::None,
    };
    me.health = apprec::health(file, elf);
    if me.health == Health::Absent {
        return Err(Error::NOENT);
    }
    Ok(me)
}

/// Fills `out` with the apps under `/apps` and returns how many (more than `out` holds are left out).
pub fn list<O: Os>(fs: &mut Fs<O>, out: &mut [AppInfo]) -> Result<usize> {
    let dir = fs.open(APPS, open::READ | open::DIR)?;
    let mut n = 0;
    let r = loop {
        let entry = match fs.read_dir(dir) {
            Ok(Some(e)) => e,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        if n == out.len() {
            break Ok(());
        }
        if entry.kind != FileKind::Dir || entry.truncated {
            continue;
        }
        match info(fs, entry.name()) {
            // a tombstone only holds a floor: the app is gone
            Ok(i) if i.health == Health::Removed => {}
            Ok(i) => {
                out[n] = i;
                n += 1;
            }
            Err(Error::NOENT | Error::INVAL | Error::NAMETOOLONG) => {}
            Err(e) => break Err(e),
        }
    };
    let _ = fs.close(dir);
    r.map(|()| n)
}

/// Starts app `id`; refuses one that is torn or dangling (an interrupted install: reinstall first) with BUSY.
pub fn launch<O: Os>(fs: &mut Fs<O>, proc: &mut Proc<O>, id: &str) -> Result<u32> {
    match info(fs, id)?.health {
        Health::Ready | Health::Unregistered => proc.spawn(id, 0),
        Health::Torn | Health::Dangling | Health::BadRecord | Health::Removed | Health::Absent => Err(Error::BUSY),
    }
}

/// Ends the process `pid` and reaps it.
pub fn terminate<O: Os>(proc: &mut Proc<O>, pid: u32) -> Result<Status> {
    proc.stop(pid)
}

/// Removes app `id`: first the record written again as a tombstone (the version floor stays, `apprec` module doc), then
/// the ELF. `running` is the caller's own knowledge of whether it still has the app's process (a running app is BUSY:
/// end it first). A record that does not decode is refused (INVAL: only the dev console's `pkg app forget` clears it);
/// an app with no record (placed by hand) only loses its ELF. Data under `/data/<id>` is not touched.
pub fn remove<O: Os>(fs: &mut Fs<O>, id: &str, running: bool) -> Result<()> {
    apprec::may_remove(running).map_err(|RemoveRefusal::Running| Error::BUSY)?;
    let mut buf = [0u8; PATH_CAP];
    let me = match info(fs, id) {
        Ok(i) => Some(i),
        Err(Error::NOENT) => None,
        Err(e) => return Err(e),
    };
    if let Some(me) = me {
        if me.health == Health::BadRecord {
            return Err(Error::INVAL);
        }
        if let Some(old) = me.record().filter(|r| r.phase != apprec::Phase::Removed) {
            let mut out = [0u8; MAX_LEN];
            let n = apprec::removed(&old).encode(&mut out).map_err(|_| Error::INVAL)?;
            fs.save_atomic(path(id, REC_FILE, &mut buf)?, &out[..n])?;
        }
    }
    match fs.remove(path(id, ELF_FILE, &mut buf)?) {
        Ok(()) | Err(Error::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
