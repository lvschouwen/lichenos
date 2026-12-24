//! The app secret service's kernel side (#772, `id::SECRET`): `kcore::secretsvc` behind the IPC router, the persisted
//! secrets and the pins in their sysdata places. The kernel holds it because only the kernel can say who is calling: the
//! caller's process place names a system app, or a card app whose image was hashed at its launch.
//!
//! All of it runs on core 0 (the serve pass), as one cold entry. A persisted write is a sector erase and a rewrite
//! (datasheet bound 400 ms, typical 45 ms), and apps get few of them (`secretvault::WriteBudget`). Nothing here prints a
//! name of a secret, a value or a key.
use lichen_abi::err;
use lichen_abi::svc::id;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

mod cold;

/// One thing asked of the cold code.
pub(crate) enum Cmd<'a> {
    Call {
        c: &'a ConnInfo,
        buf: &'a mut [u8; MSG_MAX],
        len: usize,
        out: &'a mut SvcOut,
    },
    Launched {
        place: usize,
        app: &'a str,
        image: Option<&'a [u8]>,
    },
    /// An install's end: the package install job's (prod) and the dev console's.
    Installed {
        app: &'a str,
        publisher: [u8; 8],
        sha: &'a [u8; 32],
        wanted: bool,
        ok: &'a mut bool,
    },
    Vouched {
        app: &'a str,
        sha: &'a [u8; 32],
        yes: &'a mut bool,
    },
    Removed {
        app: &'a str,
        ok: &'a mut bool,
    },
}

crate::kcold_fn!(17, __kcold_entry_17, cold_run(cmd: *mut Cmd<'static>) -> () {
    // SAFETY: `run` passes its own live command for this call.
    cold::run(unsafe { &mut *cmd })
});

/// False when the cold code is not there (a load-ram boot): nothing happened.
fn run(mut cmd: Cmd<'_>) -> bool {
    cold_run((&raw mut cmd).cast()).is_ok()
}

/// A card app's image is about to start at process index `place`: who it is gets decided from its bytes (None: its
/// grant asks for no secrets, and the place gets no identity).
#[cfg(feature = "blk")]
#[allow(dead_code)] // the images without the card start none
pub(super) fn launched(place: usize, app: &str, image: Option<&[u8]>) {
    run(Cmd::Launched { place, app, image });
}

/// A signed package's ELF is installed: vouch for it (`wanted`: its grants hold `APP_SECRETS`), or stop vouching. What
/// another publisher's copy kept goes, and its access before that. False when that did not work, twice: the app keeps
/// secrets for the session only until it is installed again.
pub(super) fn installed(app: &str, publisher: [u8; 8], sha: &[u8; 32], wanted: bool) -> bool {
    let mut ok = false;
    run(Cmd::Installed { app, publisher, sha, wanted, ok: &mut ok }) && ok
}

/// Whether the kernel vouches for the ELF with the hash `sha` as the installed app `app`.
pub(super) fn vouched(app: &str, sha: &[u8; 32]) -> bool {
    let mut yes = false;
    run(Cmd::Vouched { app, sha, yes: &mut yes }) && yes
}

/// The card app was removed: what it kept goes with it. False when that did not work.
#[cfg(feature = "blk")]
#[allow(dead_code)] // as `launched`
pub(super) fn removed(app: &str) -> bool {
    let mut ok = false;
    run(Cmd::Removed { app, ok: &mut ok }) && ok
}

/// The router's face of the service.
pub struct SecretHub;

impl Services for SecretHub {
    fn exists(&self, service: u16) -> bool {
        service == id::SECRET
    }
    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let mut out = SvcOut::Fail(err::ENODEV);
        run(Cmd::Call { c, buf, len, out: &mut out });
        out
    }
    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _svc: u16, _c: &ConnInfo) {}
    fn rejected(&mut self, _svc: u16, _give: Moved) {}
    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}
