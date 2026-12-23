//! Publisher trust, option A (#864, owner decisions 2026-12-17 and 2026-12-18): a publisher is trusted only by an
//! explicit confirmation at the badge. Pure logic; the kernel feeds it the verified package and its own input events.
//!
//! - `judge` takes only a `Signed` package (signature, hash and ABI already good): an invalid package never reaches
//!   the question. Trust is the full 32-byte key; an id match with another key is refused.
//! - An unknown publisher posts a `Question`. The only way out that trusts is `input`: an Enter press (down, then up,
//!   both after the question was posted) from the matrix keys, while the confirming process holds the input focus.
//!   Any other key, Back, or `CONFIRM_MS` of silence cancels. There is no other function that adds a key to the
//!   store: no console word, app or network path can reach one (the sys-dev `pkg add` is a dev-image word outside this
//!   type).
//! - `revoke` (the Apps core app) removes a publisher: installed apps keep launching (the launch gate checks the record and the
//!   ELF hash), but the next package from it is unknown again and asks again.
use crate::apppkg::{publisher_id, Signed, StoreError, TrustStore, ID_LEN, TITLE_MAX};
use crate::sigdomain::PublisherKey;

/// How long a question waits for the press.
pub const CONFIRM_MS: u64 = 30_000;

/// What the owner is asked about. The title is the publisher's own claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: [u8; ID_LEN],
    key: PublisherKey,
    title: [u8; TITLE_MAX],
    title_len: u8,
}

impl Question {
    pub fn title(&self) -> &str {
        core::str::from_utf8(&self.title[..usize::from(self.title_len)]).unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judge {
    /// The full key is in the store: the install proceeds.
    Trusted,
    /// A question was posted; nothing is written until `input` confirms it.
    Asked,
    /// Another question is open.
    Busy,
    /// The store holds a different key under this id.
    IdConflict,
}

/// Where a key event came from; only the matrix keys (and, on a dev image, the console's injected keys) can confirm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Matrix,
    /// The dev console's injected key (a `sys-dev` image only): it answers like the matrix, but what it confirms is trusted
    /// for this boot and never saved (`Outcome::Confirmed`'s flag).
    Injected,
    /// Remote input (app, network): answers nothing.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The key is now trusted (and the store changed: save it). The flag: an injected press took part, so the trust is not
    /// to be kept past this boot.
    Confirmed(PublisherKey, bool),
    Cancelled,
    /// Confirmed, but the store is full: nothing was trusted.
    StoreFull,
    /// A question about an app of a trusted publisher (`ask_trusted`) was confirmed; the store did not change.
    Allowed,
    /// The same, but the publisher was revoked while it was open.
    Untrusted,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    q: Question,
    posted_ms: u64,
    /// Enter went down after the question was posted.
    armed: bool,
    /// An injected Enter edge took part in the answer.
    injected: bool,
    /// A confirm adds the key (the question about an unknown publisher).
    adds: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct TrustGate {
    store: TrustStore,
    pending: Option<Pending>,
}

impl Default for TrustGate {
    fn default() -> Self {
        Self::new()
    }
}

impl TrustGate {
    /// No publisher is built in: the store starts empty (or is restored with `with_store`).
    pub const fn new() -> Self {
        Self { store: TrustStore::new(), pending: None }
    }
    /// The saved store (the settings log's bytes, decoded by the caller).
    pub const fn with_store(store: TrustStore) -> Self {
        Self { store, pending: None }
    }
    /// Replace the trusted keys and keep the question that is open: it is still asked, still times out, and what it
    /// confirms is added to the new set (a revoke of another publisher must not strand it).
    pub fn set_store(&mut self, store: TrustStore) {
        self.store = store;
    }
    pub fn store(&self) -> &TrustStore {
        &self.store
    }
    pub fn question(&self) -> Option<&Question> {
        self.pending.as_ref().map(|p| &p.q)
    }

    /// The trust decision for a genuine package at `now_ms`.
    pub fn judge(&mut self, s: &Signed<'_>, now_ms: u64) -> Judge {
        let m = s.manifest();
        if s.trusted_by(&self.store) {
            return Judge::Trusted;
        }
        if self.store.find(&m.publisher).is_some() {
            return Judge::IdConflict;
        }
        self.post(s, now_ms, true)
    }

    /// The question about a package whose publisher is trusted already (#968: the app gets what the installed one does
    /// not have). It is answered like the trust question, and no answer changes the store.
    pub fn ask_trusted(&mut self, s: &Signed<'_>, now_ms: u64) -> Judge {
        self.post(s, now_ms, false)
    }

    fn post(&mut self, s: &Signed<'_>, now_ms: u64, adds: bool) -> Judge {
        let m = s.manifest();
        if self.pending.is_some() {
            return Judge::Busy;
        }
        let mut title = [0u8; TITLE_MAX];
        let t = m.title.as_bytes();
        title[..t.len()].copy_from_slice(t);
        let q = Question { id: m.publisher, key: m.key, title, title_len: t.len() as u8 };
        self.pending = Some(Pending { q, posted_ms: now_ms, armed: false, injected: false, adds });
        Judge::Asked
    }

    /// A key event. `focus`: the caller holds the input focus. Returns the outcome when the question ended.
    pub fn input(&mut self, now_ms: u64, origin: Origin, key: Key, down: bool, focus: bool) -> Option<Outcome> {
        if self.timed_out(now_ms) {
            return self.pending.take().map(|_| Outcome::Cancelled);
        }
        let p = self.pending.as_mut()?;
        // injected input and a process without the focus can neither confirm nor cancel
        if origin == Origin::Other || !focus {
            return None;
        }
        match (key, down) {
            (Key::Enter, true) => {
                (p.armed, p.injected) = (true, p.injected || origin == Origin::Injected);
                None
            }
            (Key::Enter, false) if p.armed => {
                let (key, injected, adds) = (p.q.key, p.injected || origin == Origin::Injected, p.adds);
                self.pending = None;
                if !adds {
                    let kept = self.store.find(&publisher_id(&key)) == Some(&key);
                    return Some(if kept { Outcome::Allowed } else { Outcome::Untrusted });
                }
                Some(match self.store.add(key) {
                    Ok(()) | Err(StoreError::Duplicate) => Outcome::Confirmed(key, injected),
                    Err(_) => Outcome::StoreFull,
                })
            }
            // a release of a key that went down before the question: ignored
            (Key::Enter, false) => None,
            (Key::Other, true) => {
                self.pending = None;
                Some(Outcome::Cancelled)
            }
            (Key::Other, false) => None,
        }
    }

    /// Drop an open question without an answer (the install it belonged to ended).
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// The timeout alone (no key): cancel a question left open.
    pub fn tick(&mut self, now_ms: u64) -> Option<Outcome> {
        if self.timed_out(now_ms) {
            return self.pending.take().map(|_| Outcome::Cancelled);
        }
        None
    }

    fn timed_out(&self, now_ms: u64) -> bool {
        self.pending.as_ref().is_some_and(|p| now_ms.saturating_sub(p.posted_ms) >= CONFIRM_MS)
    }

    /// The Apps core app: stop trusting publisher `id`; whether one was trusted. The caller saves the store.
    pub fn revoke(&mut self, id: &[u8; ID_LEN]) -> bool {
        self.store.remove(id)
    }
}

/// The id a key is shown by (display and records only; trust is the key).
pub fn id_of(key: &PublisherKey) -> [u8; ID_LEN] {
    publisher_id(key)
}

#[cfg(test)]
mod tests;
