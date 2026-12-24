//! The app secret service (secret, service 14, #772): a place for an app's credentials (a key, a token) that no other app
//! can read. The manifest names `id::SECRET` and asks `cap::APP_SECRETS` (an SD app may).
//!
//! **What persists.** `Persist::Persistent` keeps a secret across reboots, sealed in internal flash, for an app the kernel
//! can vouch for: a system app, or a card app installed from a signed package (`lichen-pack package`, `pkg install`). Any
//! other copy of an app (put on the card by hand, or changed there) gets `NOTSUP` for persistence and sees none of the
//! installed app's secrets; ask `persistent()` and tell the user when the answer is no. An update signed by the same
//! publisher keeps them; removing the app forgets them. A full dump of the internal flash holds the key beside the secrets.
//!
//! Buffers: `get` copies into the caller's slice and wipes the message buffers it used; `Secret` holds nothing and has no
//! `Debug` that shows a value. Wipe your own copy when you are done (`lichen_abi::wipe`).
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::secret::{Reply, Request};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::secret::{Persist, KEY_MAX, VALUE_MAX};

#[derive(Debug)]
pub struct Secret<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Secret<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Secret { c: Client::connect(os, id::SECRET, None)? })
    }

    /// How many secrets this app holds.
    pub fn held(&mut self) -> Result<usize> {
        Ok(self.info()?.0)
    }

    /// Whether this app may keep secrets across reboots.
    pub fn persistent(&mut self) -> Result<bool> {
        Ok(self.info()?.1)
    }

    fn info(&mut self) -> Result<(usize, bool)> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Info, &mut b)? {
            Reply::Info { held, persistent } => Ok((usize::from(held), persistent)),
            _ => Err(Error::PROTO),
        }
    }

    /// Forgets everything the card app `app` kept (it was removed, or its data cleared); how many secrets. System apps
    /// only: anyone else gets `PERM`.
    pub fn purge_app(&mut self, app: &str) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Purge { app }, &mut b)? {
            Reply::Purged { count } => Ok(usize::from(count)),
            _ => Err(Error::PROTO),
        }
    }

    /// Keeps `value` under `key` (replacing an older one), until reboot or for good as `persist` says. `NOTSUP`: this app
    /// may not persist; `AGAIN`: too many writes to flash, later.
    pub fn put(&mut self, key: &str, value: &[u8], persist: Persist) -> Result<()> {
        let mut b = [0; MSG_MAX];
        let r = match self.c.call_plain::<_, Reply>(&Request::Put { key, value, persist }, &mut b)? {
            Reply::Stored => Ok(()),
            _ => Err(Error::PROTO),
        };
        crate::abi::wipe(&mut b); // the request buffer held the value
        r
    }

    /// Copies the secret into `out`; its length. `out` shorter than the value is `TOO_BIG` and gets nothing.
    /// `NOENT`: never kept (or deleted). `NOT_VOUCHED`: something is kept under this app's name, but the kernel does not
    /// vouch for this copy of the app; tell the user to install it again. `IO`: the badge could not find out which.
    pub fn get(&mut self, key: &str, out: &mut [u8]) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        let r = match self.c.call_plain::<_, Reply>(&Request::Get { key }, &mut b) {
            Ok(Reply::Value { data }) if data.len() <= out.len() => {
                out[..data.len()].copy_from_slice(data);
                Ok(data.len())
            }
            Ok(Reply::Value { .. }) => Err(Error::TOO_BIG),
            Ok(_) => Err(Error::PROTO),
            Err(e) => Err(e),
        };
        crate::abi::wipe(&mut b); // the reply buffer held the value
        r
    }

    pub fn delete(&mut self, key: &str) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Delete { key }, &mut b)? {
            Reply::Deleted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use std::collections::BTreeMap;
    use std::string::{String, ToString};
    use std::vec::Vec;

    /// A service over the same pure store the system process will use: one app, the capability held.
    fn serve(os: &MockOs) {
        let mut store = test_store::Map::default();
        os.serve(id::SECRET, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Info => reply(&h, &Reply::Info { held: store.0.len() as u8, persistent: false }, None),
                Request::Put { persist: Persist::Persistent, .. } => error(&h, crate::abi::err::ENOTSUP),
                Request::Put { key, value, .. } => {
                    store.0.insert(key.to_string(), value.to_vec());
                    reply(&h, &Reply::Stored, None)
                }
                Request::Get { key } => match store.0.get(key) {
                    Some(v) => reply(&h, &Reply::Value { data: v }, None),
                    None => error(&h, crate::abi::err::ENOENT),
                },
                Request::Purge { app: "mesh" } => reply(&h, &Reply::Purged { count: store.0.len() as u8 }, None),
                Request::Purge { .. } => error(&h, crate::abi::err::EPERM),
                Request::Delete { key } => match store.0.remove(key) {
                    Some(_) => reply(&h, &Reply::Deleted, None),
                    None => error(&h, crate::abi::err::ENOENT),
                },
            }
        });
    }

    mod test_store {
        use super::*;
        #[derive(Default)]
        pub struct Map(pub BTreeMap<String, Vec<u8>>);
    }

    #[test]
    fn put_get_delete_over_the_wire() {
        let os = MockOs::new();
        serve(&os);
        let mut s = Secret::connect(&os).unwrap();
        s.put("host key", b"key bytes", Persist::Session).unwrap();
        assert_eq!(s.held(), Ok(1));
        let mut out = [0u8; 32];
        assert_eq!(s.get("host key", &mut out), Ok(9));
        assert_eq!(&out[..9], b"key bytes");
        let mut small = [0u8; 4];
        assert_eq!(s.get("host key", &mut small), Err(Error::TOO_BIG));
        assert_eq!(small, [0; 4], "nothing was copied");
        s.delete("host key").unwrap();
        assert_eq!(s.get("host key", &mut out), Err(Error::NOENT));
    }

    #[test]
    fn a_persistent_request_is_refused_and_nothing_is_kept() {
        let os = MockOs::new();
        serve(&os);
        let mut s = Secret::connect(&os).unwrap();
        assert_eq!(s.put("k", b"v", Persist::Persistent), Err(Error(crate::abi::err::ENOTSUP)));
        assert_eq!(s.held(), Ok(0));
    }

    #[test]
    fn info_says_whether_persistence_is_there_and_purge_names_the_app() {
        let os = MockOs::new();
        serve(&os);
        let mut s = Secret::connect(&os).unwrap();
        s.put("k", b"v", Persist::Session).unwrap();
        assert_eq!(s.persistent(), Ok(false));
        assert_eq!(s.purge_app("mesh"), Ok(1));
        assert_eq!(s.purge_app("other"), Err(Error(crate::abi::err::EPERM)));
    }

    #[test]
    fn a_wrong_reply_is_a_protocol_error() {
        let os = MockOs::new();
        os.serve(id::SECRET, |_, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            reply(&h, &Reply::Deleted, None)
        });
        let mut s = Secret::connect(&os).unwrap();
        let mut out = [0u8; 8];
        assert_eq!(s.get("k", &mut out), Err(Error::PROTO));
        assert_eq!(s.held(), Err(Error::PROTO));
        assert_eq!(s.put("k", b"v", Persist::Session), Err(Error::PROTO));
    }
}
