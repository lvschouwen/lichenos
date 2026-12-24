//! The settings store (#757): a CRC'd, power-cut-safe A/B log in the `SETTINGS` place of sysdata (`sysdata`, two
//! 4 KB sectors). Hardware-free: the kernel hands it a `Flash` window over the place, the tests a `nor::Nor` model.
//!
//! One sector is active: the valid header with the higher seq (sector 0 on a tie). A SET appends one record to the
//! active sector, or, when the append does not fit or the tail is not clean, compacts: it erases the other sector,
//! copies the live records and the new one, verifies each, and writes the other sector's header (seq + 1) last. A cut
//! anywhere before that header leaves the old sector in force; a torn append leaves a record whose CRC fails, which
//! ends the scan, and the dirty tail sends the next SET to a compaction. So after a power cut every key reads the
//! value of its last completed SET, or of the SET the cut interrupted, never anything else.
//!
//! **A store can tell that it is damaged** ([`Settings::damaged`]): the active sector's tail is not clean (a record
//! that no longer checks ends the log, and what it and its successors held is gone), or a header is neither valid nor
//! erased while a sector has the magic or a record of this store stands behind it (the magic itself was damaged, #955;
//! without either the sectors were never this store's). A torn append reads the same; a cut compaction does not, its
//! header is still erased. The next SET, even one that changes nothing, then compacts into the other sector.
//!
//! Sector layout (little-endian): a 16-byte header, then records back to back, then 0xFF to the end.
//!
//! | header off | size | field                                  |
//! |------------|------|----------------------------------------|
//! | 0          | 4    | magic `LSET`                           |
//! | 4          | 4    | seq                                    |
//! | 8          | 1    | version (1)                            |
//! | 9          | 3    | reserved, 0                            |
//! | 12         | 4    | crc32 (zlib, `c6rom::crc32`) of 0..12  |
//!
//! A record: klen u8 (1..=`KEY_MAX`), vlen u8 (0..=`VALUE_MAX`), the key, the value, crc32 of everything before it.
//! An empty value deletes the key. The scan never trusts the lengths of a record whose CRC fails.
//!
//! RAM: an index of at most `KEYS` live keys (offset and hash, 256 bytes); GET and SET read the flash through it.
use crate::c6rom::crc32;
use crate::nor::{Nor, SECTOR as SECTOR_BYTES};
use lichen_abi::svc::system::{KEY_MAX, VALUE_MAX};

pub const SECTOR: u32 = SECTOR_BYTES as u32;
/// "LSET", little endian.
pub const MAGIC: u32 = 0x5445_534C;
pub const VERSION: u8 = 1;
const HEADER: u32 = 16;
/// Distinct live keys the store holds; a SET of one more is `NoSpace`.
pub const KEYS: usize = 32;
/// The longest record.
pub const REC_MAX: usize = 2 + KEY_MAX + VALUE_MAX + 4;
/// Read-back and scan chunk.
const CHUNK: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The driver refused or failed (out of the window, timeout, power gone).
    Flash,
    /// A read-back did not show what was written, or a record the index names no longer checks.
    Verify,
    /// The live keys and the new value do not fit one sector, or `KEYS` keys are live.
    NoSpace,
    /// Not 1..=`KEY_MAX` bytes of `[a-z0-9._-]`.
    BadKey,
    /// A value over `VALUE_MAX` bytes.
    TooLong,
}

/// The place's two sectors, offsets relative to its start (0..2 * `SECTOR`). NOR semantics: an erase sets a sector to
/// 0xFF, a program only clears bits.
pub trait Flash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Error>;
    fn erase(&mut self, offset: u32) -> Result<(), Error>;
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), Error>;
}

impl Flash for Nor<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        Nor::read(self, offset, buf).map_err(|_| Error::Flash)
    }
    fn erase(&mut self, offset: u32) -> Result<(), Error> {
        self.erase_sector(offset).map_err(|_| Error::Flash)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), Error> {
        Nor::program(self, offset, data).map_err(|_| Error::Flash)
    }
}

/// Keys are lower-case names: `display.brightness`, `net.wifi.psk`.
pub fn valid_key(key: &str) -> bool {
    (1..=KEY_MAX).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

/// FNV-1a: the index compares hashes before it reads a key back.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn hash(key: &[u8]) -> u32 {
    key.iter().fold(0x811C_9DC5u32, |h, &b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn encode(key: &[u8], value: &[u8], out: &mut [u8; REC_MAX]) -> usize {
    let body = 2 + key.len() + value.len();
    out[0] = key.len() as u8;
    out[1] = value.len() as u8;
    out[2..2 + key.len()].copy_from_slice(key);
    out[2 + key.len()..body].copy_from_slice(value);
    let crc = crc32(0, &out[..body]);
    out[body..body + 4].copy_from_slice(&crc.to_le_bytes());
    body + 4
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn header_bytes(seq: u32) -> [u8; HEADER as usize] {
    let mut h = [0u8; HEADER as usize];
    h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&seq.to_le_bytes());
    h[8] = VERSION;
    let crc = crc32(0, &h[..12]);
    h[12..16].copy_from_slice(&crc.to_le_bytes());
    h
}

/// What a sector's header says.
#[derive(Clone, Copy)]
struct Header {
    /// None for an erased, torn or foreign one.
    seq: Option<u32>,
    magic: bool,
    /// Neither valid nor erased.
    bad: bool,
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn header(f: &mut impl Flash, s: u32) -> Result<Header, Error> {
    let mut h = [0u8; HEADER as usize];
    f.read(s * SECTOR, &mut h)?;
    let w = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    let ok = w(0) == MAGIC && h[8] == VERSION && h[9..12] == [0; 3] && w(12) == crc32(0, &h[..12]);
    let bad = !ok && h != [0xFF; HEADER as usize];
    Ok(Header { seq: ok.then(|| w(4)), magic: w(0) == MAGIC, bad })
}

/// The record at `at` (absolute in the window, `pos` inside its sector) into `rec`: its length, or None where the log
/// ends (erased, torn, foreign or past the sector).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn read_record(f: &mut impl Flash, base: u32, pos: u32, rec: &mut [u8; REC_MAX]) -> Result<Option<usize>, Error> {
    if pos + 6 > SECTOR {
        return Ok(None);
    }
    f.read(base + pos, &mut rec[..2])?;
    let (k, v) = (rec[0] as usize, rec[1] as usize);
    if k == 0 || k > KEY_MAX || v > VALUE_MAX {
        return Ok(None);
    }
    let n = 2 + k + v + 4;
    if pos + n as u32 > SECTOR {
        return Ok(None);
    }
    f.read(base + pos, &mut rec[..n])?;
    let crc = u32::from_le_bytes([rec[n - 4], rec[n - 3], rec[n - 2], rec[n - 1]]);
    Ok((crc == crc32(0, &rec[..n - 4])).then_some(n))
}

/// Does a record of this store stand right behind the header of the sector at `base`?
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn first_record(f: &mut impl Flash, base: u32) -> Result<bool, Error> {
    let mut rec = [0u8; REC_MAX];
    Ok(read_record(f, base, HEADER, &mut rec)?.is_some())
}

/// Program `data` at `at` and read it back.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn write_verified(f: &mut impl Flash, at: u32, data: &[u8]) -> Result<(), Error> {
    f.program(at, data)?;
    let mut b = [0u8; CHUNK];
    for (i, want) in data.chunks(CHUNK).enumerate() {
        f.read(at + (i * CHUNK) as u32, &mut b[..want.len()])?;
        if b[..want.len()] != *want {
            return Err(Error::Verify);
        }
    }
    Ok(())
}

/// Whether `[from, to)` is all 0xFF.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn erased(f: &mut impl Flash, from: u32, to: u32) -> Result<bool, Error> {
    let mut b = [0u8; CHUNK];
    let mut at = from;
    while at < to {
        let n = ((to - at) as usize).min(CHUNK);
        f.read(at, &mut b[..n])?;
        if b[..n].iter().any(|&x| x != 0xFF) {
            return Ok(false);
        }
        at += n as u32;
    }
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// The record's offset in the active sector.
    off: u16,
    hash: u32,
}

const NO_ENTRY: Entry = Entry { off: 0, hash: 0 };

/// The open store: which sector is in force, where the next append goes, and the live keys.
#[derive(Debug, Clone)]
pub struct Settings {
    active: Option<u32>,
    seq: u32,
    end: u32,
    /// Everything from `end` to the sector's end is 0xFF: an append may go there.
    clean: bool,
    damaged: bool,
    n: usize,
    idx: [Entry; KEYS],
}

impl Settings {
    /// The store as the flash holds it. Two foreign or erased sectors are an empty store (the first SET erases).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn open(f: &mut impl Flash) -> Result<Settings, Error> {
        let mut s =
            Settings { active: None, seq: 0, end: HEADER, clean: false, damaged: false, n: 0, idx: [NO_ENTRY; KEYS] };
        let headers = (header(f, 0)?, header(f, 1)?);
        let ours = headers.0.magic || headers.1.magic;
        s.damaged =
            headers.0.bad && (ours || first_record(f, 0)?) || headers.1.bad && (ours || first_record(f, SECTOR)?);
        let cur = match (headers.0.seq, headers.1.seq) {
            (Some(a), Some(b)) if b > a => Some((1, b)),
            (Some(a), _) => Some((0, a)),
            (None, Some(b)) => Some((1, b)),
            (None, None) => None,
        };
        if let Some((sector, seq)) = cur {
            s.active = Some(sector);
            s.seq = seq;
            s.scan(f)?;
            s.damaged |= !s.clean;
        }
        Ok(s)
    }

    fn base(&self) -> u32 {
        self.active.unwrap_or(0) * SECTOR
    }

    /// Index every record of the active sector up to the first that does not check.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn scan(&mut self, f: &mut impl Flash) -> Result<(), Error> {
        let base = self.base();
        let mut rec = [0u8; REC_MAX];
        let mut pos = HEADER;
        while let Some(n) = read_record(f, base, pos, &mut rec)? {
            let key = &rec[2..2 + rec[0] as usize];
            let h = hash(key);
            let found = self.find(f, key, h)?;
            // More than KEYS live keys never come from this writer; the extra ones stay unindexed.
            self.apply(found, pos, h, rec[1] == 0);
            pos += n as u32;
        }
        self.end = pos;
        self.clean = erased(f, base + pos, base + SECTOR)?;
        Ok(())
    }

    /// The index slot of `key`.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn find(&self, f: &mut impl Flash, key: &[u8], h: u32) -> Result<Option<usize>, Error> {
        let mut k = [0u8; 2 + KEY_MAX];
        for i in 0..self.n {
            if self.idx[i].hash != h {
                continue;
            }
            let at = self.base() + self.idx[i].off as u32;
            f.read(at, &mut k[..2 + key.len()])?;
            if k[0] as usize == key.len() && k[2..2 + key.len()] == *key {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// A record of `key` (hash `h`) now lives at `off`, or the key is gone (`deleted`).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn apply(&mut self, found: Option<usize>, off: u32, h: u32, deleted: bool) {
        match (found, deleted) {
            (Some(i), true) => {
                self.n -= 1;
                self.idx[i] = self.idx[self.n];
            }
            (Some(i), false) => self.idx[i].off = off as u16,
            (None, false) if self.n < KEYS => {
                self.idx[self.n] = Entry { off: off as u16, hash: h };
                self.n += 1;
            }
            _ => {}
        }
    }

    /// Whether the flash did not read back as this writer leaves it: a value may be older than the last SET, or gone.
    pub fn damaged(&self) -> bool {
        self.damaged
    }

    /// Live keys.
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// `key`'s value into `out`: its length, or None for a key that is not set.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn get(&self, f: &mut impl Flash, key: &str, out: &mut [u8; VALUE_MAX]) -> Result<Option<usize>, Error> {
        if !valid_key(key) {
            return Ok(None);
        }
        let Some(i) = self.find(f, key.as_bytes(), hash(key.as_bytes()))? else { return Ok(None) };
        let mut rec = [0u8; REC_MAX];
        read_record(f, self.base(), self.idx[i].off as u32, &mut rec)?.ok_or(Error::Verify)?;
        let (k, v) = (rec[0] as usize, rec[1] as usize);
        out[..v].copy_from_slice(&rec[2 + k..2 + k + v]);
        Ok(Some(v))
    }

    /// Set `key` to `value` (empty: delete it). Ok once the record is on the flash and read back; a SET that changes
    /// nothing writes nothing, unless the store is damaged.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn set(&mut self, f: &mut impl Flash, key: &str, value: &[u8]) -> Result<(), Error> {
        if !valid_key(key) {
            return Err(Error::BadKey);
        }
        if value.len() > VALUE_MAX {
            return Err(Error::TooLong);
        }
        let (k, h) = (key.as_bytes(), hash(key.as_bytes()));
        let found = self.find(f, k, h)?;
        let mut cur = [0u8; VALUE_MAX];
        let same = match found {
            Some(_) => self.get(f, key, &mut cur)?.is_some_and(|n| cur[..n] == *value),
            None => value.is_empty(),
        };
        if same && !self.damaged {
            return Ok(());
        }
        if found.is_none() && self.n == KEYS {
            return Err(Error::NoSpace);
        }
        let mut rec = [0u8; REC_MAX];
        let n = encode(k, value, &mut rec);
        if self.active.is_some() && self.clean && !self.damaged && self.end + n as u32 <= SECTOR {
            match write_verified(f, self.base() + self.end, &rec[..n]) {
                Ok(()) => {
                    self.apply(found, self.end, h, value.is_empty());
                    self.end += n as u32;
                    return Ok(());
                }
                // A record that did not read back is garbage at the tail: the compaction below leaves it behind.
                Err(Error::Verify) => self.clean = false,
                Err(e) => {
                    self.clean = false;
                    return Err(e);
                }
            }
        }
        self.compact(f, found, h, &rec[..n])
    }

    /// Write the live records but `skip`, then `rec`, into the other sector and make it the active one.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn compact(&mut self, f: &mut impl Flash, skip: Option<usize>, h: u32, rec: &[u8]) -> Result<(), Error> {
        let deleted = rec[1] == 0;
        // With no valid header left, a damaged one stays until the new one stands: a cut in between must not look like a fresh badge.
        let target = match self.active {
            Some(s) => 1 - s,
            None => u32::from(header(f, 0)?.bad),
        };
        let tb = target * SECTOR;
        let mut buf = [0u8; REC_MAX];
        let mut need = HEADER as usize + if deleted { 0 } else { rec.len() };
        for i in (0..self.n).filter(|&i| Some(i) != skip) {
            f.read(self.base() + self.idx[i].off as u32, &mut buf[..2])?;
            need += 2 + buf[0] as usize + buf[1] as usize + 4;
        }
        if need > SECTOR as usize {
            return Err(Error::NoSpace);
        }
        f.erase(tb)?;
        let mut idx = [NO_ENTRY; KEYS];
        let (mut m, mut pos) = (0, HEADER);
        for i in (0..self.n).filter(|&i| Some(i) != skip) {
            let len = read_record(f, self.base(), self.idx[i].off as u32, &mut buf)?.ok_or(Error::Verify)?;
            write_verified(f, tb + pos, &buf[..len])?;
            idx[m] = Entry { off: pos as u16, hash: self.idx[i].hash };
            m += 1;
            pos += len as u32;
        }
        if !deleted {
            write_verified(f, tb + pos, rec)?;
            idx[m] = Entry { off: pos as u16, hash: h };
            m += 1;
            pos += rec.len() as u32;
        }
        let seq = self.seq.wrapping_add(1);
        write_verified(f, tb, &header_bytes(seq))?;
        // a bad header left behind would read as damage for ever; a valid one is the old log and stays
        if header(f, 1 - target)?.bad {
            f.erase((1 - target) * SECTOR)?;
        }
        *self = Settings { active: Some(target), seq, end: pos, clean: true, damaged: false, n: m, idx };
        Ok(())
    }
}

/// A valid header, for the tests of the store's users.
#[cfg(test)]
pub(crate) fn header_for_test(seq: u32) -> [u8; HEADER as usize] {
    header_bytes(seq)
}

#[cfg(test)]
mod tests;
