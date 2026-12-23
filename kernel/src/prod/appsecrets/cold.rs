//! The cold side of `appsecrets`: identity, the two stores and the wire.
use super::Cmd;
use crate::global::Global;
use crate::kprintln;
use crate::placeflash::{PlaceFlash, SCRATCH};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::secret::{Request, VALUE_MAX};
use lichen_abi::wire::WireError;
use lichen_abi::{err, wipe};
use lichen_kcore::ipc::{ConnInfo, Moved, SvcOut, MSG_MAX};
use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::secrets::{AppId, Store, SYSTEM_PUBLISHER};
use lichen_kcore::secretsvc::{handle, Caller};
use lichen_kcore::secretvault::{Instances, Vault, WriteBudget};
use lichen_kcore::sysdata;

const PLACES: usize = crate::sched::MAX_PROCS;

/// Who the card image started at each process index is (`launched`).
static WHO: Global<Instances<PLACES>> = Global::new(Instances::new());
static BUDGET: Global<WriteBudget> = Global::new(WriteBudget::new());
/// The session secrets: a PSRAM block of the kernel's own, taken at the first request (0: not yet).
static SESSION: AtomicUsize = AtomicUsize::new(0);

pub(super) fn run(cmd: &mut Cmd<'_>) {
    match cmd {
        Cmd::Call { c, buf, len, out } => **out = call(c, buf, *len),
        Cmd::Launched { place, app, image } => {
            let who = image.map(|image| {
                let sha = lichen_kcore::sha::sha256_parts(&[image]);
                with_vault(|v| v.attest(app, &sha))
            });
            // SAFETY: core 0's serve pass only, as every user of these statics.
            unsafe { WHO.get() }.set(*place, who);
        }
        Cmd::Installed { app, publisher, sha, wanted, ok } => {
            let done = with_vault(|v| if *wanted { v.pin(app, *publisher, sha) } else { v.unpin(app) });
            **ok = done.is_ok();
        }
        #[cfg(feature = "dev-pkgapp")]
        Cmd::Removed { app } => {
            if let Some(s) = session() {
                s.purge_where(|o| o.name() == app.as_bytes() && o.publisher() != SYSTEM_PUBLISHER);
            }
            revoke(app);
            use lichen_kcore::secretsvc::Persisted;
            if with_vault(|v| v.purge(app)).is_err() {
                kprintln!("secrets: could not purge {app}");
            }
        }
    }
}

fn with_vault<T>(f: impl FnOnce(&mut Vault<'_, PlaceFlash>) -> T) -> T {
    let mut secrets = PlaceFlash(sysdata::SECRETS);
    let mut keys = PlaceFlash(sysdata::SECRETS_KEY);
    let mut pins = PlaceFlash(sysdata::SECRET_PINS);
    // SAFETY: core 0's serve pass only, one request at a time; the borrows end with this call.
    let (scratch, budget) = unsafe { (SCRATCH.get(), BUDGET.get()) };
    f(&mut Vault {
        secrets: &mut secrets,
        keys: &mut keys,
        pins: &mut pins,
        scratch,
        entropy: crate::prod::key_material,
        budget,
        now_ms: (crate::timebase::now_us() / 1000) as u32,
    })
}

/// The session store, built in its block at the first use. None: PSRAM is not ready or has no room.
fn session() -> Option<&'static mut Store> {
    let mut p = SESSION.load(Relaxed);
    if p == 0 {
        let size = core::mem::size_of::<Store>();
        match crate::psram::alloc_kernel(Kind::Data, size, Purpose::KernelData, Life::Service) {
            Ok((_, b)) => {
                p = CACHED_BASE + b.off;
                // SAFETY: a kernel block of at least `size_of::<Store>()` bytes, page aligned, held by nothing else.
                unsafe { Store::init_at(p as *mut Store) };
                SESSION.store(p, Relaxed);
            }
            Err(Error::Dirty | Error::NotReady) => return None,
            Err(_) => {
                kprintln!("secrets: no PSRAM block");
                return None;
            }
        }
    }
    // SAFETY: initialised above or at an earlier first use; core 0 alone calls in here, one reference at a time.
    Some(unsafe { &mut *(p as *mut Store) })
}

/// A removed app may still run: it keeps nothing from here on.
fn revoke(app: &str) {
    // SAFETY: as in `run`.
    unsafe { WHO.get() }.revoke(|i| {
        let mut name = [0; lichen_abi::svc::blk::APP_MAX];
        let n = crate::prod::plaunch::identity(i, &mut name);
        n != 0 && name[..n] == *app.as_bytes()
    });
}

/// The kernel's word on the caller: its identity and whether it may persist. EPERM: not an app; EAGAIN: it is still
/// starting.
fn caller(c: &ConnInfo) -> Result<(Caller, bool), isize> {
    let place = usize::from(lichen_abi::kobj::pid_place(c.pid));
    let i = place.checked_sub(crate::sched::MAX_PROCS).ok_or(err::EPERM)?;
    // two core apps share place 3 (#864): the launcher's book says which runs there, the place never does
    if let Some(name) = lichen_kcore::procman::core_app_at(i, crate::prod::plaunch::name_of(i, c.pid)) {
        let id = AppId::new(name, SYSTEM_PUBLISHER).ok_or(err::EPERM)?;
        return Ok((Caller { id, caps: c.caps, system: true }, true));
    }
    let mut name = [0; lichen_abi::svc::blk::APP_MAX];
    let n = crate::prod::plaunch::identity_of(c.pid, &mut name)?;
    // SAFETY: as in `run`.
    let who = unsafe { WHO.get() }.get(i).ok_or(err::EPERM)?;
    let name = core::str::from_utf8(&name[..n]).map_err(|_| err::EPERM)?;
    let id = AppId::new(name, who.publisher).ok_or(err::EPERM)?;
    Ok((Caller { id, caps: c.caps, system: false }, who.attested))
}

fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    let mut val = [0u8; VALUE_MAX];
    let out = answer(c, buf, len, &mut val);
    wipe(&mut val);
    // the request may have held a value: what the reply does not overwrite is wiped, on every path
    let keep = match out {
        SvcOut::Reply { len, .. } => (len as usize).min(MSG_MAX),
        _ => 0,
    };
    wipe(&mut buf[keep..]);
    out
}

fn answer(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize, val: &mut [u8; VALUE_MAX]) -> SvcOut {
    let (h, reply) = {
        let (h, req) = match decode::<Request>(&buf[..len.min(MSG_MAX)]) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        let (who, persists) = match caller(c) {
            Ok(w) => w,
            Err(e) => return SvcOut::Fail(e),
        };
        let Some(store) = session() else { return SvcOut::Fail(err::EAGAIN) };
        // a purge reaches the persisted store whoever asks; `handle` refuses all but a system app
        let done = with_vault(|v| handle(store, persists.then_some(v), &who, req, val));
        if let (Ok(_), Request::Purge { app }) = (&done, req) {
            revoke(app);
        }
        match done {
            Ok(r) => (h, r),
            Err(e) => return SvcOut::Fail(e),
        }
    };
    match encode_at(&reply, h.version, h.txn, buf) {
        Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
        Err(_) => SvcOut::Fail(err::EINVAL),
    }
}
