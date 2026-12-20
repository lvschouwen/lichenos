//! The secret service's request handler (#772, `abi::svc::secret`): a decoded request from the kernel-attested caller to
//! the pure store (`secrets::Store`) and back. The system process around it (the router's connection, the IPC) is the
//! caller's; nothing here can name another app's namespace, because the namespace is `caller`, never a field.
use crate::secrets::{AppId, Error as StoreError, Persist, Store, SYSTEM_PUBLISHER};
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
}

/// What the kernel attests about a caller.
#[derive(Clone, Copy)]
pub struct Caller {
    pub id: AppId,
    pub caps: u32,
    /// A system app (flash): may purge a card app's secrets.
    pub system: bool,
}

fn granted(caps: u32) -> Result<(), Errno> {
    if caps & lichen_abi::manifest::cap::APP_SECRETS == 0 {
        return Err(err::EPERM);
    }
    Ok(())
}

/// Serve `req` for `caller`. A `Value` reply borrows `out` (at least `VALUE_MAX` bytes); the bytes are the caller's to
/// wipe once sent. `persisted` is `None` for a caller that may not keep secrets across reboots (a persistent put is then
/// `ENOTSUP`), except that a system app's `Purge` needs it. A key has one value: putting it in one place removes it from
/// the other. Generic, not `dyn`: a vtable would be resident data naming cold code.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn handle<'o, P: Persisted>(
    store: &mut Store,
    persisted: Option<&mut P>,
    caller: &Caller,
    req: Request<'_>,
    out: &'o mut [u8],
) -> Result<Reply<'o>, Errno> {
    // the capability before anything, the persisted store's included: an app without it learns nothing
    granted(caller.caps)?;
    let (id, caps) = (&caller.id, caller.caps);
    match req {
        Request::Info => {
            let mut held = store.count_of(id);
            let persistent = persisted.is_some();
            if let Some(p) = persisted {
                held += p.count_of(id)?;
            }
            Ok(Reply::Info { held: held.min(255) as u8, persistent })
        }
        Request::Put { key, value, persist: secret::Persist::Session } => {
            store.put(id, caps, key, value, Persist::Session).map_err(errno)?;
            if let Some(p) = persisted {
                p.delete(id, key)?;
            }
            Ok(Reply::Stored)
        }
        Request::Put { key, value, persist: secret::Persist::Persistent } => {
            let p = persisted.ok_or(err::ENOTSUP)?;
            p.put(id, key, value)?;
            // the session copy is stale now (nothing is kept twice)
            let _ = store.delete(id, caps, key);
            Ok(Reply::Stored)
        }
        Request::Get { key } => {
            // the session first: it is the newer one when a persisted copy could not be removed
            match store.get(id, caps, key, out) {
                Ok(n) => Ok(Reply::Value { data: &out[..n] }),
                Err(StoreError::NotFound) => {
                    let n = match persisted {
                        Some(p) => p.get(id, key, out)?,
                        None => None,
                    };
                    let n = n.ok_or(err::ENOENT)?;
                    Ok(Reply::Value { data: &out[..n] })
                }
                Err(e) => Err(errno(e)),
            }
        }
        Request::Delete { key } => {
            let gone = match persisted {
                Some(p) => p.delete(id, key)?,
                None => false,
            };
            match store.delete(id, caps, key) {
                Ok(()) => Ok(Reply::Deleted),
                Err(StoreError::NotFound) if gone => Ok(Reply::Deleted),
                Err(e) => Err(errno(e)),
            }
        }
        Request::Purge { app } => {
            if !caller.system {
                return Err(err::EPERM);
            }
            let mut n = store.purge_where(|o| o.name() == app.as_bytes() && o.publisher() != SYSTEM_PUBLISHER);
            if let Some(p) = persisted {
                n += p.purge(app)?;
            }
            Ok(Reply::Purged { count: n.min(255) as u8 })
        }
    }
}

#[cfg(test)]
mod tests;
