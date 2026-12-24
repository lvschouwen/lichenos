//! The secret service's request handler (#772, `abi::svc::secret`): a decoded request from the kernel-attested caller to
//! the pure store (`secrets::Store`) and back. The system process around it (the router's connection, the IPC) is the
//! caller's; nothing here can name another app's namespace, because the namespace is `caller`, never a field.
use crate::secrets::{AppId, Error as StoreError, Owners, Persist, Store};
use lichen_abi::svc::secret::{self, Reply, Request};
use lichen_abi::{err, Errno};

/// The errno a store refusal answers with.
pub const fn errno(e: StoreError) -> Errno {
    match e {
        StoreError::Denied => err::EPERM,
        StoreError::BadSize => err::EINVAL,
        StoreError::NotFound => err::ENOENT,
        StoreError::Full => err::ENOSPC,
        StoreError::NoSecurePersistence => err::ENOTSUP,
    }
}

/// Where persisted secrets live, for a caller the kernel lets persist (`secretvault`).
pub trait Persisted {
    fn get(&mut self, caller: &AppId, key: &str, out: &mut [u8]) -> Result<Option<usize>, Errno>;
    fn put(&mut self, caller: &AppId, key: &str, value: &[u8]) -> Result<(), Errno>;
    fn delete(&mut self, caller: &AppId, key: &str) -> Result<bool, Errno>;
    fn count_of(&mut self, caller: &AppId) -> Result<usize, Errno>;
    /// Everything card app `app` kept, and its pin; how many secrets.
    fn purge(&mut self, app: &str) -> Result<usize, Errno>;
    /// Whether a card app of `app`'s name keeps anything, under any publisher.
    fn kept(&mut self, app: &AppId) -> Result<bool, Errno>;
}

/// The kernel's word on a running image: only `Yes` opens the persisted store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vouch {
    /// A system app, or the image a signed install pinned.
    Yes,
    /// No pin names this image.
    No,
    /// The pins could not be read when it started: nobody knows.
    Unread,
}

/// What the kernel attests about a caller.
#[derive(Clone, Copy)]
pub struct Caller {
    pub id: AppId,
    pub caps: u32,
    /// A system app (flash): may purge a card app's secrets.
    pub system: bool,
    pub vouch: Vouch,
}

/// The app whose secrets `req` takes away, when `caller` may do that. Its running copies lose their access before
/// `handle` runs, so they do whatever `handle` answers.
pub fn purges<'a>(caller: &Caller, req: &Request<'a>) -> Option<&'a str> {
    match *req {
        Request::Purge { app } if caller.system && granted(caller.caps).is_ok() => Some(app),
        _ => None,
    }
}

/// What a `Get` or `Delete` that found nothing answers a caller that may not see the persisted store: "no such secret"
/// only when that is true.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn missing<P: Persisted>(p: &mut P, caller: &Caller) -> Errno {
    match caller.vouch {
        Vouch::Yes => err::ENOENT,
        Vouch::Unread => err::EIO,
        Vouch::No => match p.kept(&caller.id) {
            Ok(false) => err::ENOENT,
            Ok(true) => err::ENOTVOUCHED,
            Err(e) => e,
        },
    }
}

fn granted(caps: u32) -> Result<(), Errno> {
    if caps & lichen_abi::manifest::cap::APP_SECRETS == 0 {
        return Err(err::EPERM);
    }
    Ok(())
}

/// Serve `req` for `caller`. A `Value` reply borrows `out` (at least `VALUE_MAX` bytes); the bytes are the caller's to
/// wipe once sent. Only a caller with `Vouch::Yes` reaches `persisted`; of any other it is asked at most whether the name
/// keeps something. A key has one value: putting it in one place removes it from the other. Generic, not `dyn`: a vtable
/// would be resident data naming cold code.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn handle<'o, P: Persisted>(
    store: &mut Store,
    persisted: &mut P,
    caller: &Caller,
    req: Request<'_>,
    out: &'o mut [u8],
) -> Result<Reply<'o>, Errno> {
    // the capability before anything, the persisted store's included: an app without it learns nothing
    granted(caller.caps)?;
    let (id, caps) = (&caller.id, caller.caps);
    let open = caller.vouch == Vouch::Yes;
    match req {
        // what it holds is not known, and "nothing, and never can" would be a wrong answer
        Request::Info if caller.vouch == Vouch::Unread => Err(err::EIO),
        Request::Info => {
            let mut held = store.count_of(id);
            if open {
                held += persisted.count_of(id)?;
            }
            Ok(Reply::Info { held: held.min(255) as u8, persistent: open })
        }
        Request::Put { key, value, persist: secret::Persist::Session } => {
            store.put(id, caps, key, value, Persist::Session).map_err(errno)?;
            if open {
                persisted.delete(id, key)?;
            }
            Ok(Reply::Stored)
        }
        Request::Put { key, value, persist: secret::Persist::Persistent } => {
            match caller.vouch {
                Vouch::Yes => persisted.put(id, key, value)?,
                Vouch::No => return Err(err::ENOTSUP),
                Vouch::Unread => return Err(err::EIO),
            }
            // the session copy is stale now (nothing is kept twice)
            let _ = store.delete(id, caps, key);
            Ok(Reply::Stored)
        }
        Request::Get { key } => {
            // the session first: it is the newer one when a persisted copy could not be removed
            match store.get(id, caps, key, out) {
                Ok(n) => Ok(Reply::Value { data: &out[..n] }),
                Err(StoreError::NotFound) => {
                    let n = if open { persisted.get(id, key, out)? } else { None };
                    let n = n.ok_or_else(|| missing(persisted, caller))?;
                    Ok(Reply::Value { data: &out[..n] })
                }
                Err(e) => Err(errno(e)),
            }
        }
        Request::Delete { key } => {
            let gone = open && persisted.delete(id, key)?;
            match store.delete(id, caps, key) {
                Ok(()) => Ok(Reply::Deleted),
                Err(StoreError::NotFound) if gone => Ok(Reply::Deleted),
                Err(StoreError::NotFound) => Err(missing(persisted, caller)),
                Err(e) => Err(errno(e)),
            }
        }
        Request::Purge { .. } => {
            let app = purges(caller, &req).ok_or(err::EPERM)?;
            let n = store.purge_where(&Owners::all(app)) + persisted.purge(app)?;
            Ok(Reply::Purged { count: n.min(255) as u8 })
        }
    }
}

#[cfg(test)]
mod tests;
