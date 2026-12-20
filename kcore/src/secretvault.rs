//! The persisted side of the secret service (#772) over three flash places: the sealed secrets, their device key, and the
//! pins that say which card app images the kernel vouches for.
//!
//! **Who may persist.** A system app is its flash image. A card app is vouched for only by a pin the kernel wrote when it
//! installed a signed package (`apppkg` verified the publisher): the app's name, the publisher id and the SHA-256 of the
//! ELF. At a launch the running image must hash to the pinned value; the record on the card is never asked, so a swapped
//! file or a forged record gets a session-only identity and none of the publisher's secrets. An update by the same
//! publisher moves the pin and keeps the secrets; a pin under another publisher purges them first.
use crate::secrets::{AppId, SYSTEM_PUBLISHER};
use crate::secretstore::{SecretStore, PINS_DOMAIN, SECRETS_DOMAIN};
use crate::secretsvc::Persisted;
use crate::settings::{Flash, SECTOR};
use crate::wifistore::{load_key, make_key, DeviceKey, Error};
use lichen_abi::{err, Errno};

const PIN_KEY: &[u8] = b"pin";
const PIN_LEN: usize = 8 + 32;

/// Flash writes apps may cause, all apps together: a burst (one app's whole quota), then one every ten minutes. Each write
/// erases both sectors of the pair once, so an app in a loop makes at most 144 erases a day of each.
pub struct WriteBudget {
    left: u8,
    at_ms: u32,
}

impl WriteBudget {
    pub const BURST: u8 = 8;
    pub const REFILL_MS: u32 = 600_000;

    pub const fn new() -> Self {
        WriteBudget { left: Self::BURST, at_ms: 0 }
    }

    /// Spends one write at `now_ms` (a wrapping uptime); false when none is left.
    pub fn take(&mut self, now_ms: u32) -> bool {
        let earned = now_ms.wrapping_sub(self.at_ms) / Self::REFILL_MS;
        if earned >= u32::from(Self::BURST - self.left) {
            (self.left, self.at_ms) = (Self::BURST, now_ms);
        } else {
            self.left += earned as u8;
            self.at_ms = self.at_ms.wrapping_add(earned * Self::REFILL_MS);
        }
        let ok = self.left > 0;
        self.left = self.left.saturating_sub(1);
        ok
    }
}

impl Default for WriteBudget {
    fn default() -> Self {
        Self::new()
    }
}

/// What the kernel knows of a launched card image.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Attested {
    /// The pinned publisher, or for an image nothing vouches for the first bytes of its hash (so that another file under
    /// the same name is another namespace).
    pub publisher: [u8; 8],
    /// Whether it may persist.
    pub attested: bool,
}

/// Who the card app at each process index is for the secret service. None: no secret service for it (it asked for no
/// secrets, or what it kept was removed while it ran).
pub struct Instances<const N: usize>([Option<Attested>; N]);

impl<const N: usize> Instances<N> {
    pub const fn new() -> Self {
        Instances([None; N])
    }

    /// Set at every launch, so that nothing of the place's earlier app is left.
    pub fn set(&mut self, place: usize, who: Option<Attested>) {
        if let Some(w) = self.0.get_mut(place) {
            *w = who;
        }
    }

    pub fn get(&self, place: usize) -> Option<Attested> {
        self.0.get(place).copied().flatten()
    }

    /// The places `gone` names lose their identity: a removed app that still runs cannot keep anything again.
    pub fn revoke(&mut self, gone: impl Fn(usize) -> bool) {
        for (i, w) in self.0.iter_mut().enumerate() {
            if gone(i) {
                *w = None;
            }
        }
    }
}

impl<const N: usize> Default for Instances<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Vault<'a, F: Flash> {
    pub secrets: &'a mut F,
    pub keys: &'a mut F,
    pub pins: &'a mut F,
    /// At least `secretstore::SLOT` bytes, not in a place the flash driver cannot read while it writes.
    pub scratch: &'a mut [u8],
    /// Key material for a first key (`false`: no good entropy, no key). A pointer, not `dyn`: a vtable would be resident
    /// data naming the cold entropy code.
    pub entropy: fn(&mut [u8; 32]) -> bool,
    pub budget: &'a mut WriteBudget,
    pub now_ms: u32,
}

fn errno(e: Error) -> Errno {
    match e {
        Error::Full => err::ENOSPC,
        Error::BadCreds => err::EINVAL,
        _ => err::EIO,
    }
}

fn pin_owner(app: &str) -> Result<AppId, Errno> {
    AppId::unsigned(app).ok_or(err::EINVAL)
}

impl<F: Flash> Vault<'_, F> {
    /// The device key; `None` when there is none yet (nothing is persisted then).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn key(&mut self) -> Result<Option<DeviceKey>, Errno> {
        match load_key(self.keys) {
            Ok(k) => Ok(Some(k)),
            Err(Error::NoKey | Error::Corrupt) => Ok(None),
            Err(e) => Err(errno(e)),
        }
    }

    /// The device key, made when there is none. What a lost key sealed can never open again and would only hold slots,
    /// so both stores start empty under a new one.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn key_or_make(&mut self) -> Result<DeviceKey, Errno> {
        if let Some(k) = self.key()? {
            return Ok(k);
        }
        for f in [&mut *self.secrets, &mut *self.pins] {
            for sector in 0..2 {
                f.erase(sector * SECTOR).map_err(|_| err::EIO)?;
            }
        }
        let mut entropy = self.entropy;
        make_key(self.keys, &mut entropy).map_err(errno)
    }

    fn pin_of(&mut self, key: &DeviceKey, owner: &AppId, out: &mut [u8; PIN_LEN]) -> Result<bool, Errno> {
        let mut pins = SecretStore::new(self.pins, self.scratch, PINS_DOMAIN).ok_or(err::EIO)?;
        Ok(pins.get(key, owner, PIN_KEY, out).map_err(errno)? == Some(PIN_LEN))
    }

    /// Who the card image `app` with hash `sha` is. Any doubt (no key, no pin, a flash error) is "nobody vouches".
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn attest(&mut self, app: &str, sha: &[u8; 32]) -> Attested {
        let mut pin = [0u8; PIN_LEN];
        let found = match (self.key(), pin_owner(app)) {
            (Ok(Some(k)), Ok(owner)) => self.pin_of(&k, &owner, &mut pin) == Ok(true),
            _ => false,
        };
        let attested = found && pin[8..] == sha[..];
        let mut publisher = [0u8; 8];
        publisher.copy_from_slice(if attested { &pin[..8] } else { &sha[..8] });
        Attested { publisher, attested }
    }

    /// Vouches for the image of `app` that `publisher` signed, just installed.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn pin(&mut self, app: &str, publisher: [u8; 8], sha: &[u8; 32]) -> Result<(), Errno> {
        let owner = pin_owner(app)?;
        let key = self.key_or_make()?;
        let mut old = [0u8; PIN_LEN];
        if self.pin_of(&key, &owner, &mut old)? && old[..8] != publisher {
            self.purge(app)?;
        }
        let mut pin = [0u8; PIN_LEN];
        pin[..8].copy_from_slice(&publisher);
        pin[8..].copy_from_slice(sha);
        let mut pins = SecretStore::new(self.pins, self.scratch, PINS_DOMAIN).ok_or(err::EIO)?;
        pins.put(&key, &owner, PIN_KEY, &pin).map_err(errno)
    }

    /// Stops vouching for `app` (its secrets stay: an update may ask for them again).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn unpin(&mut self, app: &str) -> Result<(), Errno> {
        let owner = pin_owner(app)?;
        let Some(key) = self.key()? else { return Ok(()) };
        let mut pins = SecretStore::new(self.pins, self.scratch, PINS_DOMAIN).ok_or(err::EIO)?;
        pins.delete(&key, &owner, PIN_KEY).map(|_| ()).map_err(errno)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn holds(&mut self, caller: &AppId, key: &str, value: &[u8]) -> Result<bool, Errno> {
        let Some(k) = self.key()? else { return Ok(false) };
        let mut old = [0u8; crate::secrets::VALUE_MAX];
        let n = self.store()?.get(&k, caller, key.as_bytes(), &mut old).map_err(errno)?;
        let same = n.is_some_and(|n| old[..n] == *value);
        lichen_abi::wipe(&mut old);
        Ok(same)
    }

    fn store(&mut self) -> Result<SecretStore<'_, F>, Errno> {
        SecretStore::new(self.secrets, self.scratch, SECRETS_DOMAIN).ok_or(err::EIO)
    }

    fn charge(&mut self) -> Result<(), Errno> {
        if self.budget.take(self.now_ms) {
            Ok(())
        } else {
            Err(err::EAGAIN)
        }
    }
}

impl<F: Flash> Persisted for Vault<'_, F> {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn get(&mut self, caller: &AppId, key: &str, out: &mut [u8]) -> Result<Option<usize>, Errno> {
        let Some(k) = self.key()? else { return Ok(None) };
        self.store()?.get(&k, caller, key.as_bytes(), out).map_err(errno)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn put(&mut self, caller: &AppId, key: &str, value: &[u8]) -> Result<(), Errno> {
        // the value already there: nothing to write, nothing to charge
        if self.holds(caller, key, value)? {
            return Ok(());
        }
        self.charge()?;
        let k = self.key_or_make()?;
        self.store()?.put(&k, caller, key.as_bytes(), value).map_err(errno)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn delete(&mut self, caller: &AppId, key: &str) -> Result<bool, Errno> {
        let Some(k) = self.key()? else { return Ok(false) };
        // only a secret that is there costs a write
        let mut v = [0u8; crate::secrets::VALUE_MAX];
        let held = self.store()?.get(&k, caller, key.as_bytes(), &mut v).map_err(errno)?.is_some();
        lichen_abi::wipe(&mut v);
        if !held {
            return Ok(false);
        }
        self.charge()?;
        self.store()?.delete(&k, caller, key.as_bytes()).map_err(errno)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn count_of(&mut self, caller: &AppId) -> Result<usize, Errno> {
        let Some(k) = self.key()? else { return Ok(0) };
        self.store()?.count_of(&k, caller).map_err(errno)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn purge(&mut self, app: &str) -> Result<usize, Errno> {
        let Some(k) = self.key()? else { return Ok(0) };
        let card = |o: &AppId| o.name() == app.as_bytes() && o.publisher() != SYSTEM_PUBLISHER;
        let n = self.store()?.purge_where(&k, card).map_err(errno)?;
        self.unpin(app)?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
