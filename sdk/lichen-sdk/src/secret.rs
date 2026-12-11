//! The app secret service (secret, service 14, #772): a place for an app's credentials (a key, a token) that no other app
//! can read. The manifest names `id::SECRET` and asks `cap::APP_SECRETS` (an SD app may).
//!
//! **Session only.** What is stored lives until the badge reboots or the app is removed or cleared; a persistent request
//! is refused (`NOTSUP`) and nothing is kept, so an app that wants its credential back after a reboot must ask its user
//! again. There is no reviewed protection for a stored secret yet, and a plaintext copy on the card is never an option.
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

    /// How many secrets this app holds. Persistence never exists yet.
    pub fn held(&mut self) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Info, &mut b)? {
            Reply::Info { held, .. } => Ok(usize::from(held)),
            _ => Err(Error::PROTO),
        }
    }

    /// Keeps `value` under `key` for this session (replacing an older one). `Persist::Persistent` is `NOTSUP`.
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
