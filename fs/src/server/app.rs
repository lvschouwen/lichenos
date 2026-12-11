//! What an installed app sees of the card (#634, #838): its own data directory, and nothing it can name beside it.
//!
//! The kernel says which installed app a pid is (`Medium::app_of`); nothing the app sends does. Its `/sd/data` is the
//! volume's `/data/<id>`, made at its first request, and its capability's prefix is that directory, so a path is checked
//! twice: the rebasing here, and the engine's scope gate.
use super::{volume_path, Fail};
use crate::path::MAX_PATH;
use crate::{Backend, Capability, FsError, FsService, Rights};
use lichen_abi::err;
use lichen_abi::svc::blk::APP_MAX;

/// Where every app's private directory lives, and the name an app sees its own under.
const DATA: &str = "/data";

/// The installed app behind a connection; empty for a connection the policy admitted.
#[derive(Clone, Copy)]
pub(super) struct App {
    id: [u8; APP_MAX],
    len: u8,
}

impl App {
    pub(super) const NONE: App = App { id: [0; APP_MAX], len: 0 };

    /// The app of `ask`, which writes the id and returns its length. None for no app, or an id that is not one plain
    /// path component (the kernel's ids are; this does not rely on it).
    pub(super) fn of(ask: impl FnOnce(&mut [u8; APP_MAX]) -> usize) -> Option<App> {
        let mut id = [0u8; APP_MAX];
        let len = ask(&mut id).min(APP_MAX);
        let plain = |s: &str| !matches!(s, "" | "." | "..") && !s.contains('/');
        let ok = core::str::from_utf8(&id[..len]).is_ok_and(plain);
        ok.then_some(App { id, len: len as u8 })
    }

    pub(super) const fn is_some(&self) -> bool {
        self.len != 0
    }

    /// `/data/<id>` followed by `rest` (empty, or starting with `/`).
    fn join<'a>(&self, rest: &str, out: &'a mut [u8; MAX_PATH]) -> Result<&'a str, Fail> {
        let mut n = 0;
        for part in [DATA.as_bytes(), b"/", &self.id[..self.len as usize], rest.as_bytes()] {
            let slot = out.get_mut(n..n + part.len()).ok_or(Fail::Errno(err::ENAMETOOLONG))?;
            slot.copy_from_slice(part);
            n += part.len();
        }
        core::str::from_utf8(&out[..n]).map_err(|_| Fail::Errno(err::EINVAL))
    }

    /// The volume path of the app path `path`: a policy peer's as it is, an app's rebased (EACCES outside `/sd/data`).
    pub(super) fn resolve<'a>(&self, path: &'a str, out: &'a mut [u8; MAX_PATH]) -> Result<&'a str, Fail> {
        let p = volume_path(path)?;
        if !self.is_some() {
            return Ok(p);
        }
        match p.strip_prefix(DATA) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => self.join(rest, out),
            _ => Err(Fail::Errno(err::EACCES)),
        }
    }

    /// The app's capability on `v`, its directory made if it is not there.
    pub(super) fn grant<'m, B: Backend<'m, FILES>, const FILES: usize>(
        &self,
        v: &mut FsService<'m, B, FILES>,
    ) -> Result<Capability, Fail> {
        let mut buf = [0u8; MAX_PATH];
        let dir = self.join("", &mut buf)?;
        let root = v.grant("/", Rights::READ_WRITE)?;
        let made = v.mkdir(&root, dir);
        let _ = v.revoke(root);
        match made {
            Ok(()) | Err(FsError::Exists) => Ok(v.grant(dir, Rights::READ_WRITE)?),
            Err(e) => Err(e.into()),
        }
    }
}
