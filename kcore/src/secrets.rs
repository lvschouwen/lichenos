//! The app secret store (#772): credentials an app keeps for the session (an SSH key, a token), in a namespace the kernel
//! attests and no other app can reach. Pure logic of the service's session half; no flash and no
//! crypto of its own.
//!
//! # Rules
//! - **Identity.** A namespace is an `AppId`: the app's name and its publisher id (`apppkg::publisher_id`; for a card
//!   image nothing vouches for, the start of its hash; `SYSTEM_PUBLISHER` for a system app). The service takes it from the kernel's attestation of the caller, never from a message,
//!   so the same name under another publisher is another namespace and a re-installed update of the same publisher keeps
//!   its secrets.
//! - **Capability.** Every operation needs `cap::APP_SECRETS` among the caller's effective caps (`Store::*` take the
//!   caller's `caps`; none: `Denied`). An app asks for its own namespace only: there is no way to name another's.
//! - **Session only.** Everything lives in this struct's memory, and is gone at reboot and at `purge_where` (remove, clear
//!   data, an update that changes the publisher). `Persist::Persistent` is refused here: persistence is `secretvault`, for
//!   the callers the kernel vouches for.
//! - **No leaks.** Values are wiped when overwritten, deleted, purged and when the store drops; `Debug` of the store and of
//!   a secret never prints a value or a name; the only listings are counts (a settings dump, a backup or a crash log built
//!   from this type shows how many, never what).
//! - **Bounded.** Per app and in all: a number of entries, a key length, a value length.
use lichen_abi::manifest::cap;
use lichen_abi::wipe;

/// An app's name bytes, as the manifest's (`svc::proc::NAME_MAX`).
pub const NAME_MAX: usize = lichen_abi::svc::proc::NAME_MAX;
pub const KEY_MAX: usize = lichen_abi::svc::secret::KEY_MAX;
/// What fits one message (`svc::secret`): an SSH key, a token. Larger ones wait for a bulk path.
pub const VALUE_MAX: usize = lichen_abi::svc::secret::VALUE_MAX;
pub const PER_APP_MAX: usize = 8;
pub const ENTRIES_MAX: usize = 32;

/// The publisher of a system app (flash): no package key hashes to it in practice, and an app from the card never gets it.
pub const SYSTEM_PUBLISHER: [u8; 8] = *b"\0SYSTEM\0";

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AppId {
    name: [u8; NAME_MAX],
    name_len: u8,
    publisher: [u8; 8],
}

impl AppId {
    /// None for an empty or over-long name.
    pub fn new(name: &str, publisher: [u8; 8]) -> Option<AppId> {
        let n = name.len();
        if n == 0 || n > NAME_MAX {
            return None;
        }
        let mut b = [0u8; NAME_MAX];
        b[..n].copy_from_slice(name.as_bytes());
        Some(AppId { name: b, name_len: n as u8, publisher })
    }
    pub fn name(&self) -> &[u8] {
        &self.name[..usize::from(self.name_len)]
    }
    pub fn publisher(&self) -> [u8; 8] {
        self.publisher
    }
    /// An app no publisher signed: it can keep secrets for the session like any other, under the all-zero publisher.
    pub fn unsigned(name: &str) -> Option<AppId> {
        AppId::new(name, [0; 8])
    }
}

/// Every publisher the card app `app` was kept under, except `keep`. Never a system app's own secrets of the same name.
#[derive(Clone, Copy)]
pub struct Owners<'a> {
    pub app: &'a str,
    pub keep: Option<[u8; 8]>,
}

impl<'a> Owners<'a> {
    pub const fn all(app: &'a str) -> Self {
        Owners { app, keep: None }
    }
    pub fn has(&self, o: &AppId) -> bool {
        let p = o.publisher();
        o.name() == self.app.as_bytes() && p != SYSTEM_PUBLISHER && Some(p) != self.keep
    }
}

impl core::fmt::Debug for AppId {
    // an app's name is no secret, but it is never printed from here: the listings are counts
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AppId(..)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Persist {
    /// Kept in memory until reboot or purge.
    Session,
    /// Kept across reboots: not available (`NoSecurePersistence`).
    Persistent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The caller's capabilities lack `APP_SECRETS`.
    Denied,
    /// The key or value is empty (key) or over its limit.
    BadSize,
    /// No such secret in the caller's namespace (another app's is the same answer).
    NotFound,
    /// The caller's quota, or the store, is full.
    Full,
    /// `Persist::Persistent` was asked for and no reviewed protection exists.
    NoSecurePersistence,
}

struct Entry {
    owner: AppId,
    key: [u8; KEY_MAX],
    key_len: u8,
    value: [u8; VALUE_MAX],
    value_len: u16,
    used: bool,
}

impl Entry {
    const EMPTY: Entry = Entry {
        owner: AppId { name: [0; NAME_MAX], name_len: 0, publisher: [0; 8] },
        key: [0; KEY_MAX],
        key_len: 0,
        value: [0; VALUE_MAX],
        value_len: 0,
        used: false,
    };
    fn matches(&self, id: &AppId, key: &[u8]) -> bool {
        self.used && self.owner == *id && &self.key[..usize::from(self.key_len)] == key
    }
    fn wipe(&mut self) {
        wipe(&mut self.value);
        wipe(&mut self.key);
        *self = Entry::EMPTY;
    }
}

pub struct Store {
    entries: [Entry; ENTRIES_MAX],
}

impl core::fmt::Debug for Store {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Store({} secrets)", self.count())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.purge_all();
    }
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub const fn new() -> Store {
        Store { entries: [Entry::EMPTY; ENTRIES_MAX] }
    }

    fn check(caps: u32) -> Result<(), Error> {
        if caps & cap::APP_SECRETS == 0 {
            Err(Error::Denied)
        } else {
            Ok(())
        }
    }

    /// How many secrets the store holds (all apps): the only figure a dump or a log may carry.
    pub fn count(&self) -> usize {
        self.entries.iter().filter(|e| e.used).count()
    }

    /// A store built where it will stay: it is too big to pass through a kernel stack.
    ///
    /// # Safety
    /// `p` is valid for writes of a `Store`, aligned, and nothing refers into it.
    pub unsafe fn init_at(p: *mut Store) {
        for i in 0..ENTRIES_MAX {
            // SAFETY: element `i` of the caller's storage.
            unsafe { core::ptr::addr_of_mut!((*p).entries).cast::<Entry>().add(i).write(Entry::EMPTY) };
        }
    }

    /// Everything of the owners `of` is wiped; how many.
    pub fn purge_where(&mut self, of: &Owners<'_>) -> usize {
        let mut n = 0;
        for e in &mut self.entries {
            if e.used && of.has(&e.owner) {
                e.wipe();
                n += 1;
            }
        }
        n
    }

    /// How many `id` holds.
    pub fn count_of(&self, id: &AppId) -> usize {
        self.entries.iter().filter(|e| e.used && e.owner == *id).count()
    }

    /// Store `value` under `key` in the caller's namespace, replacing an older one (the old value is wiped).
    pub fn put(&mut self, caller: &AppId, caps: u32, key: &str, value: &[u8], persist: Persist) -> Result<(), Error> {
        Self::check(caps)?;
        if persist == Persist::Persistent {
            return Err(Error::NoSecurePersistence);
        }
        let k = key.as_bytes();
        if k.is_empty() || k.len() > KEY_MAX || value.len() > VALUE_MAX {
            return Err(Error::BadSize);
        }
        let slot = match self.entries.iter().position(|e| e.matches(caller, k)) {
            Some(i) => i,
            None => {
                if self.count_of(caller) >= PER_APP_MAX {
                    return Err(Error::Full);
                }
                self.entries.iter().position(|e| !e.used).ok_or(Error::Full)?
            }
        };
        let e = &mut self.entries[slot];
        e.wipe();
        e.owner = *caller;
        e.key[..k.len()].copy_from_slice(k);
        e.key_len = k.len() as u8;
        e.value[..value.len()].copy_from_slice(value);
        e.value_len = value.len() as u16;
        e.used = true;
        Ok(())
    }

    /// Copy the caller's secret `key` into `out`; its length. `out` too small copies nothing (`BadSize`).
    pub fn get(&self, caller: &AppId, caps: u32, key: &str, out: &mut [u8]) -> Result<usize, Error> {
        Self::check(caps)?;
        let e = self.entries.iter().find(|e| e.matches(caller, key.as_bytes())).ok_or(Error::NotFound)?;
        let n = usize::from(e.value_len);
        out.get_mut(..n).ok_or(Error::BadSize)?.copy_from_slice(&e.value[..n]);
        Ok(n)
    }

    pub fn delete(&mut self, caller: &AppId, caps: u32, key: &str) -> Result<(), Error> {
        Self::check(caps)?;
        let e = self.entries.iter_mut().find(|e| e.matches(caller, key.as_bytes())).ok_or(Error::NotFound)?;
        e.wipe();
        Ok(())
    }

    /// The app is removed, its data cleared, or its publisher changed: everything it kept goes. The service's own call (no
    /// capability: the lifecycle is the system's); how many were wiped.
    pub fn purge_app(&mut self, id: &AppId) -> usize {
        let mut n = 0;
        for e in self.entries.iter_mut().filter(|e| e.used && e.owner == *id) {
            e.wipe();
            n += 1;
        }
        n
    }

    /// A factory reset, the service ending, the store dropping: everything goes.
    pub fn purge_all(&mut self) {
        for e in self.entries.iter_mut() {
            e.wipe();
        }
    }
}

#[cfg(test)]
mod tests;
