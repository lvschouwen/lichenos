//! Launch-only core apps and the proc service that starts them (#841). Core app 0 (Home) is resident: the supervisor
//! (`svcsup`) starts it at boot and GOOD waits for it. The others in the booted table (`RESIDENT`) start when Home asks
//! for them with the proc service (`svc::proc`: SPAWN, STATE, KILL, WAIT) and end when they exit, fault or are killed;
//! their place is reaped (`life::Book`, the reaper) and the next launch starts it again, so a launch is always a fresh
//! instance in a clean place. The supervisor never sees them (`Supervisor::new` skips them), so they are no part of the
//! health window.
//!
//! The same record is what #634's SD apps will use: an app is a table entry (name, image source, place, grant) and
//! a parent that may launch it; the table is only the first image source. No SD loader and no second path: the kernel
//! (`prod::procsvc`, `prod::svc`) loads and starts from this book through `next_start`.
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
use crate::procman::CORE_APPS;
use crate::sched::End;
use crate::sysimg::{Role, SysTable};
use lichen_abi::msg::Header;
use lichen_abi::svc::proc::{EndReason, State};
use lichen_abi::{err, Errno};

pub use crate::procman::RESIDENT;
const SLOTS: usize = CORE_APPS.len() - RESIDENT;
/// A start put off this often (kernel rounds of 50 ms: about 4 s, under the proc client's 5 s deadline) answers EBUSY.
pub const DEFER_MAX: u16 = 80;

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
    pub(crate) defers: u16,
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
}

impl<'a> Launcher<'a> {
    pub const fn empty() -> Self {
        Launcher { recs: [None; SLOTS] }
    }

    /// The launch-only core apps of `table`: its n-th core app is process n (`svcsup`), the first `RESIDENT` are not here.
    pub fn new(table: &SysTable<'a>) -> Self {
        let mut l = Self::empty();
        let cores = table.iter().enumerate().filter(|(_, e)| e.role == Role::CoreApp);
        for ((entry, e), ordinal) in cores.zip(0..CORE_APPS.len()) {
            if let Some(slot) = ordinal.checked_sub(RESIDENT) {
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
                    defers: 0,
                    kill: false,
                    orphan: false,
                });
            }
        }
        l
    }

    pub(crate) fn at(&mut self, index: usize) -> Option<&mut Rec<'a>> {
        self.recs.get_mut(index.checked_sub(RESIDENT)?)?.as_mut()
    }

    /// The name of launch-only app `index`.
    pub fn name(&self, index: usize) -> Option<&'a str> {
        index.checked_sub(RESIDENT).and_then(|s| self.recs.get(s)).copied().flatten().map(|r| r.name)
    }

    /// Whether process index `index` is a launch-only app of this table.
    pub fn owns(&self, index: usize) -> bool {
        index.checked_sub(RESIDENT).and_then(|s| self.recs.get(s)).is_some_and(|r| r.is_some())
    }

    /// The record of the caller's own launch with this pid.
    pub fn next_start(&mut self) -> Option<Launch<'a>> {
        let i = self.recs.iter().position(|r| r.is_some_and(|r| r.st == St::Want))?;
        let r = self.recs[i].as_mut()?;
        r.st = St::Sent;
        Some(Launch { index: RESIDENT + i, entry: r.entry as usize, place: r.place as usize, name: r.name })
    }

    /// The kernel could not start `index` yet (its place is not reaped, a heap block waits for the scrub): again at the
    /// next round, without a refusal, `DEFER_MAX` times.
    pub fn deferred(&mut self, index: usize) {
        let Some(r) = self.at(index).filter(|r| r.st == St::Sent) else { return };
        r.defers += 1;
        if r.defers > DEFER_MAX {
            Self::fail(r, err::EBUSY);
        } else {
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

    /// A kill the kernel should send (process index), once per request.
    pub fn take_kill(&mut self) -> Option<usize> {
        let i = self.recs.iter().position(|r| r.is_some_and(|r| r.kill))?;
        self.recs[i].as_mut()?.kill = false;
        Some(RESIDENT + i)
    }

    /// The caller at place `p` gave up its held call (a deadline, its own end).
    pub fn cancel(&mut self, p: usize) {
        for r in self.recs.iter_mut().flatten() {
            if r.spawn.is_some_and(|h| h.p as usize == p) {
                r.spawn = None;
                r.spawn_ans = None;
                match r.st {
                    St::Want => r.st = St::Idle,
                    St::Sent => r.orphan = true,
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
