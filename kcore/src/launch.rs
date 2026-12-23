//! Launch-only core apps and the proc service that starts them (#841). Core app 0 (Home) is resident: the supervisor
//! (`svcsup`) starts it at boot and GOOD waits for it. The others in the booted table (`RESIDENT`) start when Home asks
//! for them with the proc service (`svc::proc`: SPAWN, STATE, KILL, WAIT) and end when they exit, fault or are killed;
//! their place is reaped (`life::Book`, the reaper) and the next launch starts it again, so a launch is always a fresh
//! instance in a clean place. The supervisor never sees them (`Supervisor::new` skips them), so they are no part of the
//! health window.
//!
//! **Apps from the card (#634)** use the same record: one more slot, for the app installed as `/apps/<id>`, launched
//! by the same calls. Its image comes from the card instead of the table (`next_load`), and its process index is the
//! place its ELF was linked for (`loaded`), one of the SD places. One at a time: the shell runs one child. A name the
//! table or a built-in app has is never looked for on the card.
//!
//! - **Who may launch:** SPAWN, which every proc op needs (`manifest::permits`), and SHELL, which only a system app
//!   from flash can hold (outside `SD_CEILING`), both from the caller's kernel-attested caps. Only the table decides what
//!   a name means, the place and the grant (caps, services, limits) are the entry's: the parent hands over nothing.
//! - **Who may ask what:** STATE, KILL and WAIT answer for the caller's own launch only, by the kernel-attested pid
//!   (`ConnInfo.pid`, not the connection: a connection that redialled after a timeout is the same parent). Anything
//!   else, a service, Home, another parent's child or a stale pid, is ENOENT.
//! - **Spawn holds the call:** the reply carries the new process's pid, which only core 1's start reply knows (`started`),
//!   and Home hands it to gfx FOCUS. A start the place is not ready for yet (its last life is still being reaped) is
//!   retried (`deferred`) for `DEFER_MAX` rounds, under the client's own deadline, before it answers EBUSY.
//! - **Cancel and orphans:** a Spawn whose caller gave up (a deadline, its end) is withdrawn if it was not sent; if it was,
//!   the app is killed as soon as it is up, so no launch outlives the parent that asked for it.
//! - **One record per app:** the last end stays until the next launch or a WAIT reaps it (STATE answers it); there is no
//!   list of ended processes to leak.
use crate::procman::{sd_name_ok, sd_place, CORE_APPS};
use crate::sched::End;
use crate::sysimg::{Role, SysTable};
use lichen_abi::msg::Header;
use lichen_abi::svc::proc::{EndReason, State};
use lichen_abi::{err, Errno};

pub use crate::procman::RESIDENT;
/// The table's launch-only apps, then the one app from the card.
const SLOTS: usize = CORE_APPS.len() - RESIDENT + 1;
const SD: usize = SLOTS - 1;
/// The card app's place before its image said which.
const NO_PLACE: u8 = u8::MAX;
const NAME_MAX: usize = lichen_abi::svc::proc::NAME_MAX;
/// A start put off for longer than this (a place still being reaped, a heap block waiting for the scrub) answers EBUSY: under
/// the proc client's 5 s deadline.
pub const WAIT_MS: u32 = 4000;
/// A start put off is tried again after this long (the supervisor's own pause).
pub const RETRY_MS: u32 = 50;

/// Whether the wrapping millisecond clock `now` has reached `at`.
fn due(now: u32, at: u32) -> bool {
    now.wrapping_sub(at) as i32 >= 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum St {
    Idle,
    /// Asked for; waits for the kernel to take it (`next_start`).
    Want,
    /// Handed to the kernel; its start reply (`started`) or end is awaited.
    Sent,
    Running(u32),
    /// Ended, with this pid and state, until the next launch or a WAIT.
    Gone(u32, State),
}

/// A call the service holds: the caller's place and the request's header (version and transaction for the answer).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Held {
    pub(crate) p: u8,
    pub(crate) h: Header,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Rec<'a> {
    pub(crate) name: &'a str,
    pub(crate) entry: u8,
    pub(crate) place: u8,
    pub(crate) st: St,
    /// The pid of the process that launched it (`ConnInfo.pid`).
    pub(crate) parent: u32,
    pub(crate) spawn: Option<Held>,
    pub(crate) spawn_ans: Option<Result<u32, Errno>>,
    pub(crate) wait: Option<Held>,
    pub(crate) wait_ans: Option<State>,
    /// When the first "not yet" of this start was (`deferred`), and the earliest time of the next try.
    pub(crate) since: Option<u32>,
    pub(crate) not_before: Option<u32>,
    /// The place of the process that launched it (`Held.p`): its end ends the launch (`parent_ended`).
    pub(crate) parent_place: u8,
    pub(crate) kill: bool,
    /// Its Spawn was cancelled after the start was sent: end it as soon as it is up.
    pub(crate) orphan: bool,
}

/// What the kernel starts: process index `index`, table entry `entry`, link place `place`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch<'a> {
    pub index: usize,
    pub entry: usize,
    pub place: usize,
    pub name: &'a str,
}

pub(crate) fn fin(end: End) -> State {
    match end {
        End::Exit(code) => State::Exited { code: code as i32 },
        End::Fault { .. } => State::Killed { reason: EndReason::Fault },
        End::Budget => State::Killed { reason: EndReason::Budget },
        End::Killed => State::Killed { reason: EndReason::Killed },
    }
}

pub struct Launcher<'a> {
    pub(crate) recs: [Option<Rec<'a>>; SLOTS],
    /// The card app's id (its record's `name` is empty).
    sd_name: [u8; NAME_MAX],
    sd_len: u8,
    /// The table slot started last: which of the apps that share a place the place's records mean when none is active.
    last: u8,
}

impl<'a> Launcher<'a> {
    pub const fn empty() -> Self {
        Launcher { recs: [None; SLOTS], sd_name: [0; NAME_MAX], sd_len: 0, last: 0 }
    }

    /// The launch-only core apps of `table`: its n-th core app is process n (`svcsup`), the first `RESIDENT` are not here.
    pub fn new(table: &SysTable<'a>) -> Self {
        let mut l = Self::empty();
        let cores = table.iter().enumerate().filter(|(_, e)| e.role == Role::CoreApp);
        for ((entry, e), ordinal) in cores.zip(0..CORE_APPS.len()) {
            if let Some(slot) = ordinal.checked_sub(RESIDENT).filter(|&s| s < SD) {
                l.recs[slot] = Some(Rec {
                    name: e.name,
                    entry: entry as u8,
                    place: e.place,
                    st: St::Idle,
                    parent: 0,
                    spawn: None,
                    spawn_ans: None,
                    wait: None,
                    wait_ans: None,
                    since: None,
                    not_before: None,
                    parent_place: 0,
                    kill: false,
                    orphan: false,
                });
            }
        }
        l
    }

    /// The slot of process `index`: a card app has the index of its place. Table apps that share a place (the Updater and
    /// Apps, `procman::core_place`) are told apart by who is active there, else by who ran last: a process is never
    /// named by its place alone.
    fn slot(&self, index: usize) -> Option<usize> {
        if self.recs[SD].is_some_and(|r| r.place as usize == index) {
            return Some(SD);
        }
        let at = |s: &usize| self.recs[*s].is_some_and(|r| r.place as usize == index);
        let mut here = (0..SD).filter(at);
        let first = here.next()?;
        let active = |s: &usize| self.recs[*s].is_some_and(|r| matches!(r.st, St::Want | St::Sent | St::Running(_)));
        let last = usize::from(self.last);
        Some(core::iter::once(first).chain(here).find(active).unwrap_or(if at(&last) { last } else { first }))
    }

    pub(crate) fn at(&mut self, index: usize) -> Option<&mut Rec<'a>> {
        let s = self.slot(index)?;
        self.recs[s].as_mut()
    }

    fn index_of(slot: usize, r: &Rec<'a>) -> usize {
        let _ = slot;
        r.place as usize
    }

    fn sd_name(&self) -> &str {
        core::str::from_utf8(&self.sd_name[..self.sd_len as usize]).unwrap_or("")
    }

    /// The name of the table app at `index`, which lives as long as the table.
    pub fn table_name(&self, index: usize) -> Option<&'a str> {
        self.slot(index).filter(|&s| s != SD).and_then(|s| self.recs[s]).map(|r| r.name)
    }

    /// The table app that is process `pid` at `index`: only the one this book started there as that very process (a pid
    /// carries its generation), so a stale pid, or one of an app that has since ended and been replaced at a shared place
    /// (the Updater and Apps share place 3), is nobody's. What a service trusts about a core app's identity.
    pub fn table_name_of(&self, index: usize, pid: u32) -> Option<&'a str> {
        let s = self.slot(index).filter(|&s| s != SD)?;
        self.recs[s].filter(|r| r.st == St::Running(pid)).map(|r| r.name)
    }

    /// The name of launched app `index`.
    pub fn name(&self, index: usize) -> Option<&str> {
        match self.slot(index)? {
            SD => Some(self.sd_name()),
            s => self.recs[s].map(|r| r.name),
        }
    }

    /// Whether process index `index` is a launched app of this book.
    pub fn owns(&self, index: usize) -> bool {
        self.slot(index).is_some()
    }

    /// The installed id of the card app running (or starting) at process index `index`: what a service may trust about
    /// the app behind a pid there, since no other process can be at that place while the record says so.
    pub fn identity(&self, index: usize) -> Option<&str> {
        let r = self.recs[SD].filter(|r| r.place as usize == index && matches!(r.st, St::Sent | St::Running(_)))?;
        (r.place != NO_PLACE).then(|| self.sd_name())
    }

    /// `identity` for a message of process `pid`, which may be answered after its sender ended and another card app took
    /// the place: only that very process gets the name (a pid carries its generation). EAGAIN while an app starts there:
    /// its pid is not booked yet, so the message may be its own or a late one of the tenant before it.
    pub fn identity_of(&self, index: usize, pid: u32) -> Result<Option<&str>, isize> {
        let Some(name) = self.identity(index) else { return Ok(None) };
        match self.recs[SD].map(|r| r.st) {
            Some(St::Sent) => Err(err::EAGAIN),
            Some(St::Running(p)) if p == pid => Ok(Some(name)),
            _ => Ok(None),
        }
    }

    /// Books a Spawn of `name`: a table app, else the card app of that id.
    pub(crate) fn book_spawn(&mut self, parent: u32, name: &str, held: Held) -> Result<(), Errno> {
        let fresh = |entry: u8, place: u8, text: &'a str| Rec {
            name: text,
            entry,
            place,
            st: St::Want,
            parent,
            spawn: Some(held),
            spawn_ans: None,
            wait: None,
            wait_ans: None,
            since: None,
            not_before: None,
            parent_place: held.p,
            kill: false,
            orphan: false,
        };
        let idle = |r: &Rec| matches!(r.st, St::Idle | St::Gone(..));
        let shared = |r: &Rec| matches!(r.st, St::Want | St::Sent | St::Running(_));
        if let Some(p) = self.recs[..SD].iter().position(|r| r.is_some_and(|r| r.name == name)) {
            // one process holds a place at a time: the app that shares it must have ended (its place is then reaped
            // before this one starts: `deferred`)
            let place = self.recs[p].map_or(0, |r| r.place);
            let other_busy = self.recs[..SD]
                .iter()
                .enumerate()
                .any(|(i, r)| i != p && r.is_some_and(|r| r.place == place && shared(&r)));
            let r = self.recs[p].as_mut().ok_or(err::ENOENT)?;
            if !idle(r) || other_busy {
                return Err(err::EBUSY);
            }
            *r = fresh(r.entry, r.place, r.name);
            return Ok(());
        }
        // a built-in's name never reaches the card (#516: SD app ids may not shadow built-in ids)
        if !sd_name_ok(name) || CORE_APPS.iter().any(|(b, _)| b.eq_ignore_ascii_case(name)) {
            return Err(err::ENOENT);
        }
        if self.recs[SD].is_some_and(|r| !idle(&r)) {
            return Err(err::EBUSY);
        }
        self.sd_name[..name.len()].copy_from_slice(name.as_bytes());
        self.sd_len = name.len() as u8;
        self.recs[SD] = Some(fresh(u8::MAX, NO_PLACE, ""));
        Ok(())
    }

    /// The card app whose image the kernel should get now, if one is asked for.
    pub fn next_load(&mut self, now: u32) -> Option<&str> {
        let r = self.recs[SD].as_mut().filter(|r| r.st == St::Want && r.not_before.is_none_or(|t| due(now, t)))?;
        r.st = St::Sent;
        r.place = NO_PLACE;
        Some(self.sd_name())
    }

    /// The card app's image is for `place`. False when it must not be started: nobody waits for it any more, or `place`
    /// is not one an app from the card may have (the Spawn then answers EINVAL).
    pub fn loaded(&mut self, place: usize) -> bool {
        let Some(r) = self.recs[SD].as_mut().filter(|r| r.st == St::Sent) else { return false };
        if r.spawn.is_none() || r.orphan {
            r.st = St::Idle;
            return false;
        }
        if !sd_place(place) {
            Self::fail(r, err::EINVAL);
            return false;
        }
        r.place = place as u8;
        true
    }

    /// `deferred` and `refused` for the card app before it has a place.
    pub fn load_deferred(&mut self, now: u32) {
        if let Some(r) = self.recs[SD].as_mut() {
            Self::put_off(r, now);
        }
    }

    pub fn load_refused(&mut self, e: Errno) {
        if let Some(r) = self.recs[SD].as_mut().filter(|r| r.st == St::Sent) {
            Self::fail(r, e);
        }
    }

    /// The record of the caller's own launch with this pid.
    /// The next launch for the kernel to start at `now` (ms, wrapping), if any; it is `Sent` until `started`, `deferred`,
    /// `refused` or `ended`.
    pub fn next_start(&mut self, now: u32) -> Option<Launch<'a>> {
        let i = self.recs[..SD]
            .iter()
            .position(|r| r.is_some_and(|r| r.st == St::Want && r.not_before.is_none_or(|t| due(now, t))))?;
        self.last = i as u8;
        let r = self.recs[i].as_mut()?;
        r.st = St::Sent;
        Some(Launch { index: r.place as usize, entry: r.entry as usize, place: r.place as usize, name: r.name })
    }

    /// The kernel could not start `index` yet at `now` (its place is not reaped, a heap block waits for the scrub): again
    /// after `RETRY_MS`, without a refusal, until `WAIT_MS` after the first "not yet" (time, not rounds: a round is a
    /// millisecond or less). A launch nobody waits for any more is dropped instead.
    pub fn deferred(&mut self, index: usize, now: u32) {
        if let Some(r) = self.at(index) {
            Self::put_off(r, now);
        }
    }

    fn put_off(r: &mut Rec<'a>, now: u32) {
        if r.st != St::Sent {
            return;
        }
        let since = *r.since.get_or_insert(now);
        if r.spawn.is_none() {
            r.st = St::Idle;
        } else if now.wrapping_sub(since) > WAIT_MS {
            Self::fail(r, err::EBUSY);
        } else {
            r.not_before = Some(now.wrapping_add(RETRY_MS));
            r.st = St::Want;
        }
    }

    /// The start of `index` was refused (an image, memory or table check): the Spawn answers `e`.
    pub fn refused(&mut self, index: usize, e: Errno) {
        if let Some(r) = self.at(index).filter(|r| r.st == St::Sent) {
            Self::fail(r, e);
        }
    }

    pub(crate) fn fail(r: &mut Rec<'a>, e: Errno) {
        if r.spawn.is_some() {
            r.spawn_ans = Some(Err(e));
        }
        r.st = St::Idle;
    }

    /// Core 1 installed `index` as process `pid`: the Spawn answers with it.
    pub fn started(&mut self, index: usize, pid: u32) {
        let Some(r) = self.at(index).filter(|r| r.st == St::Sent) else { return };
        r.st = St::Running(pid);
        if r.spawn.is_some() {
            r.spawn_ans = Some(Ok(pid));
        } else {
            // its Spawn was cancelled: nobody asked for this process any more
            r.kill = true;
        }
    }

    /// Process `index` ended (any end), or core 1 refused its start. A start that ends before its reply failed.
    pub fn ended(&mut self, index: usize, end: End) {
        let Some(r) = self.at(index) else { return };
        r.kill = false;
        match r.st {
            St::Running(pid) => {
                let f = fin(end);
                if r.wait.is_some() {
                    r.wait_ans = Some(f);
                }
                r.st = if r.orphan { St::Idle } else { St::Gone(pid, f) };
            }
            St::Want | St::Sent => Self::fail(r, err::EIO),
            St::Idle | St::Gone(..) => {}
        }
    }

    /// The process at place `p` ended: what it launched ends with it, so no launch outlives its parent (a restarted Home
    /// is a new pid and could not name its predecessor's children).
    pub fn parent_ended(&mut self, p: usize) {
        for r in self.recs.iter_mut().flatten().filter(|r| r.parent_place as usize == p) {
            match r.st {
                St::Want => (r.st, r.spawn, r.spawn_ans) = (St::Idle, None, None),
                St::Sent => r.orphan = true,
                St::Running(_) => (r.kill, r.orphan) = (true, true),
                St::Idle | St::Gone(..) => {}
            }
            // nobody is left to hear the pid or the end
            if matches!(r.st, St::Sent | St::Running(_)) {
                (r.spawn, r.spawn_ans) = (None, None);
            }
            r.wait = None;
            r.wait_ans = None;
        }
    }

    /// A kill the kernel should send (process index), once per request.
    pub fn take_kill(&mut self) -> Option<usize> {
        let i = self.recs.iter().position(|r| r.is_some_and(|r| r.kill))?;
        let r = self.recs[i].as_mut()?;
        r.kill = false;
        Some(Self::index_of(i, r))
    }

    /// The caller at place `p` gave up its held call (a deadline, its own end).
    pub fn cancel(&mut self, p: usize) {
        for r in self.recs.iter_mut().flatten() {
            if r.spawn.is_some_and(|h| h.p as usize == p) {
                let unanswered = r.spawn_ans.is_some();
                r.spawn = None;
                r.spawn_ans = None;
                match r.st {
                    St::Want => r.st = St::Idle,
                    St::Sent => r.orphan = true,
                    // started, but its pid never reached the caller: nobody can name it, end it
                    St::Running(_) if unanswered => (r.kill, r.orphan) = (true, true),
                    // answered already: its pid is out, nothing more to cancel
                    _ => {}
                }
            }
            if r.wait.is_some_and(|h| h.p as usize == p) {
                r.wait = None;
                r.wait_ans = None;
            }
        }
    }
}
