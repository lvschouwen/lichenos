//! The proc service on the IPC router (#841, `svc::id::PROC`, protocol `svc::proc`): SPAWN, STATE, KILL and WAIT of the
//! launch-only core apps of `launch`. Cold code in the kernel (KCOLD): the router reaches it through one entry (`prod::launch`),
//! and nothing resident names a function of this module, which is why the launch book itself (`launch::Launcher`) is a
//! separate module. Policy and authorisation are `launch`'s module doc.
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use crate::launch::{Held, Launcher, Rec, St};
use lichen_abi::manifest::{self, cap};
use lichen_abi::msg::{decode, encode_at, encode_error, Header};
use lichen_abi::svc::id;
use lichen_abi::svc::proc::{Reply, Request, State};
use lichen_abi::wire::WireError;
use lichen_abi::{err, Errno};

impl<'a> Launcher<'a> {
    fn child(&mut self, parent: u32, pid: u32) -> Option<&mut Rec<'a>> {
        self.recs
            .iter_mut()
            .flatten()
            .find(|r| r.parent == parent && matches!(r.st, St::Running(p) | St::Gone(p, _) if p == pid))
    }

    fn spawn(&mut self, parent: u32, name: &str, arg: u32, held: Held) -> Result<(), Errno> {
        if arg != 0 {
            return Err(err::EINVAL);
        }
        let r = self.recs.iter_mut().flatten().find(|r| r.name == name).ok_or(err::ENOENT)?;
        if !matches!(r.st, St::Idle | St::Gone(..)) {
            return Err(err::EBUSY);
        }
        *r = Rec {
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
            ..*r
        };
        Ok(())
    }

    /// The held calls that have their answer, each once: the caller's place and header, and the answer. A WAIT's answer
    /// reaps the last end.
    fn answers(&mut self, mut each: impl FnMut(Held, Result<Reply, Errno>)) {
        for r in self.recs.iter_mut().flatten() {
            if let (Some(h), Some(a)) = (r.spawn, r.spawn_ans.take()) {
                r.spawn = None;
                each(h, a.map(|pid| Reply::Spawned { pid }));
                // one answer per call: the rest stay pending for the next poll (the kernel forwards one event per poll)
                return;
            }
            if let (Some(h), Some(f)) = (r.wait, r.wait_ans.take()) {
                r.wait = None;
                // the wait reaps the last end
                if matches!(r.st, St::Gone(..)) {
                    r.st = St::Idle;
                }
                each(h, Ok(wait_reply(f)));
                return;
            }
        }
    }
}

fn wait_reply(f: State) -> Reply {
    match f {
        State::Exited { code } => Reply::Exited { code },
        State::Killed { reason } => Reply::Killed { reason },
        // a wait is answered at the end only
        State::Running => Reply::State(State::Running),
    }
}

/// What the kernel gives the service: the bounce buffer of a caller's place, where a held call's answer goes.
pub trait Host {
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX];
}

pub struct ProcSvc<'a, H: Host> {
    pub launcher: Launcher<'a>,
    pub host: H,
}

impl<H: Host> ProcSvc<'_, H> {
    fn serve(&mut self, c: &ConnInfo, h: Header, req: Request<'_>) -> Result<Option<Reply>, Errno> {
        // SPAWN for every op, and SHELL on top: only a system app from flash launches a table app
        manifest::permits(c.caps, id::PROC, h.op, None)?;
        if c.caps & cap::SHELL == 0 {
            return Err(err::EPERM);
        }
        let held = Held { p: c.client, h };
        let l = &mut self.launcher;
        match req {
            Request::Spawn { name, arg } => {
                // the name decides nothing but which table entry it is, and it must be the caller's own text
                l.spawn(c.pid, name, arg, held)?;
                Ok(None)
            }
            Request::State { pid } => {
                let r = l.child(c.pid, pid).ok_or(err::ENOENT)?;
                Ok(Some(Reply::State(match r.st {
                    St::Gone(_, f) => f,
                    _ => State::Running,
                })))
            }
            Request::Kill { pid } => {
                let r = l.child(c.pid, pid).ok_or(err::ENOENT)?;
                if !matches!(r.st, St::Running(_)) {
                    return Err(err::ENOENT);
                }
                r.kill = true;
                Ok(Some(Reply::KillSent))
            }
            Request::Wait { pid } => {
                let r = l.child(c.pid, pid).ok_or(err::ENOENT)?;
                match r.st {
                    St::Gone(_, f) => {
                        r.st = St::Idle;
                        Ok(Some(wait_reply(f)))
                    }
                    _ if r.wait.is_some() => Err(err::EBUSY),
                    _ => {
                        r.wait = Some(held);
                        Ok(None)
                    }
                }
            }
        }
    }
}

fn put_reply(r: Result<Reply, Errno>, h: &Header, buf: &mut [u8; MSG_MAX]) -> Option<usize> {
    match r {
        Ok(rep) => encode_at(&rep, h.version, h.txn, buf).ok(),
        Err(e) => encode_error(h, e, buf).ok(),
    }
}

impl<H: Host> Services for ProcSvc<'_, H> {
    fn exists(&self, service: u16) -> bool {
        service == id::PROC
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
        let (h, req) = match decode::<Request>(&buf[..len]) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // the request's name borrows `buf`: `serve` is done with it before the answer is written over it
        let out = match self.serve(c, h, req) {
            Ok(None) => return SvcOut::Hold,
            Ok(Some(rep)) => rep,
            Err(e) => return SvcOut::Fail(e),
        };
        match put_reply(Ok(out), &h, buf) {
            Some(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            None => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, p: usize) -> Moved {
        self.launcher.cancel(p);
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, _c: &ConnInfo) {}

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        let host = &mut self.host;
        self.launcher.answers(|held, a| {
            let p = held.p as usize;
            if let Some(n) = put_reply(a, &held.h, host.buf(p)) {
                each(id::PROC, SvcEvent::Reply { p, len: n as u32, give: Moved::NONE });
            }
        });
    }
}

#[cfg(test)]
mod tests;
