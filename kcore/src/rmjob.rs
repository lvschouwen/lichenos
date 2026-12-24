//! Removing an installed app (#892): the one job behind the system service's APP_REMOVE and the dev console's
//! `pkg app remove|forget`, as pure steps. The kernel's glue (`prod/appremove`) does the card and flash work.
//!
//! The record becomes a tombstone (the version floor outlives the app), then the image goes, then what the app kept in
//! the secret service. The app's id is noted in the settings log before the tombstone is written and cleared at the
//! end, so the next start finishes a removal that was cut: a record that still says "installed" is an app that stays as
//! it was, a tombstone means that the rest goes too.
//!
//! A record that does not decode holds no floor to keep, and its app cannot start or be installed over: it is removed
//! completely, the secrets and the pin first, then the image, then the record. Until the record is gone the next start
//! goes on with it.
//!
//! One removal at a time, and it does not need the process that asked: that one asks again until it hears the end.
use crate::appinstall::{self, Tombstone};
use lichen_abi::apprec::{self, AppRecord, Part, Phase, MAX_LEN};
use lichen_abi::svc::blk::{Job, APP_MAX};
use lichen_abi::{err, Errno};

/// The settings key that names the app whose removal is under way.
pub const MARK: &str = "kernel.rmapp";

/// Why a removal reads the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Remove,
    /// The dev console's `forget`: clears a tombstone (and the floor with it) or a record nothing can read.
    Forget,
    /// The next start, over the id a cut removal left behind.
    Resume,
}

/// What the job waits for; `None` is the zero value (and `Kind` a field of its own), so the static stays in .bss.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Todo {
    None,
    /// The app's record.
    Read,
    /// The tombstone's put is in flight, then the image's remove.
    Tomb,
    Elf,
    /// The image's remove of an app whose record does not decode, then the record's.
    BadElf,
    /// The record's own remove, there and for `Forget`.
    Rec,
}

/// What the glue does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Do {
    /// Note the id (`MARK`), then write the tombstone: its length in the caller's buffer.
    Tombstone(usize),
    /// The record does not decode: note the id, forget what the app kept, then remove its image.
    Broken,
    Remove(Part),
    /// Over. `gone`: the app is removed, so what it kept goes too; else it was found as it was before.
    Done {
        gone: bool,
    },
    /// Over: the errno. `MARK` stays when it was written, so the next start looks at the app again.
    Failed(Errno),
}

/// What stands in the way of a removal at the moment it is asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InTheWay {
    /// The app has a process: its image is never pulled out from under it.
    pub running: bool,
    /// An install is under way (of any app: there is one job slot), or something holds the card.
    pub card: bool,
}

/// The answer to a caller of APP_REMOVE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// The job is the caller's: read the record (or `cancel`).
    Start,
    /// The removal it asked for earlier has worked.
    Removed,
}

/// What the job needs of the card, the settings log and the secret service.
pub trait World {
    /// Note `id` under `MARK`; false when the log refused.
    fn mark(&mut self, id: &str) -> bool;
    fn unmark(&mut self);
    /// Start writing `rec` as the app's record.
    fn put(&mut self, id: &str, rec: &[u8]) -> Result<(), Errno>;
    /// Start removing the app's file.
    fn remove(&mut self, id: &str, part: Part) -> Result<(), Errno>;
    /// Forget what the app kept in the secret service; false when that did not work.
    fn purge(&mut self, id: &str) -> bool;
}

pub struct RemoveJob {
    todo: Todo,
    kind: Kind,
    /// `MARK` names this app: written by this removal, or found at the start.
    marked: bool,
    /// The process that asked, 0 for the kernel's own (the console, the next start).
    by: u32,
    id: [u8; APP_MAX],
    id_len: u8,
    /// How the last removal a process asked for ended (0 or an errno), until it hears it.
    ended: Option<i32>,
}

/// An app's name that can be a path component of its own.
fn name_ok(id: &str) -> bool {
    crate::procman::sd_name_ok(id) && !id.starts_with('.')
}

impl Default for RemoveJob {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoveJob {
    pub const fn new() -> Self {
        RemoveJob {
            todo: Todo::None,
            kind: Kind::Remove,
            marked: false,
            by: 0,
            id: [0; APP_MAX],
            id_len: 0,
            ended: None,
        }
    }

    pub fn id(&self) -> &str {
        core::str::from_utf8(&self.id[..usize::from(self.id_len)]).unwrap_or("")
    }

    pub fn by(&self) -> u32 {
        self.by
    }

    pub fn busy(&self) -> bool {
        self.todo != Todo::None
    }

    /// An install wants to start: false while a removal is under way. How an earlier one ended says nothing about the app
    /// that is there after an install, so nobody hears it any more.
    pub fn make_way(&mut self) -> bool {
        self.ended = None;
        !self.busy()
    }

    /// Process `by` wants `id` removed. EINPROGRESS while its removal of `id` is under way (it asks again), EAGAIN while
    /// another one is or the card is in use, EBUSY for an app that runs, ENOENT for a name no app has; else the job is started, or its end told.
    pub fn ask(&mut self, by: u32, id: &str, now: InTheWay) -> Result<Ask, Errno> {
        let mine = self.by == by && self.id() == id;
        if self.busy() {
            return Err(if mine { err::EINPROGRESS } else { err::EAGAIN });
        }
        match self.ended.take() {
            Some(0) if mine => return Ok(Ask::Removed),
            Some(e) if mine => return Err(e as Errno),
            _ => {}
        }
        self.begin(Kind::Remove, by, id, now).map(|()| Ask::Start)
    }

    pub fn begin(&mut self, kind: Kind, by: u32, id: &str, now: InTheWay) -> Result<(), Errno> {
        if self.busy() || now.card {
            return Err(err::EAGAIN);
        }
        if !name_ok(id) {
            return Err(err::ENOENT);
        }
        apprec::may_remove(now.running).map_err(|_| err::EBUSY)?;
        self.id[..id.len()].copy_from_slice(id.as_bytes());
        (self.id_len, self.by, self.ended, self.todo) = (id.len() as u8, by, None, Todo::Read);
        (self.kind, self.marked) = (kind, kind == Kind::Resume);
        Ok(())
    }

    /// The record could not be asked for: nothing was started.
    pub fn cancel(&mut self) {
        self.todo = Todo::None;
    }

    fn end(&mut self, status: i32) {
        self.todo = Todo::None;
        self.ended = (self.by != 0).then_some(status);
    }

    /// The step the job asked for could not be started, or did not work.
    pub fn fail(&mut self, e: Errno) -> Do {
        self.end(e as i32);
        Do::Failed(e)
    }

    fn done(&mut self, gone: bool) -> Do {
        self.end(0);
        Do::Done { gone }
    }

    fn remove(&mut self, part: Part) -> Do {
        self.todo = if part == Part::Elf { Todo::Elf } else { Todo::Rec };
        Do::Remove(part)
    }

    /// Do `step` (`rec`: the buffer `record` filled). The end of the removal, when this was it.
    pub fn act(&mut self, step: Do, rec: &[u8; MAX_LEN], w: &mut impl World) -> Option<Do> {
        let started = match step {
            Do::Tombstone(n) => {
                self.marked = w.mark(self.id());
                // without the note a cut would leave the rest of the app behind for good: nothing is changed then
                if self.marked {
                    w.put(self.id(), &rec[..n])
                } else {
                    Err(err::EIO)
                }
            }
            Do::Remove(part) => w.remove(self.id(), part),
            Do::Broken => {
                self.marked = w.mark(self.id());
                if self.marked && w.purge(self.id()) {
                    w.remove(self.id(), Part::Elf)
                } else {
                    Err(err::EIO)
                }
            }
            Do::Done { gone } => {
                // what could not be forgotten now is tried again at the next start
                let forgotten = !gone || w.purge(self.id());
                if self.marked && forgotten {
                    w.unmark();
                }
                return Some(step);
            }
            Do::Failed(_) => return Some(step),
        };
        started.err().map(|e| self.fail(e))
    }

    /// The record read ended with `status`: `rec` holds the bytes (None: no such file). None when no removal waits for it.
    pub fn record(&mut self, status: i32, rec: Option<&[u8]>, out: &mut [u8; MAX_LEN]) -> Option<Do> {
        if self.todo != Todo::Read {
            return None;
        }
        if status != 0 && status as Errno != err::ENOENT {
            return Some(self.fail(status as Errno));
        }
        let phase = rec.map(|b| AppRecord::decode(b).map(|r| r.phase));
        Some(match (self.kind, phase) {
            (Kind::Resume, Some(Ok(Phase::Removed))) => self.remove(Part::Elf),
            (Kind::Resume | Kind::Remove, Some(Err(_))) => {
                self.todo = Todo::BadElf;
                Do::Broken
            }
            // cut before the tombstone, or installed again since: the app stays as it is
            (Kind::Resume, _) => self.done(false),
            (Kind::Forget, Some(Ok(Phase::Removed) | Err(_))) => self.remove(Part::Rec),
            // a record that says anything else is an app: remove it first
            (Kind::Forget, _) => self.fail(err::EINVAL),
            (Kind::Remove, _) => match appinstall::tombstone(rec, out) {
                // the record decodes (above), so this is a tombstone that does not fit: no such record exists
                Tombstone::BadRecord => self.fail(err::EINVAL),
                Tombstone::ElfOnly => self.remove(Part::Elf),
                Tombstone::Write(n) => {
                    self.todo = Todo::Tomb;
                    Do::Tombstone(n)
                }
            },
        })
    }

    /// A storage job on `path` ended with `status`. None when it is not this removal's step (a job of someone else's).
    pub fn stepped(&mut self, job: Job, path: &str, status: i32) -> Option<Do> {
        let (kind, part) = match self.todo {
            Todo::Tomb => (Job::Put, Part::Rec),
            Todo::Elf | Todo::BadElf => (Job::Remove, Part::Elf),
            Todo::Rec => (Job::Remove, Part::Rec),
            Todo::None | Todo::Read => return None,
        };
        if job != kind || !appinstall::is_step(path, self.id(), part) {
            return None;
        }
        // a file that was not there is as good as removed (that is how a cut removal is finished); the tombstone's own
        // write has to work
        let gone = status as Errno == err::ENOENT && job == Job::Remove;
        Some(match self.todo {
            _ if status != 0 && !gone => self.fail(status as Errno),
            Todo::Tomb => self.remove(Part::Elf),
            Todo::BadElf => self.remove(Part::Rec),
            _ => self.done(true),
        })
    }
}

#[cfg(test)]
mod tests;
