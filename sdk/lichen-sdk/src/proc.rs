//! The process manager (proc, service 2): start, wait for, poll and stop another process. A typed client over the
//! protocol of `lichen_abi::svc::proc`, so a launcher (Home) does not hand-build requests.
//!
//! The manager answers `WAIT` only for a caller's own children, and `STATE` at once (never a pending wait): a launcher
//! polls with `state` from its event loop and reaps with `wait` after a `kill`.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::proc::{Reply, Request, State};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::proc::{EndReason, NAME_MAX};

/// How a process ended, or that it has not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// It called EXIT itself, with this code (any sign).
    Exited(i32),
    /// The kernel ended it: a fault, the cycle budget, a kill or a violation.
    Killed(EndReason),
}

impl Status {
    pub fn has_ended(self) -> bool {
        self != Status::Running
    }
    /// Ended by its own EXIT with code 0.
    pub fn succeeded(self) -> bool {
        self == Status::Exited(0)
    }
}

impl From<State> for Status {
    fn from(s: State) -> Self {
        match s {
            State::Running => Status::Running,
            State::Exited { code } => Status::Exited(code),
            State::Killed { reason } => Status::Killed(reason),
        }
    }
}

#[derive(Debug)]
pub struct Proc<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Proc<O> {
    /// Connects; the manifest must name `svc::id::PROC`, else EPERM.
    pub fn connect(os: O) -> Result<Self> {
        Ok(Proc { c: Client::connect(os, id::PROC, None)? })
    }
    fn call(&mut self, req: &Request<'_>) -> Result<Reply> {
        self.call_for(req, self.c.timeout_us())
    }
    fn call_for(&mut self, req: &Request<'_>, timeout_us: u32) -> Result<Reply> {
        let mut b = [0; MSG_MAX];
        self.c.call_plain_timeout::<_, Reply>(req, &mut b, timeout_us)
    }
    /// Starts the app `name` (at most `NAME_MAX` bytes) with the argument word `arg`; the new process's id. `arg` has no
    /// ABI meaning yet: the entry words a0..a3 are undefined (sdk.md gap 3), so an app cannot rely on receiving it. The
    /// manager's refusal (ENOENT, ENOMEM, EPERM) comes back as the error.
    pub fn spawn(&mut self, name: &str, arg: u32) -> Result<u32> {
        match self.call(&Request::Spawn { name, arg })? {
            Reply::Spawned { pid } => Ok(pid),
            _ => Err(Error::PROTO),
        }
    }
    /// Whether `pid` has ended, answered at once. A pid the manager no longer knows is ENOENT (it ended and was
    /// reaped); a manager without the STATE op answers ENOSYS.
    pub fn state(&mut self, pid: u32) -> Result<Status> {
        match self.call(&Request::State { pid })? {
            Reply::State(s) => Ok(s.into()),
            _ => Err(Error::PROTO),
        }
    }
    /// Waits for child `pid` to end and reaps it. Only the caller's own children; blocks until the end.
    pub fn wait(&mut self, pid: u32) -> Result<Status> {
        self.wait_timeout(pid, crate::abi::calls::TIMEOUT_FOREVER)
    }
    /// `wait` that gives up with `Error::TIMEDOUT` after `timeout_us` (the child keeps running; wait again later). `wait`
    /// itself has no limit: how long a child runs is the child's, not a service failure (a dead manager is EPIPE).
    pub fn wait_timeout(&mut self, pid: u32, timeout_us: u32) -> Result<Status> {
        match self.call_for(&Request::Wait { pid }, timeout_us)? {
            Reply::Exited { code } => Ok(Status::Exited(code)),
            Reply::Killed { reason } => Ok(Status::Killed(reason)),
            _ => Err(Error::PROTO),
        }
    }
    /// Asks the kernel to end `pid`; the end follows at once, reap it with `wait`.
    pub fn kill(&mut self, pid: u32) -> Result<()> {
        match self.call(&Request::Kill { pid })? {
            Reply::KillSent => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// `kill`, then `wait`: the status the process ended with.
    pub fn stop(&mut self, pid: u32) -> Result<Status> {
        self.kill(pid)?;
        self.wait(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;

    /// A scripted manager: pid 7 is running until killed, spawns of "missing" are ENOENT.
    fn manager(os: &MockOs) {
        let mut killed = false;
        os.serve(id::PROC, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Spawn { name: "missing", .. } => error(&h, crate::abi::err::ENOENT),
                Request::Spawn { arg, .. } => reply(&h, &Reply::Spawned { pid: 7 + arg }, None),
                Request::State { pid: 8 } => error(&h, crate::abi::err::ENOENT),
                Request::State { .. } if killed => {
                    reply(&h, &Reply::State(State::Killed { reason: EndReason::Killed }), None)
                }
                Request::State { .. } => reply(&h, &Reply::State(State::Running), None),
                Request::Kill { .. } => {
                    killed = true;
                    reply(&h, &Reply::KillSent, None)
                }
                Request::Wait { .. } => reply(&h, &Reply::Killed { reason: EndReason::Killed }, None),
            }
        });
    }

    #[test]
    fn spawn_poll_stop() {
        let os = MockOs::new();
        manager(&os);
        let mut p = Proc::connect(&os).unwrap();
        assert_eq!(p.spawn("Status", 0), Ok(7));
        assert_eq!(p.spawn("Status", 3), Ok(10));
        assert_eq!(p.spawn("missing", 0), Err(Error::NOENT));
        assert_eq!(p.state(7), Ok(Status::Running));
        assert!(!Status::Running.has_ended());
        assert_eq!(p.stop(7), Ok(Status::Killed(EndReason::Killed)));
        let s = p.state(7).unwrap();
        assert!(s.has_ended() && !s.succeeded());
        assert_eq!(p.state(8), Err(Error::NOENT), "a pid the manager forgot");
    }

    #[test]
    fn exits_keep_their_code_and_a_wrong_reply_is_a_protocol_error() {
        assert!(Status::from(State::Exited { code: 0 }).succeeded());
        assert_eq!(Status::from(State::Exited { code: -5 }), Status::Exited(-5));
        let os = MockOs::new();
        os.serve(id::PROC, |_, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            reply(&h, &Reply::KillSent, None) // the same op-less answer to a Spawn: the client's op check refuses it
        });
        let mut p = Proc::connect(&os).unwrap();
        assert_eq!(p.spawn("x", 0), Err(Error::PROTO));
    }

    #[test]
    fn without_a_manager_connecting_fails() {
        let os = MockOs::new(); // no server: the kernel answers ENOENT (the manifest-gate EPERM is the kernel's too)
        assert_eq!(Proc::connect(&os).unwrap_err(), Error::NOENT);
    }

    #[test]
    fn calls_have_the_deadline_of_the_service_and_only_wait_is_unbounded() {
        use crate::abi::calls::TIMEOUT_FOREVER;
        let os = MockOs::new();
        os.serve(id::PROC, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Wait { .. } => reply(&h, &Reply::Exited { code: 0 }, None),
                _ => reply(&h, &Reply::State(State::Running), None),
            }
        });
        let mut p = Proc::connect(&os).unwrap();
        p.state(1).unwrap();
        p.wait(1).unwrap();
        p.wait_timeout(1, 500).unwrap();
        let d = crate::client::default_timeout_us(id::PROC);
        assert_eq!(os.call_timeouts(), [d, TIMEOUT_FOREVER, 500]);
    }
}
