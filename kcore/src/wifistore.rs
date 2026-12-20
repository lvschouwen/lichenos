//! The saved Wi-Fi networks (#863): at most `NETS_MAX` SSID and passphrase pairs the kernel joins by itself at link-up,
//! sealed in internal flash. Pure logic over a `settings::Flash` window and two scratch buffers; the kernel supplies the
//! flash places (`sysdata::WIFI_KEY`, `sysdata::WIFI_NETS`) and the entropy for the device key.
//!
//! - **Device key.** 32 random bytes made on first use (and again when a list that does not open is started over) from the hardware noise source, health-tested, and kept in its own sector pair
//!   (`WIFI_KEY`, a CRC'd A/B record). It is read into RAM for one operation, used, and wiped; no API returns it.
//! - **Records.** The whole list is one ChaCha20-Poly1305 message in the `WIFI_NETS` pair: header (`LWFN`, seq, length),
//!   ciphertext, tag, CRC32 of all of it. The nonce is the record's seq (little endian, then zeros) and every write bumps
//!   the seq, so a nonce never repeats under one key; the header is the associated data. A write goes to the older
//!   sector, is read back, and only then is the other sector erased: a power cut leaves the old or the new list, never a
//!   mix, and once a list is replaced or emptied no sector holds the earlier one.
//! - **RAM.** One `Scratch` (427 bytes, in the kernel's bss) holds the ciphertext, then the plaintext, of one operation; it
//!   and the key are wiped on every path out. An operation hands back one passphrase at a time, into the caller's buffer.
//! - **Threat.** A copied SD card holds none of it. A dump of the internal flash holds both the key and the records: this
//!   is obfuscation against that attacker, not protection (docs/secrets.md); there is no eFuse or secure-boot key here.
use crate::c6rom::crc32;
use crate::settings::{Error as FlashError, Flash};
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit};
use lichen_abi::wipe;

pub const NETS_MAX: usize = 4;
pub const SSID_MAX: usize = 32;
pub const PSK_MAX: usize = 64;
const PLAIN_MAX: usize = 3 + NETS_MAX * (2 + SSID_MAX + PSK_MAX);
const HEADER: usize = 12;
const TAG: usize = 16;
const CRC: usize = 4;
/// The scratch one operation needs: header, the longest plaintext, tag and CRC.
pub const SCRATCH: usize = HEADER + PLAIN_MAX + TAG + CRC;
pub type Scratch = [u8; SCRATCH];
pub const fn new_scratch() -> Scratch {
    [0; SCRATCH]
}

const NETS_MAGIC: u32 = u32::from_le_bytes(*b"LWFN");
const KEY_MAGIC: u32 = u32::from_le_bytes(*b"LWFK");
const VERSION: u8 = 1;
const NONE: u8 = 0xFF;
const SECTOR: u32 = crate::settings::SECTOR;
/// Key record: magic, seq, key, crc.
const KEY_REC: usize = 4 + 4 + 32 + 4;

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub enum Error {
    Flash,
    /// A read-back did not show what was written.
    Verify,
    /// There is no device key (never made, or wiped), so nothing can be opened or sealed.
    NoKey,
    /// The hardware noise source gave nothing.
    NoEntropy,
    /// A record is there and does not open (a flipped bit, another key): its content is lost.
    Corrupt,
    /// `NETS_MAX` networks are saved and this one is new.
    Full,
    /// SSID not 1..=32 bytes, or passphrase not empty / 8..=63 / 64 hex.
    BadCreds,
}

impl Error {
    /// A word for the console (no `Debug`: its vtable would sit in resident data and point into cold code).
    pub const fn name(self) -> &'static str {
        match self {
            Error::Flash => "flash",
            Error::Verify => "verify",
            Error::NoKey => "no_key",
            Error::NoEntropy => "no_entropy",
            Error::Corrupt => "corrupt",
            Error::Full => "full",
            Error::BadCreds => "bad_creds",
        }
    }
}

impl From<FlashError> for Error {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn from(_: FlashError) -> Self {
        Error::Flash
    }
}

/// The device key in RAM. `Drop` wipes it; `wipe` makes every use refuse.
pub struct DeviceKey {
    bytes: [u8; 32],
    live: bool,
}

impl DeviceKey {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn wipe(&mut self) {
        wipe(&mut self.bytes);
        self.live = false;
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(crate) fn cipher(&self) -> Result<ChaCha20Poly1305, Error> {
        if !self.live {
            return Err(Error::NoKey);
        }
        Ok(ChaCha20Poly1305::new((&self.bytes).into()))
    }
}

impl Drop for DeviceKey {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn drop(&mut self) {
        self.wipe();
    }
}

impl core::fmt::Debug for DeviceKey {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DeviceKey(..)")
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn le32(b: &[u8]) -> u32 {
    b.get(..4).and_then(|s| s.try_into().ok()).map_or(0, u32::from_le_bytes)
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn creds_ok(ssid: &[u8], psk: &[u8]) -> bool {
    lichen_abi::svc::system::wifi_creds_ok(ssid, psk)
}

/// Reads the key record of `sector` (0 or 1): `(seq, key)` when it is whole, `None` when it reads but holds none. A read
/// that fails is an error, never "no key": a caller that makes a key over one it could not read loses what it sealed.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn read_key_slot<F: Flash>(f: &mut F, sector: u32) -> Result<Option<(u32, [u8; 32])>, Error> {
    let mut r = [0u8; KEY_REC];
    f.read(sector * SECTOR, &mut r)?;
    let ok = le32(&r) == KEY_MAGIC && le32(&r[KEY_REC - 4..]) == crc32(0, &r[..KEY_REC - 4]);
    let k = ok.then(|| (le32(&r[4..]), <[u8; 32]>::try_from(&r[8..40]).ok())).and_then(|(s, k)| k.map(|k| (s, k)));
    wipe(&mut r);
    Ok(k)
}

/// The device key, or `NoKey` when both slots read and neither holds one.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn load_key<F: Flash>(f: &mut F) -> Result<DeviceKey, Error> {
    let mut a = read_key_slot(f, 0)?;
    let mut b = read_key_slot(f, 1).inspect_err(|_| {
        if let Some((_, k)) = a.as_mut() {
            wipe(k);
        }
    })?;
    let pick = match (&a, &b) {
        (Some((sa, _)), Some((sb, _))) => Some(if sb > sa { 1 } else { 0 }),
        (Some(_), None) => Some(0),
        (None, Some(_)) => Some(1),
        (None, None) => None,
    };
    let key = match pick {
        Some(i) => {
            let bytes = if i == 0 { a.map(|(_, k)| k) } else { b.map(|(_, k)| k) };
            bytes.map(|bytes| DeviceKey { bytes, live: true })
        }
        None => None,
    };
    // the slots read are copies of the key: wiped, whichever won
    for slot in [&mut a, &mut b] {
        if let Some((_, k)) = slot.as_mut() {
            wipe(k);
        }
    }
    key.ok_or(Error::NoKey)
}

/// Makes a device key from `entropy` (it fills the 32 bytes and says whether it could) and writes it to the sector the
/// other record does not hold, replacing an older key. The key of a record that fails its read-back is not kept.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn make_key<F: Flash>(f: &mut F, entropy: &mut dyn FnMut(&mut [u8; 32]) -> bool) -> Result<DeviceKey, Error> {
    let mut old = [None; 2];
    for (sector, seq) in old.iter_mut().enumerate() {
        if let Some((s, mut k)) = read_key_slot(f, sector as u32)? {
            wipe(&mut k);
            *seq = Some(s);
        }
    }
    let seq = old.iter().flatten().max().map_or(1, |s| s.wrapping_add(1));
    let target = if old[0].is_some_and(|a| old[1].is_none_or(|b| a >= b)) { 1 } else { 0 };
    let mut key = DeviceKey { bytes: [0; 32], live: false };
    if !entropy(&mut key.bytes) {
        key.wipe();
        return Err(Error::NoEntropy);
    }
    let mut r = [0u8; KEY_REC];
    r[..4].copy_from_slice(&KEY_MAGIC.to_le_bytes());
    r[4..8].copy_from_slice(&seq.to_le_bytes());
    r[8..40].copy_from_slice(&key.bytes);
    let crc = crc32(0, &r[..KEY_REC - 4]);
    r[KEY_REC - 4..].copy_from_slice(&crc.to_le_bytes());
    let res = (|| {
        f.erase(target * SECTOR)?;
        f.program(target * SECTOR, &r)?;
        match read_key_slot(f, target)? {
            Some((s, k)) if s == seq && k == key.bytes => Ok(()),
            _ => Err(Error::Verify),
        }
    })();
    wipe(&mut r);
    match res {
        Ok(()) => {
            key.live = true;
            Ok(key)
        }
        Err(e) => {
            key.wipe();
            Err(e)
        }
    }
}

/// One record opened: which sector held it, its seq and the plaintext length (the plaintext is in the scratch).
struct Opened {
    sector: Option<u32>,
    seq: u32,
    len: usize,
}

/// The saved networks over a flash window and a scratch.
pub struct WifiStore<'a, F: Flash> {
    flash: &'a mut F,
    scratch: &'a mut Scratch,
}

impl<F: Flash> Drop for WifiStore<'_, F> {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn drop(&mut self) {
        wipe(&mut self.scratch[..]);
    }
}

/// What `list` says about one saved network (its name is no secret).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Named {
    pub ssid_len: u8,
    pub active: bool,
}

impl<'a, F: Flash> WifiStore<'a, F> {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn new(flash: &'a mut F, scratch: &'a mut Scratch) -> Self {
        WifiStore { flash, scratch }
    }

    /// The valid record with the higher seq: its header and CRC check, nothing decrypted yet; its bytes are in the scratch.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn read_best(&mut self) -> Result<Option<(u32, u32, usize)>, Error> {
        let mut best: Option<(u32, u32, usize)> = None;
        let mut seen = false;
        for sector in 0..2u32 {
            let mut h = [0u8; HEADER];
            self.flash.read(sector * SECTOR, &mut h)?;
            if le32(&h) != NETS_MAGIC {
                continue;
            }
            seen = true;
            let len = usize::from(u16::from_le_bytes([h[8], h[9]]));
            let total = HEADER + len + TAG + CRC;
            if len > PLAIN_MAX || h[10] != VERSION {
                continue;
            }
            let seq = le32(&h[4..]);
            if best.is_some_and(|(s, _, _)| s >= seq) {
                continue;
            }
            self.flash.read(sector * SECTOR, &mut self.scratch[..total])?;
            if le32(&self.scratch[total - CRC..]) == crc32(0, &self.scratch[..total - CRC]) {
                best = Some((seq, sector, len));
            }
        }
        match (best, seen) {
            (None, true) => Err(Error::Corrupt),
            (b, _) => Ok(b),
        }
    }

    /// Opens the newest record into the scratch (plaintext at `HEADER..`); an empty list when none was ever written.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn open(&mut self, key: &DeviceKey) -> Result<Opened, Error> {
        let cipher = key.cipher()?;
        let Some((seq, sector, len)) = self.read_best()? else {
            self.scratch[HEADER] = VERSION;
            self.scratch[HEADER + 1] = NONE;
            self.scratch[HEADER + 2] = 0;
            return Ok(Opened { sector: None, seq: 0, len: 3 });
        };
        // `read_best` left the winner's bytes in the scratch only when it was the last one read: read it again
        let total = HEADER + len + TAG + CRC;
        self.flash.read(sector * SECTOR, &mut self.scratch[..total])?;
        let mut aad = [0u8; HEADER];
        aad.copy_from_slice(&self.scratch[..HEADER]);
        let mut tag = [0u8; TAG];
        tag.copy_from_slice(&self.scratch[HEADER + len..HEADER + len + TAG]);
        let nonce = nonce(seq);
        let r = cipher.decrypt_inout_detached(
            &nonce.into(),
            &aad,
            InOutBuf::from(&mut self.scratch[HEADER..HEADER + len]),
            &tag.into(),
        );
        if r.is_err() || !plain_ok(&self.scratch[HEADER..HEADER + len]) {
            wipe(&mut self.scratch[..]);
            return Err(Error::Corrupt);
        }
        Ok(Opened { sector: Some(sector), seq, len })
    }

    /// Seals the plaintext in `scratch[HEADER..HEADER + len]` as the next record and swaps it in.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn commit(&mut self, key: &DeviceKey, was: &Opened, len: usize) -> Result<(), Error> {
        let cipher = key.cipher()?;
        let seq = was.seq.wrapping_add(1).max(1);
        let target = was.sector.map_or(0, |s| 1 - s);
        self.scratch[..4].copy_from_slice(&NETS_MAGIC.to_le_bytes());
        self.scratch[4..8].copy_from_slice(&seq.to_le_bytes());
        self.scratch[8..10].copy_from_slice(&(len as u16).to_le_bytes());
        self.scratch[10] = VERSION;
        self.scratch[11] = 0;
        let mut aad = [0u8; HEADER];
        aad.copy_from_slice(&self.scratch[..HEADER]);
        let tag = cipher
            .encrypt_inout_detached(&nonce(seq).into(), &aad, InOutBuf::from(&mut self.scratch[HEADER..HEADER + len]))
            .map_err(|_| Error::Verify)?;
        self.scratch[HEADER + len..HEADER + len + TAG].copy_from_slice(&tag);
        let total = HEADER + len + TAG + CRC;
        let crc = crc32(0, &self.scratch[..total - CRC]);
        self.scratch[total - CRC..total].copy_from_slice(&crc.to_le_bytes());
        self.flash.erase(target * SECTOR)?;
        self.flash.program(target * SECTOR, &self.scratch[..total])?;
        let mut back = [0u8; 16];
        let mut at = 0;
        while at < total {
            let n = back.len().min(total - at);
            self.flash.read(target * SECTOR + at as u32, &mut back[..n])?;
            if back[..n] != self.scratch[at..at + n] {
                return Err(Error::Verify);
            }
            at += n;
        }
        // the new list stands; the old one must not: erase its sector so no earlier list (a forgotten network) remains
        if let Some(old) = was.sector {
            self.flash.erase(old * SECTOR)?;
        }
        Ok(())
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn run<T>(&mut self, key: &DeviceKey, f: impl FnOnce(&mut Self, &Opened) -> Result<T, Error>) -> Result<T, Error> {
        let r = self.open(key).and_then(|o| f(self, &o));
        wipe(&mut self.scratch[..]);
        r
    }

    /// Network `index` of the list in order: its SSID into `ssid`; `None` past the end.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn name(&mut self, key: &DeviceKey, index: usize, ssid: &mut [u8; SSID_MAX]) -> Result<Option<Named>, Error> {
        self.run(key, |s, o| {
            let p = &s.scratch[HEADER..HEADER + o.len];
            let active = p[1];
            Ok(entries(p).nth(index).map(|(i, e)| {
                ssid[..e.0.len()].copy_from_slice(e.0);
                Named { ssid_len: e.0.len() as u8, active: active == i as u8 }
            }))
        })
    }

    /// The active network (the one to join at link-up): SSID and passphrase into the buffers, their lengths.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn active(
        &mut self,
        key: &DeviceKey,
        ssid: &mut [u8; SSID_MAX],
        psk: &mut [u8; PSK_MAX],
    ) -> Result<Option<(usize, usize)>, Error> {
        self.run(key, |s, o| {
            let p = &s.scratch[HEADER..HEADER + o.len];
            let a = p[1];
            Ok(entries(p).find(|(i, _)| *i as u8 == a).map(|(_, (n, k))| copy_out(n, k, ssid, psk)))
        })
    }

    /// The passphrase saved for `ssid` (an exact match), with it made the active network.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn select(&mut self, key: &DeviceKey, ssid: &[u8], psk: &mut [u8; PSK_MAX]) -> Result<Option<usize>, Error> {
        self.run(key, |s, o| {
            let found =
                entries(&s.scratch[HEADER..HEADER + o.len]).find(|(_, (n, _))| *n == ssid).map(|(i, (_, k))| {
                    psk[..k.len()].copy_from_slice(k);
                    (i, k.len())
                });
            let Some((i, n)) = found else { return Ok(None) };
            s.scratch[HEADER + 1] = i as u8;
            s.commit(key, o, o.len)?;
            Ok(Some(n))
        })
    }

    /// Saves `ssid` with `psk` (replacing the passphrase of a saved network of that name) and makes it the active one.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn save(&mut self, key: &DeviceKey, ssid: &[u8], psk: &[u8]) -> Result<(), Error> {
        if !creds_ok(ssid, psk) {
            return Err(Error::BadCreds);
        }
        self.run(key, |s, o| {
            let mut len = o.len;
            let existing = entries(&s.scratch[HEADER..HEADER + len]).find(|(_, (n, _))| *n == ssid).map(|(i, _)| i);
            if let Some(i) = existing {
                len = remove(&mut s.scratch[HEADER..], len, i);
            }
            let count = usize::from(s.scratch[HEADER + 2]);
            if count >= NETS_MAX {
                return Err(Error::Full);
            }
            let p = &mut s.scratch[HEADER..];
            p[len] = ssid.len() as u8;
            p[len + 1..len + 1 + ssid.len()].copy_from_slice(ssid);
            let k = len + 1 + ssid.len();
            p[k] = psk.len() as u8;
            p[k + 1..k + 1 + psk.len()].copy_from_slice(psk);
            // the new network is the last entry, and the active one
            p[2] = count as u8 + 1;
            p[1] = count as u8;
            s.commit(key, o, k + 1 + psk.len())
        })
    }

    /// No network is joined by itself from now on (Disconnect); the list stays.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn deactivate(&mut self, key: &DeviceKey) -> Result<(), Error> {
        self.run(key, |s, o| {
            if o.sector.is_none() || s.scratch[HEADER + 1] == NONE {
                return Ok(());
            }
            s.scratch[HEADER + 1] = NONE;
            s.commit(key, o, o.len)
        })
    }

    /// Deletes the saved network named `ssid`; false when there was none. Its record leaves the flash with the write.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn forget(&mut self, key: &DeviceKey, ssid: &[u8]) -> Result<bool, Error> {
        self.run(key, |s, o| {
            let Some(i) = entries(&s.scratch[HEADER..HEADER + o.len]).find(|(_, (n, _))| *n == ssid).map(|(i, _)| i)
            else {
                return Ok(false);
            };
            let active = s.scratch[HEADER + 1];
            let len = remove(&mut s.scratch[HEADER..], o.len, i);
            // the active mark follows its network: forgotten, or shifted down by the removal
            s.scratch[HEADER + 1] = match active {
                NONE => NONE,
                a if usize::from(a) == i => NONE,
                a if usize::from(a) > i => a - 1,
                a => a,
            };
            s.commit(key, o, len)?;
            Ok(true)
        })
    }

    /// Erases every record (a corrupt list is replaced by an empty one, under a new key made by the caller).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn erase_all(&mut self) -> Result<(), Error> {
        self.flash.erase(0)?;
        self.flash.erase(SECTOR)?;
        Ok(())
    }
}

/// The device key from the noise source: SHA-256 over a domain tag, `COUNTED_WORDS` counted words and `MIX_WORDS` mixed ones.
/// The counted words are the ADC codes #773 credits at 0.5 bit each, a credit that holds only while the health tests run on
/// them: `healthy(code)` is that test (the kernel passes the rng crate's repetition and proportion tests) and a failure, a
/// missing word, or counted words that never change, give `None`. The mixed words (`RNG_DATA`) are hashed in and never counted,
/// and never vouch for a frozen source: the variation is checked on the counted words alone.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn key_from_words(
    counted: &mut dyn FnMut() -> Option<u32>,
    healthy: &mut dyn FnMut(u32) -> bool,
    mix: &mut dyn FnMut() -> Option<u32>,
) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"lichen wifi device key v1");
    let (mut first, mut varied) = (None, false);
    for _ in 0..COUNTED_WORDS {
        let w = counted()?;
        if !healthy(w) {
            return None;
        }
        h.update(w.to_le_bytes());
        match first {
            None => first = Some(w),
            Some(f) if f != w => varied = true,
            _ => {}
        }
    }
    for _ in 0..MIX_WORDS {
        h.update(mix()?.to_le_bytes());
    }
    let mut out: [u8; 32] = h.finalize().into();
    let key = varied.then_some(out);
    wipe(&mut out);
    key
}

/// Counted words read for a key: ADC codes, which #773 credits at 0.5 bit each (the claim of the entropy service), so 1,024 of
/// them are 512 bits for a 256-bit key. `MIX_WORDS` `RNG_DATA` words follow, hashed in but uncounted, as the rng service does.
pub const COUNTED_WORDS: usize = 1024;
pub const MIX_WORDS: usize = 128;

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn nonce(seq: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&seq.to_le_bytes());
    n
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn copy_out(n: &[u8], k: &[u8], ssid: &mut [u8; SSID_MAX], psk: &mut [u8; PSK_MAX]) -> (usize, usize) {
    ssid[..n.len()].copy_from_slice(n);
    psk[..k.len()].copy_from_slice(k);
    (n.len(), k.len())
}

/// The entries of a plaintext: `(index, (ssid, psk))`. A malformed plaintext ends the walk (`plain_ok` refuses those).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn entries(p: &[u8]) -> impl Iterator<Item = (usize, (&[u8], &[u8]))> {
    let count = usize::from(p.get(2).copied().unwrap_or(0));
    let mut at = 3;
    (0..count).map_while(move |i| {
        let sl = usize::from(*p.get(at)?);
        let ssid = p.get(at + 1..at + 1 + sl)?;
        let kl = usize::from(*p.get(at + 1 + sl)?);
        let psk = p.get(at + 2 + sl..at + 2 + sl + kl)?;
        at += 2 + sl + kl;
        Some((i, (ssid, psk)))
    })
}

/// A plaintext that parses whole: version, active mark inside the count, every entry's creds well formed, no stray bytes.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn plain_ok(p: &[u8]) -> bool {
    if p.len() < 3 || p[0] != VERSION || usize::from(p[2]) > NETS_MAX {
        return false;
    }
    let mut n = 0;
    let mut used = 3;
    for (_, (s, k)) in entries(p) {
        if !creds_ok(s, k) {
            return false;
        }
        used += 2 + s.len() + k.len();
        n += 1;
    }
    n == usize::from(p[2]) && used == p.len() && (p[1] == NONE || usize::from(p[1]) < n)
}

/// Removes entry `index` from the plaintext in `p` (length `len`), decrementing the count; the new length.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn remove(p: &mut [u8], len: usize, index: usize) -> usize {
    let mut at = 3;
    for _ in 0..index {
        at += 2 + usize::from(p[at]) + usize::from(p[at + 1 + usize::from(p[at])]);
    }
    let sl = usize::from(p[at]);
    let size = 2 + sl + usize::from(p[at + 1 + sl]);
    p.copy_within(at + size..len, at);
    wipe(&mut p[len - size..len]);
    p[2] -= 1;
    len - size
}

#[cfg(test)]
mod tests;
