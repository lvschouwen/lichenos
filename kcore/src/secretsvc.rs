//! The secret service's request handler (#772, `abi::svc::secret`): a decoded request from the kernel-attested caller to
//! the pure store (`secrets::Store`) and back. The system process around it (the router's connection, the IPC) is the
//! caller's; nothing here can name another app's namespace, because the namespace is `caller`, never a field.
use crate::secrets::{AppId, Error as StoreError, Persist, Store};
use lichen_abi::err;
use lichen_abi::svc::secret::{self, Reply, Request};

/// The errno a store refusal answers with.
pub const fn errno(e: StoreError) -> isize {
    match e {
        StoreError::Denied => err::EPERM,
        StoreError::BadSize => err::EINVAL,
        StoreError::NotFound => err::ENOENT,
        StoreError::Full => err::ENOSPC,
        StoreError::NoSecurePersistence => err::ENOTSUP,
    }
}

/// Serve `req` for `caller` holding `caps`. A `Value` reply borrows `out` (at least `VALUE_MAX` bytes); the bytes are the
/// caller's to wipe once sent.
pub fn handle<'o>(
    store: &mut Store,
    caller: &AppId,
    caps: u32,
    req: Request<'_>,
    out: &'o mut [u8],
) -> Result<Reply<'o>, isize> {
    match req {
        Request::Info => {
            // counting is no read of a secret, but it still needs the capability: an app without it learns nothing
            if caps & lichen_abi::manifest::cap::APP_SECRETS == 0 {
                return Err(err::EPERM);
            }
            Ok(Reply::Info { held: store.count_of(caller).min(255) as u8, persistent: false })
        }
        Request::Put { key, value, persist } => {
            let p = match persist {
                secret::Persist::Session => Persist::Session,
                secret::Persist::Persistent => Persist::Persistent,
            };
            store.put(caller, caps, key, value, p).map_err(errno)?;
            Ok(Reply::Stored)
        }
        Request::Get { key } => {
            let n = store.get(caller, caps, key, out).map_err(errno)?;
            Ok(Reply::Value { data: &out[..n] })
        }
        Request::Delete { key } => {
            store.delete(caller, caps, key).map_err(errno)?;
            Ok(Reply::Deleted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lichen_abi::manifest::cap;

    const CAPS: u32 = cap::APP_SECRETS;

    fn app(n: &str, p: u8) -> AppId {
        AppId::new(n, [p; 8]).unwrap()
    }

    #[test]
    fn put_get_delete_and_info_for_the_caller_only() {
        let mut s = Store::new();
        let (a, b) = (app("a", 1), app("b", 1));
        let mut out = [0u8; secret::VALUE_MAX];
        let put = Request::Put { key: "k", value: b"v1", persist: secret::Persist::Session };
        assert_eq!(handle(&mut s, &a, CAPS, put, &mut out), Ok(Reply::Stored));
        assert_eq!(handle(&mut s, &a, CAPS, Request::Get { key: "k" }, &mut out), Ok(Reply::Value { data: b"v1" }));
        assert_eq!(handle(&mut s, &a, CAPS, Request::Info, &mut out), Ok(Reply::Info { held: 1, persistent: false }));
        // b sees nothing of a's
        assert_eq!(handle(&mut s, &b, CAPS, Request::Get { key: "k" }, &mut out), Err(err::ENOENT));
        assert_eq!(handle(&mut s, &b, CAPS, Request::Delete { key: "k" }, &mut out), Err(err::ENOENT));
        assert_eq!(handle(&mut s, &b, CAPS, Request::Info, &mut out), Ok(Reply::Info { held: 0, persistent: false }));
        assert_eq!(handle(&mut s, &a, CAPS, Request::Delete { key: "k" }, &mut out), Ok(Reply::Deleted));
        assert_eq!(handle(&mut s, &a, CAPS, Request::Get { key: "k" }, &mut out), Err(err::ENOENT));
    }

    #[test]
    fn no_capability_no_answer_and_persistence_is_refused() {
        let mut s = Store::new();
        let a = app("a", 1);
        let mut out = [0u8; secret::VALUE_MAX];
        for r in [
            Request::Info,
            Request::Get { key: "k" },
            Request::Delete { key: "k" },
            Request::Put { key: "k", value: b"v", persist: secret::Persist::Session },
        ] {
            assert_eq!(handle(&mut s, &a, 0, r, &mut out), Err(err::EPERM));
        }
        let p = Request::Put { key: "k", value: b"v", persist: secret::Persist::Persistent };
        assert_eq!(handle(&mut s, &a, CAPS, p, &mut out), Err(err::ENOTSUP));
        assert_eq!(s.count(), 0);
    }

    #[test]
    fn the_wire_and_the_store_agree_on_their_limits() {
        assert_eq!((crate::secrets::KEY_MAX, crate::secrets::VALUE_MAX), (secret::KEY_MAX, secret::VALUE_MAX));
        let mut s = Store::new();
        let a = app("a", 1);
        let mut out = [0u8; secret::VALUE_MAX];
        let full = [9u8; secret::VALUE_MAX];
        let put = Request::Put { key: "k", value: &full, persist: secret::Persist::Session };
        assert_eq!(handle(&mut s, &a, CAPS, put, &mut out), Ok(Reply::Stored));
        let Ok(Reply::Value { data }) = handle(&mut s, &a, CAPS, Request::Get { key: "k" }, &mut out) else { panic!() };
        assert_eq!(data, &full[..]);
    }
}
