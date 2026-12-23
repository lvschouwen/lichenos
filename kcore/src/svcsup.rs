//! The service supervisor (#782, ADR-001 section 6): which table entries run as services, in table order, and when
//! each is (re)started. Pure bookkeeping: the kernel executes the actions (`Start`) on core 0 and reports back what
//! happened, with the time; nothing here waits (invariant 12).
//!
//! A service's process index is `SERVICE_BASE` plus its ordinal among the `Service` entries of the table: the slots
//! between the core apps and the SD apps and groups at 8-15 (`procman::SERVICE_INDICES`). Its system place is whatever
//! the table says and has nothing to do with the index. The restart policy is `restart::Restarter`.
//!
//! Core apps (#787) are supervised the same way: the n-th `CoreApp` entry of the table runs as process index n (the
//! core apps' own indices 0-3, `procman::CORE_APPS`), at the app-window link place (0-3) the table says, equal to the
//! index (#814). They have no service id; the supervisor keys each by `core_key(index)`, an id no service can carry
//! (`sysimg` refuses service ids from `CORE_KEY` up).
//! Both kinds share the health window (`services()`): GOOD waits for Home as it waits for gfx.
use crate::restart::{Restarter, State};
use crate::sysimg::{Role, SysTable};

pub use crate::procman::CORE_APPS;
pub use crate::procman::{SERVICE_BASE, SERVICE_SLOTS};
const MAX: usize = SERVICE_SLOTS + CORE_APPS.len();
/// The supervisor key of a core app is `CORE_KEY + its process index`; service ids stay below it.
pub const CORE_KEY: u16 = 0x8000;

/// The supervisor key of the core app running as process `index`.
pub const fn core_key(index: usize) -> u16 {
    CORE_KEY + index as u16
}

/// Whether `key` names a core app (not a service id).
pub const fn is_core_key(key: u16) -> bool {
    key >= CORE_KEY
}
/// A core app whose service is still starting or in backoff is started again after this long (ms), free of restarts.
pub const DEP_WAIT_MS: u64 = 1_000;
/// Such waits per core app at most, without a life of `restart::WELL_MS` in between: the services' own restarts (1, 4, 16 s) are over by then, so a service that is still
/// not up has failed for good and the core app's end counts (diag screen, #815).
pub const MAX_DEP_WAITS: u16 = 30;
/// Deferrals of one start at most: with the kernel's 50 ms pause, ten seconds.
pub const MAX_DEFERS: u16 = 200;

/// The process index of the service with ordinal `n` (table order among the `Service` entries).
pub const fn index_of(n: usize) -> usize {
    SERVICE_BASE + n
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    /// The table entry (position in the table), the service id, the system place.
    entry: u8,
    service: u16,
    place: u8,
    /// The process index it runs as: `index_of` its ordinal among the services, or its ordinal among the core apps.
    index: u8,
    /// Its place in the health window: table order among everything supervised.
    slot: u8,
    /// Deferrals of the start in flight (`defer`), reset when it ends: capped by `MAX_DEFERS`.
    defers: u16,
    /// Waits for a service that was not up yet (`ended`), capped by `MAX_DEP_WAITS`; a core app's.
    dep_waits: u16,
    /// The service was bound (`started`) in this life: an end then leaves existing calls with EPIPE; a service that never
    /// bound has nothing to break, and connects to it get ENOENT.
    bound: bool,
    /// This life reached the storage medium (`medium_reached`, #831): its end is then the volume's doing, not firmware's.
    /// Cleared when a life is handed out, so a life that dies before it touches the medium never inherits it.
    medium: bool,
    /// A life ended without having reached the medium (init, load, hash, ELF): firmware, for the rest of the boot. Sticky, so
    /// a later life that touches the medium cannot excuse it (#831).
    fw_fault: bool,
    r: Restarter,
}

/// What a service's end means for its clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The process was not one of the supervisor's.
    Unknown,
    /// A restart is scheduled (or the first start was still in flight).
    Restarting(u16),
    /// Out of restarts (or refused for good): the service is down for the rest of the boot. `bound`: it was bound in the life
    /// that just ended, so calls in flight got EPIPE; otherwise nothing was ever bound. Either way new connects get ENOENT.
    Failed { service: u16, bound: bool },
}

/// A start the kernel should try now: table entry `entry`, system place `place`, service id `service` (`core_key` for a
/// core app).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start {
    /// The process index the service runs as.
    pub index: usize,
    pub entry: usize,
    pub place: usize,
    pub service: u16,
}

#[derive(Debug)]
pub struct Supervisor {
    ents: [Option<Entry>; MAX],
}

impl Supervisor {
    pub const EMPTY: Supervisor = Supervisor { ents: [None; MAX] };

    /// Every entry of `table`, in table order (a parsed table has at most `SERVICE_SLOTS` services and
    /// `CORE_APPS.len()` core apps).
    pub fn new(table: &SysTable) -> Self {
        let mut s = Supervisor::EMPTY;
        let (mut services, mut cores, mut n) = (0, 0, 0);
        for (i, e) in table.iter().enumerate() {
            let (key, index) = match e.role {
                Role::Service(id) => {
                    services += 1;
                    (id, index_of(services - 1))
                }
                Role::CoreApp => {
                    cores += 1;
                    // launch-only core apps (`launch::RESIDENT`) are not supervised: the proc service starts them, and
                    // they are no part of the health window
                    if !crate::procman::resident(cores - 1) {
                        continue;
                    }
                    (core_key(crate::procman::core_place(cores - 1)), crate::procman::core_place(cores - 1))
                }
            };
            s.ents[n] = Some(Entry {
                entry: i as u8,
                service: key,
                place: e.place,
                index: index as u8,
                slot: n as u8,
                defers: 0,
                dep_waits: 0,
                bound: false,
                medium: false,
                fw_fault: false,
                r: Restarter::new(e.restart),
            });
            n += 1;
        }
        s
    }

    /// The next start due at `now`: first starts in table order, then restarts whose backoff has run out.
    pub fn next(&mut self, now: u64) -> Option<Start> {
        self.ents.iter_mut().flatten().find_map(|e| {
            if !(e.r.begin(now) || e.r.poll(now)) {
                return None;
            }
            e.medium = false;
            Some(Start {
                index: e.index as usize,
                entry: e.entry as usize,
                place: e.place as usize,
                service: e.service,
            })
        })
    }

    fn by_service(&mut self, service: u16) -> Option<&mut Entry> {
        self.ents.iter_mut().flatten().find(|e| e.service == service)
    }

    /// `service`'s running life reached the storage medium (the kernel saw the block service transfer a sector for it).
    /// Only the kernel's attested view feeds this: a service cannot claim it.
    pub fn medium_reached(&mut self, service: u16) {
        // a service already out of restarts has nothing left to excuse
        if let Some(e) = self.by_service(service).filter(|e| !e.r.is_failed()) {
            e.medium = true;
        }
    }

    /// Whether `service` is down for good AND its last life had reached the medium: a storage failure (#831). Not
    /// the firmware's fault by this evidence, so GOOD does not wait for it. A failure with no medium contact (init,
    /// load, hash, ELF) is not.
    pub fn storage_failed(&self, service: u16) -> bool {
        self.ents.iter().flatten().any(|e| e.service == service && e.medium && !e.fw_fault && e.r.is_failed())
    }

    /// The start of `service` went through: it runs.
    pub fn started(&mut self, service: u16) {
        if let Some(e) = self.by_service(service) {
            e.defers = 0;
            e.bound = true;
            e.r.started();
        }
    }

    /// The start of `service` cannot be tried yet: again at `at`, no restart spent. False once the start has been put off
    /// `MAX_DEFERS` times: the caller then counts it as failed (`start_failed`), so a start that never becomes
    /// possible (a place that is never reaped, a heap that is never scrubbed) costs restarts and ends in `Failed`.
    pub fn defer(&mut self, service: u16, at: u64) -> bool {
        let Some(e) = self.by_service(service) else { return false };
        e.defers = e.defers.saturating_add(1);
        if e.defers > MAX_DEFERS {
            return false;
        }
        e.r.defer(at);
        true
    }

    /// Whether a start of `service` is in flight: `next` handed it out and neither `started` nor an end has followed.
    /// The kernel binds the endpoint of a start's reply only then (an end that overtook its reply leaves it unbound).
    pub fn is_starting(&self, service: u16) -> bool {
        self.ents.iter().flatten().any(|e| e.service == service && e.r.state() == State::Starting)
    }

    /// The start of `service` failed for good this time: it counts as an end.
    pub fn start_failed(&mut self, service: u16, now: u64) -> Ended {
        self.end_of(service, now)
    }

    /// `service`'s image is refused for good this boot (a hash, bundle, ELF or manifest check: the same bytes fail again):
    /// `Failed` at once. A transient failure is `start_failed`.
    pub fn give_up(&mut self, service: u16) -> Ended {
        let Some(e) = self.by_service(service) else { return Ended::Unknown };
        e.fw_fault |= !e.medium;
        e.r.give_up();
        let bound = core::mem::take(&mut e.bound);
        Ended::Failed { service, bound }
    }

    /// Process `index` ended at `now`. A core app that ends while a service is still starting or in backoff most likely
    /// failed to reach it (ENOENT): it starts again after `DEP_WAIT_MS` without spending a restart, whatever its policy,
    /// at most `MAX_DEP_WAITS` times. Once every service is up or failed for good its end counts as any other (#815).
    pub fn ended(&mut self, index: usize, now: u64) -> Ended {
        let found = self.ents.iter().flatten().find(|e| e.index as usize == index).map(|e| e.service);
        let Some(s) = found else { return Ended::Unknown };
        if let Some(e) = self.by_service(s).filter(|e| e.r.ran_well(now)) {
            // its waits are for one spell of trouble, as its restarts are; both now, as a wait below counts no restart
            e.dep_waits = 0;
            e.r.refund();
        }
        if is_core_key(s)
            && self.service_pending()
            && let Some(e) = self.by_service(s).filter(|e| e.dep_waits < MAX_DEP_WAITS && !e.r.is_failed())
        {
            e.dep_waits += 1;
            e.defers = 0;
            e.bound = false;
            e.r.wait_until(now.saturating_add(DEP_WAIT_MS));
            return Ended::Restarting(s);
        }
        self.end_of(s, now)
    }

    /// The boot's GOOD is written (#863): from now on a core app that ends is started again with the services' backoff.
    /// Before GOOD it is not: a Home that ends during a trial is gone for good and withholds GOOD, so a bad image rolls
    /// back. For the same reason only now does a long life give a service or core app its restarts back (#965): during a
    /// trial a service out of restarts keeps withholding GOOD. Call it once, at the moment GOOD is behind the boot.
    pub fn good_written(&mut self) {
        for e in self.ents.iter_mut().flatten() {
            if is_core_key(e.service) {
                e.r.allow_restarts();
            }
            e.r.allow_refunds();
        }
    }

    /// Whether a service (not a core app) has yet to come up: not started, starting or waiting for a restart.
    fn service_pending(&self) -> bool {
        use crate::restart::State::{Idle, Starting, Waiting};
        self.ents
            .iter()
            .flatten()
            .any(|e| !is_core_key(e.service) && matches!(e.r.state(), Idle | Starting | Waiting { .. }))
    }

    fn end_of(&mut self, service: u16, now: u64) -> Ended {
        let Some(e) = self.by_service(service) else { return Ended::Unknown };
        e.defers = 0;
        e.fw_fault |= !e.medium;
        e.r.ended(now);
        let bound = core::mem::take(&mut e.bound);
        if e.r.is_failed() {
            Ended::Failed { service, bound }
        } else {
            Ended::Restarting(service)
        }
    }

    /// Whether `service` is down for good.
    pub fn failed(&self, service: u16) -> bool {
        self.ents.iter().flatten().any(|e| e.service == service && e.r.is_failed())
    }

    /// When `service`'s own next restart is due.
    pub fn due_of(&self, service: u16) -> Option<u64> {
        self.ents.iter().flatten().find(|e| e.service == service).and_then(|e| e.r.due())
    }

    /// Milliseconds from `now` until `service`'s own next restart (0 when none is scheduled or it is due): what the
    /// supervisor's log line prints for the service that just went down, never another service's earlier deadline.
    pub fn restart_in(&self, service: u16, now: u64) -> u64 {
        self.due_of(service).map_or(0, |d| d.saturating_sub(now))
    }

    /// The earliest restart time, for a timer.
    pub fn due(&self) -> Option<u64> {
        self.ents.iter().flatten().filter_map(|e| e.r.due()).min()
    }

    /// The process index `service` (or `core_key`) runs as, None when nothing has that key.
    pub fn index_of_service(&self, service: u16) -> Option<usize> {
        self.ents.iter().flatten().find(|e| e.service == service).map(|e| e.index as usize)
    }

    /// The key (service id, or `core_key`) and table entry of the process running as `index`, None when nothing
    /// supervised has that index.
    pub fn at_index(&self, index: usize) -> Option<(u16, usize)> {
        self.ents.iter().flatten().find(|e| e.index as usize == index).map(|e| (e.service, e.entry as usize))
    }

    /// Everything supervised in table order: (health slot, key).
    pub fn services(&self) -> impl Iterator<Item = (usize, u16)> + '_ {
        self.ents.iter().flatten().map(|e| (e.slot as usize, e.service))
    }

    /// Whether `service` runs now.
    pub fn running(&self, service: u16) -> bool {
        self.ents.iter().flatten().any(|e| e.service == service && e.r.state() == State::Running)
    }
}

/// Why a service image did not load this time (the kernel's loader maps each of its checks to one of these).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoadFail {
    /// A flash read (the bundle header or the image) failed.
    FlashRead,
    /// No staging memory was free.
    NoStaging,
    /// The bundle header read back but is not a bundle (a bad read looks like this; the bytes just came from flash).
    NoBundle,
    /// The SHA-256 of the bytes just read into PSRAM differs from the table (a flash read error or a PSRAM bit flip is
    /// a known fault class on this board, and it fails the hash once).
    HashMismatch,
    /// The image lies outside the bundle or is too large for the staging block.
    OutsideBundle,
    NoPlace,
    Elf,
    Manifest,
    /// The cold code that reads the image is not installed (a refused or missing KCOLD blob, #793): it stays so for this boot.
    ColdNotReady,
}

/// What the cold image-reading entry (`kernel/src/prod/svc.rs`, KCOLD) answers: the code is the C-ABI return value.
pub const COLD_OK: i32 = 0;
pub const COLD_HASH: i32 = 1;
pub const COLD_PLACE: i32 = 2;
pub const COLD_ELF: i32 = 3;
pub const COLD_MANIFEST: i32 = 4;

/// The cold entry's answer as a load result. An unknown code is a deterministic refusal (`Elf`, for the boot): a code this
/// kernel does not know must never read as a transient fault that backs off and retries.
pub const fn cold_result(code: i32) -> Result<(), LoadFail> {
    match code {
        COLD_OK => Ok(()),
        COLD_HASH => Err(LoadFail::HashMismatch),
        COLD_PLACE => Err(LoadFail::NoPlace),
        COLD_MANIFEST => Err(LoadFail::Manifest),
        _ => Err(LoadFail::Elf),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Retry {
    /// Transient: the next restart (1, 4, 16 s backoff) may work.
    Backoff,
    /// The same bytes fail again (a deterministic check): the service is failed for this boot.
    ForBoot,
}

/// Which load failures are worth a retry. Only deterministic image checks (range, place, ELF, manifest) are for good.
pub const fn retry_of(f: LoadFail) -> Retry {
    match f {
        LoadFail::FlashRead | LoadFail::NoStaging | LoadFail::NoBundle | LoadFail::HashMismatch => Retry::Backoff,
        LoadFail::OutsideBundle | LoadFail::NoPlace | LoadFail::Elf | LoadFail::Manifest | LoadFail::ColdNotReady => {
            Retry::ForBoot
        }
    }
}

#[cfg(test)]
mod tests;
