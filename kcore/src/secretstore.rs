//! The persisted app secrets (#772): what an app asked to keep across reboots, sealed in internal flash. Pure logic over a
//! `settings::Flash` window (`sysdata::SECRETS`) and one scratch; the device key is its own (`sysdata::SECRETS_KEY`, made and
//! loaded with `wifistore::make_key` / `load_key`), so starting the Wi-Fi list over never takes the secrets with it.
//!
//! - **Who.** An entry belongs to an `AppId` (name and publisher) the kernel attests. This store does not decide who may
//!   persist; the service does (only apps whose image the kernel can vouch for).
//! - **Layout.** A sector pair. A sector is a 16-byte header (`LSEC`, seq, the highest nonce counter used, CRC32) and `SLOTS`
//!   slots of `SLOT` bytes. A slot is `counter, name length, key length, value length, 0xA5`, the sealed entry (name,
//!   publisher, key, value), its tag and a CRC32. Each slot is sealed alone with ChaCha20-Poly1305 (nonce: its counter then
//!   the store's domain; the 8 header bytes of the slot are the associated data), so one operation needs one slot of RAM and a
//!   dump of the flash shows no names or keys.
//! - **Writes.** A change is written whole to the other sector (kept slots copied as they are, the changed one sealed anew),
//!   header last, read back, and only then is the old sector erased: a cut leaves the old or the new content, and a deleted or
//!   replaced secret leaves no earlier copy.
//! - **Nonces.** The next counter is one past the highest the flash shows: header, slots and marks. A rewrite records that
//!   highest in the new header, and first marks it in the sector it keeps when only the sector it erases shows it.
//! - **Threat.** As the Wi-Fi store: a copied SD card holds none of it; a flash dump holds the key and the entries.
use crate::c6rom::crc32;
use crate::secrets::{AppId, Owners, KEY_MAX, NAME_MAX, PER_APP_MAX, VALUE_MAX};
use crate::settings::Flash;
use crate::wifistore::{DeviceKey, Error};
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::AeadInOut;
use lichen_abi::wipe;

/// Entries the store holds in all.
pub const SLOTS: usize = 12;
const PLAIN: usize = NAME_MAX + 8 + KEY_MAX + VALUE_MAX;
const AAD: usize = 8;
const TAG: usize = 16;
const CRC: usize = 4;
pub const SLOT: usize = AAD + PLAIN + TAG + CRC;
const HEADER: usize = 16;
const SECTOR: u32 = crate::settings::SECTOR;
const MAGIC: u32 = u32::from_le_bytes(*b"LSEC");
const USED: u8 = 0xA5;
/// The sector's tail after the slots: counter marks (`counter, !counter`), written before an erase would drop the only
/// trace of a counter a cut write used.
const MARKS: u32 = (HEADER + SLOTS * SLOT) as u32;
const MARK: u32 = 8;
/// Nonce domains: the secrets and the app pins are two stores under one key, each with its own counter.
pub const SECRETS_DOMAIN: [u8; 4] = *b"SEC1";
pub const PINS_DOMAIN: [u8; 4] = *b"PIN1";
const _: () = assert!(HEADER + SLOTS * SLOT <= SECTOR as usize);
const _: () = assert!(SLOT <= crate::wifistore::SCRATCH);
const _: () = assert!(VALUE_MAX <= u8::MAX as usize);

/// The entry a rewrite adds: its slot, the key to seal it with, whose it is, its name and value.
type Added<'a> = (usize, &'a DeviceKey, &'a AppId, &'a [u8], &'a [u8]);

#[derive(Clone, Copy)]
struct Active {
    sector: u32,
    seq: u32,
    counter: u32,
}

/// The store over a flash window and a scratch of at least `SLOT` bytes (the kernel shares the Wi-Fi store's).
pub struct SecretStore<'a, F: Flash> {
    flash: &'a mut F,
    buf: &'a mut [u8],
    domain: [u8; 4],
}

impl<F: Flash> Drop for SecretStore<'_, F> {
    fn drop(&mut self) {
        wipe(self.buf);
    }
}

fn le32(b: &[u8]) -> u32 {
    b.get(..4).and_then(|s| s.try_into().ok()).map_or(0, u32::from_le_bytes)
}

fn nonce(domain: [u8; 4], counter: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&counter.to_le_bytes());
    n[4..8].copy_from_slice(&domain);
    n
}

fn slot_at(sector: u32, i: usize) -> u32 {
    sector * SECTOR + (HEADER + i * SLOT) as u32
}

impl<'a, F: Flash> SecretStore<'a, F> {
    pub fn new(flash: &'a mut F, scratch: &'a mut [u8], domain: [u8; 4]) -> Option<Self> {
        (scratch.len() >= SLOT).then_some(SecretStore { flash, buf: scratch, domain })
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn header(&mut self, sector: u32) -> Result<Option<Active>, Error> {
        let mut h = [0u8; HEADER];
        self.flash.read(sector * SECTOR, &mut h)?;
        let ok = le32(&h) == MAGIC && le32(&h[12..]) == crc32(0, &h[..12]);
        Ok(ok.then(|| Active { sector, seq: le32(&h[4..]), counter: le32(&h[8..]) }))
    }

    /// The sector in force: the valid header with the higher seq, none for an empty store.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn active(&mut self) -> Result<Option<Active>, Error> {
        let (a, b) = (self.header(0)?, self.header(1)?);
        Ok(match (a, b) {
            (Some(a), Some(b)) => Some(if b.seq > a.seq { b } else { a }),
            (a, b) => a.or(b),
        })
    }

    /// Reads slot `i` of `sector` into the scratch; true when it holds an entry whose CRC is right.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn read_slot(&mut self, sector: u32, i: usize) -> Result<bool, Error> {
        self.flash.read(slot_at(sector, i), &mut self.buf[..SLOT])?;
        let s = &self.buf[..SLOT];
        Ok(s[7] == USED && le32(&s[SLOT - CRC..]) == crc32(0, &s[..SLOT - CRC]))
    }

    /// Opens the slot in the scratch in place (plaintext at `AAD..AAD + PLAIN`). False: the tag does not check.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn open(&mut self, key: &DeviceKey) -> Result<bool, Error> {
        let cipher = key.cipher()?;
        let mut aad = [0u8; AAD];
        aad.copy_from_slice(&self.buf[..AAD]);
        let mut tag = [0u8; TAG];
        tag.copy_from_slice(&self.buf[AAD + PLAIN..AAD + PLAIN + TAG]);
        let n = nonce(self.domain, le32(&aad));
        let body = InOutBuf::from(&mut self.buf[AAD..AAD + PLAIN]);
        Ok(cipher.decrypt_inout_detached(&n.into(), &aad, body, &tag.into()).is_ok())
    }

    /// Whether the plaintext in the scratch is `owner`'s.
    fn owned_by(&self, owner: &AppId) -> bool {
        let p = &self.buf[AAD..AAD + PLAIN];
        let n = usize::from(self.buf[4]);
        n <= NAME_MAX && &p[..n] == owner.name() && p[NAME_MAX..NAME_MAX + 8] == owner.publisher()
    }

    fn key_is(&self, k: &[u8]) -> bool {
        let n = usize::from(self.buf[5]);
        n == k.len() && n <= KEY_MAX && &self.buf[AAD + NAME_MAX + 8..][..n] == k
    }

    fn value_is(&self, v: &[u8]) -> bool {
        usize::from(self.buf[6]) == v.len() && &self.buf[AAD + NAME_MAX + 8 + KEY_MAX..][..v.len()] == v
    }

    /// The opened slot's owner.
    fn owner(&self) -> Option<AppId> {
        let p = &self.buf[AAD..AAD + PLAIN];
        let name = core::str::from_utf8(p.get(..usize::from(self.buf[4]))?).ok()?;
        AppId::new(name, p[NAME_MAX..NAME_MAX + 8].try_into().ok()?)
    }

    /// The slot holding `owner`'s `k` (left opened in the scratch), and how many `owner` holds.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn find(&mut self, key: &DeviceKey, a: Active, owner: &AppId, k: &[u8]) -> Result<(Option<usize>, usize), Error> {
        let (mut at, mut held) = (None, 0);
        for i in 0..SLOTS {
            if self.read_slot(a.sector, i)? && self.open(key)? && self.owned_by(owner) {
                held += 1;
                if self.key_is(k) {
                    at = Some(i);
                }
            }
        }
        if let Some(i) = at
            && !(self.read_slot(a.sector, i)? && self.open(key)?)
        {
            return Err(Error::Corrupt);
        }
        Ok((at, held))
    }

    /// The value of `owner`'s `k` into `out`; its length, `None` when there is none (or `out` is too small: `Full`).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn get(&mut self, key: &DeviceKey, owner: &AppId, k: &[u8], out: &mut [u8]) -> Result<Option<usize>, Error> {
        key.cipher()?;
        let Some(a) = self.active()? else { return Ok(None) };
        let r = match self.find(key, a, owner, k)? {
            (Some(_), _) => {
                let n = usize::from(self.buf[6]);
                let v = &self.buf[AAD + NAME_MAX + 8 + KEY_MAX..][..n.min(VALUE_MAX)];
                out.get_mut(..v.len()).ok_or(Error::Full)?.copy_from_slice(v);
                Ok(Some(v.len()))
            }
            _ => Ok(None),
        };
        wipe(&mut self.buf[..SLOT]);
        r
    }

    /// How many secrets `owner` holds.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn count_of(&mut self, key: &DeviceKey, owner: &AppId) -> Result<usize, Error> {
        key.cipher()?;
        let Some(a) = self.active()? else { return Ok(0) };
        let n = self.find(key, a, owner, &[])?.1;
        wipe(&mut self.buf[..SLOT]);
        Ok(n)
    }

    /// Keeps `value` under `k` for `owner`, replacing an older one.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn put(&mut self, key: &DeviceKey, owner: &AppId, k: &[u8], value: &[u8]) -> Result<(), Error> {
        if k.is_empty() || k.len() > KEY_MAX || value.len() > VALUE_MAX {
            return Err(Error::BadCreds);
        }
        key.cipher()?;
        let a = self.active()?;
        let (old, held) = match a {
            Some(a) => self.find(key, a, owner, k)?,
            None => (None, 0),
        };
        if old.is_some() && self.value_is(value) {
            // nothing to change: no erase spent on it
            wipe(&mut self.buf[..SLOT]);
            return Ok(());
        }
        let slot = match old {
            Some(i) => i,
            None if held >= PER_APP_MAX => return Err(Error::Full),
            None => self.free_slot(a)?.ok_or(Error::Full)?,
        };
        let counter = self.next_counter(a)?;
        self.rewrite(a, counter, 1 << slot, Some((slot, key, owner, k, value)))
    }

    /// Forgets `owner`'s `k`; false when there was none.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn delete(&mut self, key: &DeviceKey, owner: &AppId, k: &[u8]) -> Result<bool, Error> {
        key.cipher()?;
        let Some(a) = self.active()? else { return Ok(false) };
        let (Some(at), _) = self.find(key, a, owner, k)? else { return Ok(false) };
        self.rewrite(Some(a), a.counter, 1 << at, None)?;
        Ok(true)
    }

    /// The slots (a bit each) whose owner `of` names.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    #[inline(never)]
    fn slots_of(&mut self, key: &DeviceKey, a: Active, of: &Owners<'_>) -> Result<u32, Error> {
        let mut mask = 0u32;
        for i in 0..SLOTS {
            if self.read_slot(a.sector, i)? && self.open(key)? && self.owner().is_some_and(|o| of.has(&o)) {
                mask |= 1 << i;
            }
        }
        wipe(&mut self.buf[..SLOT]);
        Ok(mask)
    }

    /// How many entries the owners `of` hold together.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn count_where(&mut self, key: &DeviceKey, of: &Owners<'_>) -> Result<usize, Error> {
        key.cipher()?;
        let Some(a) = self.active()? else { return Ok(0) };
        Ok(self.slots_of(key, a, of)?.count_ones() as usize)
    }

    /// Everything of the owners `of` goes (an app is removed or cleared, or has another publisher); how many.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn purge_where(&mut self, key: &DeviceKey, of: &Owners<'_>) -> Result<usize, Error> {
        key.cipher()?;
        let Some(a) = self.active()? else { return Ok(0) };
        let mask = self.slots_of(key, a, of)?;
        if mask != 0 {
            self.rewrite(Some(a), a.counter, mask, None)?;
        }
        Ok(mask.count_ones() as usize)
    }

    /// One past every counter the flash still shows, so a nonce is never used twice: the header's, and those of the slots of
    /// both sectors (a write that was cut before its header left slots sealed with a counter no header records).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn next_counter(&mut self, a: Option<Active>) -> Result<u32, Error> {
        let mut max = a.map_or(0, |a| a.counter);
        for sector in 0..2 {
            for i in 0..SLOTS {
                let mut h = [0u8; AAD];
                self.flash.read(slot_at(sector, i), &mut h)?;
                if h[7] == USED {
                    max = max.max(le32(&h));
                }
            }
            for at in (MARKS..=SECTOR - MARK).step_by(MARK as usize) {
                let mut m = [0u8; MARK as usize];
                self.flash.read(sector * SECTOR + at, &mut m)?;
                if le32(&m) == !le32(&m[4..]) {
                    max = max.max(le32(&m));
                }
            }
        }
        Ok(max.wrapping_add(1).max(1))
    }

    /// Writes `counter` into the first free mark of `sector`. No room (dozens of cut writes) stops the store.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn mark(&mut self, sector: u32, counter: u32) -> Result<(), Error> {
        for at in (MARKS..=SECTOR - MARK).step_by(MARK as usize) {
            let mut m = [0u8; MARK as usize];
            self.flash.read(sector * SECTOR + at, &mut m)?;
            if m == [0xFF; MARK as usize] {
                m[..4].copy_from_slice(&counter.to_le_bytes());
                m[4..].copy_from_slice(&(!counter).to_le_bytes());
                return Ok(self.flash.program(sector * SECTOR + at, &m)?);
            }
        }
        Err(Error::Full)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn free_slot(&mut self, a: Option<Active>) -> Result<Option<usize>, Error> {
        let Some(a) = a else { return Ok(Some(0)) };
        for i in 0..SLOTS {
            // a slot that does not check is free: its content is lost either way
            if !self.read_slot(a.sector, i)? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// Writes the other sector: every whole slot of the old one except those of `skip` (a bit each, so that this is one
    /// function and not one per caller), the new entry, the header last; then the old sector goes.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn rewrite(&mut self, a: Option<Active>, counter: u32, skip: u32, add: Option<Added<'_>>) -> Result<(), Error> {
        let target = a.map_or(0, |a| 1 - a.sector);
        // the erase below may drop the only trace of a counter a cut write used: keep it first
        let high = self.next_counter(a)?.wrapping_sub(1);
        if high > a.map_or(0, |a| a.counter) {
            self.mark(1 - target, high)?;
        }
        let counter = counter.max(high);
        self.flash.erase(target * SECTOR)?;
        if let Some(a) = a {
            for i in 0..SLOTS {
                if skip & (1 << i) == 0 && self.read_slot(a.sector, i)? {
                    self.flash.program(slot_at(target, i), &self.buf[..SLOT])?;
                }
            }
        }
        if let Some((i, key, owner, k, v)) = add {
            self.seal(key, counter, owner, k, v)?;
            self.flash.program(slot_at(target, i), &self.buf[..SLOT])?;
            self.verify(slot_at(target, i))?;
        }
        let mut h = [0u8; HEADER];
        h[..4].copy_from_slice(&MAGIC.to_le_bytes());
        h[4..8].copy_from_slice(&a.map_or(0, |a| a.seq).wrapping_add(1).max(1).to_le_bytes());
        h[8..12].copy_from_slice(&counter.to_le_bytes());
        let crc = crc32(0, &h[..12]);
        h[12..].copy_from_slice(&crc.to_le_bytes());
        self.flash.program(target * SECTOR, &h)?;
        if self.header(target)?.is_none() {
            return Err(Error::Verify);
        }
        if let Some(a) = a {
            self.flash.erase(a.sector * SECTOR)?;
        }
        wipe(&mut self.buf[..SLOT]);
        Ok(())
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn seal(&mut self, key: &DeviceKey, counter: u32, owner: &AppId, k: &[u8], v: &[u8]) -> Result<(), Error> {
        let cipher = key.cipher()?;
        self.buf[..SLOT].fill(0);
        self.buf[..4].copy_from_slice(&counter.to_le_bytes());
        self.buf[4] = owner.name().len() as u8;
        self.buf[5] = k.len() as u8;
        self.buf[6] = v.len() as u8;
        self.buf[7] = USED;
        let p = &mut self.buf[AAD..AAD + PLAIN];
        p[..owner.name().len()].copy_from_slice(owner.name());
        p[NAME_MAX..NAME_MAX + 8].copy_from_slice(&owner.publisher());
        p[NAME_MAX + 8..][..k.len()].copy_from_slice(k);
        p[NAME_MAX + 8 + KEY_MAX..][..v.len()].copy_from_slice(v);
        let mut aad = [0u8; AAD];
        aad.copy_from_slice(&self.buf[..AAD]);
        let tag = cipher
            .encrypt_inout_detached(
                &nonce(self.domain, counter).into(),
                &aad,
                InOutBuf::from(&mut self.buf[AAD..AAD + PLAIN]),
            )
            .map_err(|_| Error::Verify)?;
        self.buf[AAD + PLAIN..AAD + PLAIN + TAG].copy_from_slice(&tag);
        let crc = crc32(0, &self.buf[..SLOT - CRC]);
        self.buf[SLOT - CRC..SLOT].copy_from_slice(&crc.to_le_bytes());
        Ok(())
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn verify(&mut self, at: u32) -> Result<(), Error> {
        let mut back = [0u8; 32];
        for (i, want) in self.buf[..SLOT].chunks(32).enumerate() {
            self.flash.read(at + (i * 32) as u32, &mut back[..want.len()])?;
            if back[..want.len()] != *want {
                return Err(Error::Verify);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
