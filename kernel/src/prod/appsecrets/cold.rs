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
use lichen_kcore::secretsvc::{handle, purges, Caller, Vouch};
use lichen_kcore::secretvault::{self, Attested, Instances, Vault, WriteBudget};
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
                attest(app, &sha)
            });
            // SAFETY: core 0's serve pass only, as every user of these statics.
            unsafe { WHO.get() }.set(*place, who);
        }
        Cmd::Installed { app, publisher, sha, wanted, ok } => {
            let pin = wanted.then_some(*sha);
            // SAFETY: as above; the vault holds other statics.
            let who = unsafe { WHO.get() };
            let done = with_vault(|v| secretvault::installed(who, runs(app), kept(), v, (app, *publisher), pin));
            **ok = done.is_ok();
        }
        Cmd::Vouched { app, sha, yes } => **yes = attest(app, sha).vouch == Vouch::Yes,
        #[cfg(feature = "dev-pkgapp")]
        Cmd::Removed { app } => {
            // SAFETY: as above.
            let who = unsafe { WHO.get() };
            if with_vault(|v| secretvault::removed(who, runs(app), kept(), v, app)).is_err() {
                kprintln!("secrets: could not purge {app}");
            }
        }
    }
}

#[inline(never)]
fn attest(app: &str, sha: &[u8; 32]) -> Attested {
    with_vault(|v| v.attest(app, sha))
}

/// The wrapping uptime the write budget counts in. Its own function: `with_vault` is compiled into every user.
#[inline(never)]
fn uptime_ms() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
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
        now_ms: uptime_ms(),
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

/// The session store when a request has built it; without one there is nothing to forget.
fn kept() -> Option<&'static mut Store> {
    if SESSION.load(Relaxed) == 0 {
        None
    } else {
        session()
    }
}

/// Whether the app `app` runs at a process index.
fn runs(app: &str) -> impl Fn(usize) -> bool + '_ {
    move |i| {
        let mut name = [0; lichen_abi::svc::blk::APP_MAX];
        let n = crate::prod::plaunch::identity(i, &mut name);
        n != 0 && name[..n] == *app.as_bytes()
    }
}

/// The kernel's word on the caller: its identity and whether it may persist. EPERM: not an app; EAGAIN: it is still
/// starting.
fn caller(c: &ConnInfo) -> Result<Caller, isize> {
    let place = usize::from(lichen_abi::kobj::pid_place(c.pid));
    let i = place.checked_sub(crate::sched::MAX_PROCS).ok_or(err::EPERM)?;
    // core apps share a place (#864): the launcher's book says which runs there, the place never does
    if let Some(name) = lichen_kcore::procman::core_app_at(i, crate::prod::plaunch::name_of(i, c.pid)) {
        let id = AppId::new(name, SYSTEM_PUBLISHER).ok_or(err::EPERM)?;
        return Ok(Caller { id, caps: c.caps, system: true, vouch: Vouch::Yes });
    }
    let mut name = [0; lichen_abi::svc::blk::APP_MAX];
    let n = crate::prod::plaunch::identity_of(c.pid, &mut name)?;
    // SAFETY: as in `run`.
    let who = unsafe { WHO.get() }.get(i).ok_or(err::EPERM)?;
    let name = core::str::from_utf8(&name[..n]).map_err(|_| err::EPERM)?;
    let id = AppId::new(name, who.publisher).ok_or(err::EPERM)?;
    Ok(Caller { id, caps: c.caps, system: false, vouch: who.vouch })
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
        let who = match caller(c) {
            Ok(w) => w,
            Err(e) => return SvcOut::Fail(e),
        };
        // first the access, whatever comes of the rest: a copy that still runs writes nothing after the purge
        if let Some(app) = purges(&who, &req) {
            // SAFETY: as in `run`.
            unsafe { WHO.get() }.revoke(None, runs(app));
        }
        let Some(store) = session() else { return SvcOut::Fail(err::EAGAIN) };
        match with_vault(|v| handle(store, v, &who, req, val)) {
            Ok(r) => (h, r),
            Err(e) => return SvcOut::Fail(e),
        }
    };
    match encode_at(&reply, h.version, h.txn, buf) {
        Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
        Err(_) => SvcOut::Fail(err::EINVAL),
    }
}
