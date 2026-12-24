//! The process manager's core (#634): list, start and kill over the lifecycle book (`life::Book`), plus what the book
//! does not know: each place's app name and grant. Pure logic; the kernel's reaper (core 0) will own one `Procs` in
//! place of its bare `Book` (#634 increment 2), so there is still one book and one start path.
//!
//! - **Places:** one place per app (`begin` takes no group): #749's groups are the reaper's `life::link_group` and
//!   `Book::begin_group`, and an image linked for a group is refused by the single-place loader (`image::validate`
//!   `PlaceLen`; rev-634c L2).
//! - **Start** (`begin`): an SD app never takes a system place (`SYSTEM_PLACES`: images are linked for fixed places,
//!   so a count would let an SD app lock a system image out of its own, rev-634 M2; the earlier count of reserved
//!   places is gone, rev-634b L1 L3: with the places kept by number it only cost SD places). Its name is `[a-z0-9._-]` and never a built-in app's, and no name runs twice; then the book's own checks
//!   (`Book::begin_start`, the one call site). A refused start leaves nothing behind.
//! - **Check stages** link their test images (workers, rogue, attacker) at places 4-9, which are SD places: a check
//!   build must keep SD loading off while they are placed (rev-634b L2; the wiring that enforces it is #634
//!   increment 2).
//! - **End:** the place's entry stays until the book has the place free again (reaped, or a start that failed), so
//!   `list` shows a process from its start to its reap.
//! - **Kill:** the book's (`Book::kill`): Ok(true) once, to send OP_KILL.
use crate::grant::Grant;
use crate::life::{Book, LifeError, Phase, Reap};
use crate::sched::End;
use lichen_abi::manifest::Origin;
use lichen_abi::svc::proc::NAME_MAX;

/// The kernel's process slots (kernel `sched::MAX_PROCS`, asserted there): places past them never run.
pub const PROC_SLOTS: usize = 16;
/// The places and process indices system images own, bit n = place n: the core apps' (`CORE_APPS`) at 0-2 and the services'
/// indices (`SERVICE_BASE`). An SD app is never started there and never linked there (`elf::sd_place_of`; the SDK's default
/// place is 8).
pub const CORE_APP_PLACES: u32 = 0b111;
pub const SYSTEM_PLACES: u32 = CORE_APP_PLACES | SERVICE_INDICES;
/// The process indices of the system services (#782, ADR-001): `SERVICE_SLOTS` of them from `SERVICE_BASE`, between the
/// core apps (0-2) and the SD apps and groups (8-15, a whole 8-place group stays free). A service's index is its ordinal
/// among the table's `Service` entries; its system place is the table's own. All five are in use since the audio service
/// (#874). A sixth needs a larger process table, or Settings at the shared place too.
pub const SERVICE_BASE: usize = 3;
pub const SERVICE_SLOTS: usize = 5;
pub const SERVICE_INDICES: u32 = ((1 << SERVICE_SLOTS) - 1) << SERVICE_BASE;
const _: () = assert!(SERVICE_BASE + SERVICE_SLOTS <= 8, "services run into the group block at 8-15");
const _: () = assert!(CORE_APP_PLACES & SERVICE_INDICES == 0, "a core app and a service at one process index");
const _: () = assert!(PROC_SLOTS <= crate::life::PLACES && SYSTEM_PLACES >> PROC_SLOTS == 0);
/// The built-in core apps (#711) by the names of their manifests, without looking at capitals, and the places their images are linked for: every one is a system place, so no SD
/// app can ever hold a core app's place (rev-634b L2).
pub const CORE_APPS: [(&str, usize); 9] = [
    ("home", 0),
    ("settings", 1),
    ("status", 2),
    ("updater", 2),
    ("apps", 2),
    ("wi-fi", 2),
    ("files", 2),
    ("logs", 2),
    ("notices", 2),
];
/// The place (and process index) of core app `ordinal` in table order. The launch-only core apps from Status on share place
/// 2 (#864, #874): Home has the app in front closed before it opens another, so two of them never run beside each other. A
/// place holds one process at a time; what a process is (its table entry, grant, pid, name) never comes from the place.
pub const fn core_place(ordinal: usize) -> usize {
    CORE_APPS[ordinal].1
}
/// Core apps from this ordinal on (table order) are launch-only (`launch`, #841); the ones before it start at boot.
pub const RESIDENT: usize = 1;
/// Whether core app `ordinal` is started by the supervisor at boot.
pub const fn resident(ordinal: usize) -> bool {
    ordinal < RESIDENT
}
const _: () = {
    let mut i = 0;
    while i < CORE_APPS.len() {
        assert!(CORE_APPS[i].1 < PROC_SLOTS && SYSTEM_PLACES & (1 << CORE_APPS[i].1) != 0, "a core app at an SD place");
        i += 1;
    }
};

/// Which core app a process at `place` is. `launched` is the name the launcher's book gives the process there (empty or
/// "?" for a resident app such as Home, which the supervisor starts). A place is not an identity: most
/// core apps share place 2 (#864), so a launched app is known by its name and only a resident one by its place. None for an SD
/// app or a service.
pub fn core_app_at(place: usize, launched: &str) -> Option<&'static str> {
    if let Some(&(name, _)) = CORE_APPS.iter().find(|a| a.0.eq_ignore_ascii_case(launched)) {
        return Some(name);
    }
    let resident = CORE_APPS.iter().take(RESIDENT).find(|a| a.1 == place);
    resident.map(|a| a.0)
}

/// May an SD app run at place `i`: inside the process table, outside `SYSTEM_PLACES`.
pub const fn sd_place(i: usize) -> bool {
    i < PROC_SLOTS && SYSTEM_PLACES & (1 << i) == 0
}

/// May a process loaded from `origin` be installed at place `i` (the kernel's last check, `loader::install`): a
/// system app anywhere in the table, an SD app only at an SD place.
pub const fn may_install(origin: Origin, i: usize) -> bool {
    match origin {
        Origin::System => i < PROC_SLOTS,
        Origin::Sd => sd_place(i),
    }
}

/// Run `attempt` again while it fails with a `dirty` error and `pump` says there is time left (rev-750 L5): after
/// boot every heap page is dirty, so a start whose heap block waits for the deferred zeroing (`palloc::Error::Dirty`)
/// is not a refusal, only too early. `pump` runs one scrub pass (and checks the deadline: false gives up); any other
/// error, or the last dirty one, comes back as it is. Every launcher (the proc service, the console's run, the boot
/// start) goes through this one loop.
pub fn retry_dirty<T, E>(
    mut attempt: impl FnMut() -> Result<T, E>,
    dirty: impl Fn(&E) -> bool,
    mut pump: impl FnMut() -> bool,
) -> Result<T, E> {
    loop {
        match attempt() {
            Err(e) if dirty(&e) && pump() => {}
            r => return r,
        }
    }
}

/// An SD app's name: 1..=`NAME_MAX` of `[a-z0-9._-]`, so the shadow check's exact match cannot be dodged by case,
/// spaces or invisible characters and a console prints it as it is (rev-634 L2). No dot at the end: FAT drops it, so the
/// files would be another app's than the name (#892).
pub fn sd_name_ok(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && !name.ends_with('.')
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcError {
    Life(LifeError),
    /// An SD app named like a built-in app (#516: SD app ids may not shadow built-in ids).
    Shadow,
    /// An app of this name holds that place already (one live instance per app).
    Running(usize),
    /// An empty or over-long name, or an SD app's name that `sd_name_ok` refuses.
    Name,
    /// An SD app at a system place (`SYSTEM_PLACES`) or past the process table.
    SystemPlace,
}
impl From<LifeError> for ProcError {
    fn from(e: LifeError) -> Self {
        ProcError::Life(e)
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    name: [u8; NAME_MAX],
    len: u8,
    grant: Grant,
}
impl Entry {
    fn name(&self) -> &str {
        // only ever set from a &str, cut at a length that fits (`begin` refuses longer)
        core::str::from_utf8(&self.name[..self.len as usize]).unwrap_or("?")
    }
}

/// One row of `list`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    pub place: usize,
    pub name: &'a str,
    pub phase: Phase,
    pub origin: Origin,
    pub caps: u32,
}

pub struct Procs<const N: usize> {
    book: Book<N>,
    entries: [Option<Entry>; N],
}

impl<const N: usize> Procs<N> {
    pub const fn new() -> Self {
        Self { book: Book::new(), entries: [None; N] }
    }

    /// The book, read only (counters, settled).
    pub fn book(&self) -> &Book<N> {
        &self.book
    }

    /// Places with nothing in them.
    pub fn free(&self) -> usize {
        self.book.count(Phase::Free)
    }

    /// The place a live app called `name` holds.
    pub fn find(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.is_some_and(|e| e.name() == name))
    }

    /// Begin a start of app `name` with `grant` at place `i` (see the module doc). `builtin`: the names of the
    /// built-in apps an SD app may not take.
    pub fn begin(&mut self, i: usize, name: &str, grant: Grant, builtin: &[&str]) -> Result<(), ProcError> {
        let sd = grant.origin == Origin::Sd;
        if name.is_empty() || name.len() > NAME_MAX || (sd && !sd_name_ok(name)) {
            return Err(ProcError::Name);
        }
        if sd && builtin.contains(&name) {
            return Err(ProcError::Shadow);
        }
        if sd && !sd_place(i) {
            return Err(ProcError::SystemPlace);
        }
        if let Some(p) = self.find(name) {
            return Err(ProcError::Running(p));
        }
        self.book.begin_start(i)?;
        let mut e = Entry { name: [0; NAME_MAX], len: name.len() as u8, grant };
        e.name[..name.len()].copy_from_slice(name.as_bytes());
        self.entries[i] = Some(e);
        Ok(())
    }

    /// The place is free again: its entry goes.
    fn freed(&mut self, i: usize) {
        if self.book.phase(i) == Some(Phase::Free)
            && let Some(e) = self.entries.get_mut(i)
        {
            *e = None;
        }
    }

    pub fn start_failed(&mut self, i: usize) -> Result<(), LifeError> {
        self.book.start_failed(i)?;
        self.freed(i);
        Ok(())
    }

    pub fn sent(&mut self, i: usize, seq: u32) -> Result<(), LifeError> {
        self.book.sent(i, seq)
    }

    pub fn started(&mut self, i: usize, ok: bool, seq: u32) -> Result<(), LifeError> {
        self.book.started(i, ok, seq)
    }

    pub fn started_at_boot(&mut self, i: usize) -> Result<(), LifeError> {
        self.book.started_at_boot(i)
    }

    pub fn kill(&mut self, i: usize) -> Result<bool, LifeError> {
        self.book.kill(i)
    }

    pub fn ended(&mut self, i: usize, end: End) -> Result<(), LifeError> {
        self.book.ended(i, end)
    }

    pub fn reaped(&mut self, i: usize, r: Reap) -> Result<bool, LifeError> {
        let free = self.book.reaped(i, r)?;
        self.freed(i);
        Ok(free)
    }

    /// The grant of the app at place `i` (None: nothing there).
    pub fn grant(&self, i: usize) -> Option<Grant> {
        self.entries.get(i).copied().flatten().map(|e| e.grant)
    }

    /// Every place that holds an app, from its start to its reap.
    pub fn list(&self) -> impl Iterator<Item = Row<'_>> + '_ {
        self.entries.iter().enumerate().filter_map(move |(place, e)| {
            let e = e.as_ref()?;
            Some(Row {
                place,
                name: e.name(),
                phase: self.book.phase(place)?,
                origin: e.grant.origin,
                caps: e.grant.caps,
            })
        })
    }
}

impl<const N: usize> Default for Procs<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
