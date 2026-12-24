//! What an installed app sees of the card (#634, #838, #877): its own data directory, its own read-only assets, and nothing
//! it can name beside them.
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

/// The app's read-only assets, as the volume's `/apps/<id>/assets` (put there by the installer), seen as `/sd/assets`.
const ASSETS: &str = "assets";
const APPS: &str = "/apps";

/// Where the owner puts packages with a computer (#985), on the bulk volume.
pub(super) const PACKAGES: &str = "/packages";

/// Whether the volume path `p` is `/packages` or below it.
pub(super) fn in_packages(p: &str) -> bool {
    p.strip_prefix(PACKAGES).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The installed app behind a connection; empty for a connection the policy admitted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct App {
    id: [u8; APP_MAX],
    len: u8,
}

impl App {
    pub(super) const NONE: App = App { id: [0; APP_MAX], len: 0 };

    /// The app of `ask`, which writes the id and returns its length. EACCES for no app, an id that is not one plain
    /// path component (the kernel's ids are; this does not rely on it) or a kernel that cannot say; EAGAIN stays, so
    /// that an app whose start is not booked yet asks again.
    pub(super) fn of(ask: impl FnOnce(&mut [u8; APP_MAX]) -> Result<usize, isize>) -> Result<App, isize> {
        let mut id = [0u8; APP_MAX];
        let len = match ask(&mut id) {
            Err(err::EAGAIN) => return Err(err::EAGAIN),
            n => n.unwrap_or(0).min(APP_MAX),
        };
        let plain = |s: &str| !matches!(s, "" | "." | "..") && !s.contains('/');
        let ok = core::str::from_utf8(&id[..len]).is_ok_and(plain);
        ok.then_some(App { id, len: len as u8 }).ok_or(err::EACCES)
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

    /// `/apps/<id>/assets` followed by `rest` (empty, or starting with `/`).
    fn join_assets<'a>(&self, rest: &str, out: &'a mut [u8; MAX_PATH]) -> Result<&'a str, Fail> {
        let mut n = 0;
        let id = &self.id[..self.len as usize];
        for part in [APPS.as_bytes(), b"/", id, b"/", ASSETS.as_bytes(), rest.as_bytes()] {
            let slot = out.get_mut(n..n + part.len()).ok_or(Fail::Errno(err::ENAMETOOLONG))?;
            slot.copy_from_slice(part);
            n += part.len();
        }
        core::str::from_utf8(&out[..n]).map_err(|_| Fail::Errno(err::EINVAL))
    }

    /// Like `resolve`, and says which of the app's two capabilities the path belongs to: `true` for `/sd/assets` (the
    /// read-only one). The id in the path is always this connection's own, from the kernel's attestation. For a policy
    /// peer that has a `second` capability it is the one on `PACKAGES`.
    pub(super) fn route<'a>(
        &self,
        second: bool,
        path: &'a str,
        out: &'a mut [u8; MAX_PATH],
    ) -> Result<(bool, &'a str), Fail> {
        let p = volume_path(path)?;
        if !self.is_some() {
            return Ok((second && in_packages(p), p));
        }
        let under = |name: &str| match p.strip_prefix(name) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => Some(rest),
            _ => None,
        };
        if let Some(rest) = under(DATA) {
            return self.join(rest, out).map(|p| (false, p));
        }
        match p.strip_prefix('/').and_then(|q| q.strip_prefix(ASSETS)) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => self.join_assets(rest, out).map(|p| (true, p)),
            _ => Err(Fail::Errno(err::EACCES)),
        }
    }

    /// The app's read-only capability on its assets directory (which need not exist: opening then says ENOENT).
    pub(super) fn grant_assets<'m, B: Backend<'m, FILES>, const FILES: usize>(
        &self,
        v: &mut FsService<'m, B, FILES>,
    ) -> Result<Capability, Fail> {
        let mut buf = [0u8; MAX_PATH];
        let dir = self.join_assets("", &mut buf)?;
        Ok(v.grant(dir, Rights::READ)?)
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
