//! The installed-app record (#640, #864): `/apps/<id>/app.rec`, written by the install next to `/apps/<id>/app.elf`.
//! Pure data and decisions; the kernel's install and the SDK's `apps` client share this one definition.
//!
//! # What the record is
//! The install's own account of one app: who published it (the id of the trusted key that signed the package), which
//! version, the ELF's length and SHA-256 as signed, and the grants shown to the owner at install (caps cut to the SD
//! ceiling, services, quotas). It is display and policy data, never authority: what an app may do is still its manifest
//! cut to `SD_CEILING` at every launch. The trailing CRC-32 only catches a torn or corrupt write; it is not a signature,
//! so a process that can write `/apps` can forge a record (the fs service's path policy is the guard there).
//!
//! # Rollback-safe update
//! One install is three writes, in this order, each its own storage job: (1) the record with phase `Installing` and the
//! version floor unchanged, (2) the ELF, (3) the record with phase `Installed`. A power cut leaves either the old pair
//! (cut before 2 completes the ELF: the record says `Installing`, so the app is `Torn`, never launched as the old
//! version) or the new pair. A torn app is repaired by installing again at a version not below the floor. The floor is
//! the highest version ever committed; it only rises, so a signed older package can never replace a newer one.
//! A first install that is cut carries no floor (`"0"`: nothing was ever committed, so it bounds nothing).
//!
//! # Remove keeps the floor
//! Remove does not delete the record: it writes it again as a tombstone (`Phase::Removed`, the floor and the publisher
//! kept) and then deletes the ELF. Deleting the record would shed the floor, and a signed older package could then be
//! installed over a removed newer one. An install over a tombstone obeys the floor and the publisher like any update. A
//! cut between the two writes leaves a tombstone beside an ELF (`Torn`, never launched; removing again finishes it). Only the
//! dev console clears a tombstone (`pkg app forget`, or removing the file); nothing an app can call does.
use crate::manifest::{self, Limits, Manifest, Origin, VERSION_MAX};
use crate::svc::proc::NAME_MAX;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub const MAGIC: [u8; 4] = *b"LREC";
pub const FORMAT: u16 = 1;
pub const ID_LEN: usize = 8;
pub const TITLE_MAX: usize = 32;
/// The longest encoded record (the listing reads one in one fs call).
pub const MAX_LEN: usize = 4 + 2 + 1 + ID_LEN + 4 + 32 + 4 + 4 + 12 + 4 + 3 * 2 + VERSION_MAX * 2 + TITLE_MAX + 4;
/// `<id>` of `/apps/<id>/app.rec`'s sibling files.
pub const REC_FILE: &str = "app.rec";
pub const ELF_FILE: &str = "app.elf";

/// What the owner is shown at install and may read later: the manifest's asks cut as the launch will cut them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grants {
    /// `effective_caps(asked, Sd)`: only the bits an SD app can hold.
    pub caps: u32,
    /// `effective_services(asked, Sd)`.
    pub services: u32,
    pub limits: Limits,
    /// The heap block the grant costs (`manifest::heap_block`), 0 for the in-place default heap.
    pub heap_block: u32,
}

impl Grants {
    /// The grants an SD app with manifest `m` gets. Quotas come from `effective_limits` only (abi.md).
    pub fn of(m: &Manifest) -> Grants {
        let limits = manifest::effective_limits(m, Origin::Sd);
        Grants {
            caps: manifest::effective_caps(m.caps, Origin::Sd),
            services: manifest::effective_services(m.services, Origin::Sd),
            limits,
            heap_block: manifest::heap_block(limits.heap_max).unwrap_or(0),
        }
    }
    /// Caps the app asked for that the SD ceiling took away (shown as refused, never silently dropped).
    pub const fn refused_caps(asked: u32) -> u32 {
        asked & !manifest::cap::SD_CEILING
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Both files are the version in the record.
    Installed = 1,
    /// An install of `version` started and has not finished; the ELF may be old, new or half there.
    Installing = 2,
    /// The app was removed: no ELF, and the record stays so that the floor does.
    Removed = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppRecord<'a> {
    pub phase: Phase,
    pub publisher: [u8; ID_LEN],
    pub elf_len: u32,
    pub elf_sha256: [u8; 32],
    pub grants: Grants,
    /// The highest committed version (see the module doc).
    pub floor: &'a str,
    /// The version of the ELF this record describes (the one being installed while `Installing`).
    pub version: &'a str,
    pub title: &'a str,
}

fn crc32(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= u32::from(x);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

impl<'a> AppRecord<'a> {
    pub fn encode(&self, buf: &mut [u8]) -> WireResult<usize> {
        let mut w = Writer::new(buf);
        w.raw(&MAGIC)?;
        w.u16(FORMAT)?;
        w.u8(self.phase as u8)?;
        w.raw(&self.publisher)?;
        w.u32(self.elf_len)?;
        w.raw(&self.elf_sha256)?;
        w.u32(self.grants.caps)?;
        w.u32(self.grants.services)?;
        w.u32(self.grants.limits.heap_max)?;
        w.u32(self.grants.limits.shm_max)?;
        w.u16(self.grants.limits.handles)?;
        w.u16(self.grants.limits.cpu_permille)?;
        w.u32(self.grants.heap_block)?;
        w.str(self.floor, VERSION_MAX)?;
        w.str(self.version, VERSION_MAX)?;
        w.str(self.title, TITLE_MAX)?;
        let n = w.len();
        let crc = crc32(&buf[..n]);
        let mut w = Writer::new(&mut buf[n..]);
        w.u32(crc)?;
        Ok(n + 4)
    }

    /// Strict: magic, format, a known phase, strings within bounds, the CRC, nothing left over; versions that do not
    /// parse are refused here, so a record that decodes always compares.
    pub fn decode(b: &'a [u8]) -> WireResult<Self> {
        let body = b.len().checked_sub(4).ok_or(WireError::Short)?;
        let mut tail = Reader::new(&b[body..]);
        if crc32(&b[..body]) != tail.u32()? {
            return Err(WireError::BadValue);
        }
        let mut r = Reader::new(&b[..body]);
        if r.raw(4)? != MAGIC || r.u16()? != FORMAT {
            return Err(WireError::Header);
        }
        let phase = match r.u8()? {
            1 => Phase::Installed,
            2 => Phase::Installing,
            3 => Phase::Removed,
            _ => return Err(WireError::BadValue),
        };
        let mut publisher = [0u8; ID_LEN];
        publisher.copy_from_slice(r.raw(ID_LEN)?);
        let elf_len = r.u32()?;
        let mut elf_sha256 = [0u8; 32];
        elf_sha256.copy_from_slice(r.raw(32)?);
        let grants = Grants {
            caps: r.u32()?,
            services: r.u32()?,
            limits: Limits { heap_max: r.u32()?, shm_max: r.u32()?, handles: r.u16()?, cpu_permille: r.u16()? },
            heap_block: r.u32()?,
        };
        let rec = AppRecord {
            phase,
            publisher,
            elf_len,
            elf_sha256,
            grants,
            floor: r.str(VERSION_MAX)?,
            version: r.str(VERSION_MAX)?,
            title: r.str(TITLE_MAX)?,
        };
        r.finish()?;
        if Version::parse(rec.floor).is_none() || Version::parse(rec.version).is_none() {
            return Err(WireError::BadValue);
        }
        Ok(rec)
    }
}

/// A dotted decimal version, one to four components, compared numerically with missing components as zero
/// (`1.2` = `1.2.0`). Anything else (a suffix, an empty component, a leading zero, more than 9 digits) does not parse:
/// the install refuses it rather than comparing it leniently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 4]);

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let mut v = [0u32; 4];
        for (n, part) in s.split('.').enumerate() {
            let slot = v.get_mut(n)?;
            let d = part.as_bytes();
            let plain = !d.is_empty() && d.len() <= 9 && d.iter().all(u8::is_ascii_digit);
            if !plain || (d.len() > 1 && d[0] == b'0') {
                return None;
            }
            *slot = part.parse().ok()?;
        }
        Some(Version(v))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// No record: a new app.
    Install,
    /// A newer version over a committed one.
    Update,
    /// Finishing an install that was cut (the record says `Installing`).
    Repair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The new or the recorded version does not parse.
    BadVersion,
    /// Below the floor.
    Downgrade,
    /// The committed version again (nothing to do).
    SameVersion,
    /// Another publisher's key signed this one: a name is not transferable by an update.
    PublisherChanged,
}

impl Refusal {
    pub const fn name(self) -> &'static str {
        match self {
            Refusal::BadVersion => "pkg_version",
            Refusal::Downgrade => "pkg_downgrade",
            Refusal::SameVersion => "pkg_same_version",
            Refusal::PublisherChanged => "pkg_publisher",
        }
    }
}

/// Whether a verified package (`publisher`, `version`) may be installed over what `old` records (None: nothing).
pub fn decide(old: Option<&AppRecord>, publisher: &[u8; ID_LEN], version: &str) -> Result<Action, Refusal> {
    let new = Version::parse(version).ok_or(Refusal::BadVersion)?;
    let Some(old) = old else { return Ok(Action::Install) };
    if old.publisher != *publisher {
        return Err(Refusal::PublisherChanged);
    }
    let floor = Version::parse(old.floor).ok_or(Refusal::BadVersion)?;
    if new < floor {
        return Err(Refusal::Downgrade);
    }
    match old.phase {
        Phase::Installing => Ok(Action::Repair),
        // gone, but its floor and publisher stay: the same version again is fine, an older one is not
        Phase::Removed => Ok(Action::Install),
        Phase::Installed if new == floor => Err(Refusal::SameVersion),
        Phase::Installed => Ok(Action::Update),
    }
}

/// The record an install writes first (step 1): the attempted version, the floor unchanged.
/// The floor is the previous record's, or `NO_FLOOR` for a first install: a floor that was never committed must not
/// refuse the repair of a cut install.
pub fn installing<'a>(old: Option<&AppRecord<'a>>, new: AppRecord<'a>) -> AppRecord<'a> {
    AppRecord { phase: Phase::Installing, floor: old.map_or(NO_FLOOR, |o| o.floor), ..new }
}

/// The floor of an app that has never had a committed version (compares below every version).
pub const NO_FLOOR: &str = "0";

/// The tombstone that remove writes first: the same record, `Removed`, floor and publisher kept.
pub fn removed<'a>(old: &AppRecord<'a>) -> AppRecord<'a> {
    AppRecord { phase: Phase::Removed, ..*old }
}

/// The record that commits (step 3): the floor becomes the new version.
pub fn committed<'a>(installing: &AppRecord<'a>) -> AppRecord<'a> {
    AppRecord { phase: Phase::Installed, floor: installing.version, ..*installing }
}

/// Where one app stands, from its record (if it decoded) and the ELF's length on the card (if the file is there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Record `Installed` and the ELF has the signed length.
    Ready,
    /// An install was cut, or the ELF's length is not the record's: reinstall.
    Torn,
    /// A record with no ELF (a cut remove, or the file was deleted).
    Dangling,
    /// An ELF with no usable record: placed by hand (the dev console), no publisher, no floor.
    Unregistered,
    /// A record file that does not decode (corrupt or oversize): the kernel refuses to launch it, so it is not offered.
    BadRecord,
    /// Removed: the tombstone holds the floor.
    Removed,
    /// Neither.
    Absent,
}

/// The record file as the reader found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecFile<'a, 'r> {
    None,
    /// There is a file and it does not decode.
    Bad,
    Ok(&'r AppRecord<'a>),
}

pub fn health(rec: RecFile<'_, '_>, elf_len: Option<u32>) -> Health {
    match (rec, elf_len) {
        (RecFile::None, None) => Health::Absent,
        (RecFile::None, Some(_)) => Health::Unregistered,
        (RecFile::Bad, _) => Health::BadRecord,
        (RecFile::Ok(r), None) if r.phase == Phase::Removed => Health::Removed,
        (RecFile::Ok(_), None) => Health::Dangling,
        (RecFile::Ok(r), Some(n)) if r.phase == Phase::Installed && r.elf_len == n => Health::Ready,
        (RecFile::Ok(_), Some(_)) => Health::Torn,
    }
}

/// Which file a step touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Rec,
    Elf,
}

/// Remove's order (see the module doc): the tombstone record, then the ELF.
pub const REMOVE_ORDER: [Part; 2] = [Part::Rec, Part::Elf];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveRefusal {
    /// The app is running: end it first (KILL), a remove never pulls memory out from under a process.
    Running,
}

pub const fn may_remove(running: bool) -> Result<(), RemoveRefusal> {
    if running {
        Err(RemoveRefusal::Running)
    } else {
        Ok(())
    }
}

/// `/apps/<id>/<file>` into `out`; None when it does not fit.
pub fn path(id: &str, file: &str, out: &mut [u8]) -> Option<usize> {
    if id.is_empty() || id.len() > NAME_MAX || id.contains('/') {
        return None;
    }
    let mut n = 0;
    for part in ["/apps/", id, "/", file] {
        out.get_mut(n..n + part.len())?.copy_from_slice(part.as_bytes());
        n += part.len();
    }
    Some(n)
}

#[cfg(test)]
mod tests;
