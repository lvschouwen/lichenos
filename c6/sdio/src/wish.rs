//! What the host wants of the Wi-Fi station, and how long that counts (#638): the station is on only while a host that is
//! alive asks for it. Pure state, host-tested; the engine drives it and the radio thread takes from it.
//!
//! A JOIN counts for the session that sent it. When that session ends without the host being gone (a counter resync, a new
//! HELLO), the station stays as it is for at most [`GRACE_MS`], so that a host that reconnects at once and asks again
//! keeps its connection. The time runs from the end of the session that asked: further resyncs and HELLOs do not extend
//! it, only a new JOIN ends it. A host that fell silent gets no such time, its silence already lasted `LOSS_MS`.
use lichen_link::wifi::Request;

/// How long the station outlives the session that asked for it: the silence a session itself is allowed.
pub const GRACE_MS: u32 = crate::engine::LOSS_MS;

pub struct Wish {
    /// What the radio thread has not taken yet: a JOIN or a LEAVE.
    next: Option<Request>,
    /// The last thing a host said was JOIN.
    joined: bool,
    /// When the session that asked ended, while no later one has said anything.
    ended_ms: Option<u32>,
}

impl Wish {
    pub const fn new() -> Wish {
        Wish { next: None, joined: false, ended_ms: None }
    }

    /// The live session asks.
    pub fn join(&mut self, r: Request) {
        self.next = Some(r);
        self.joined = true;
        self.ended_ms = None;
    }

    /// The live session wants no station, or nobody is left to want one.
    pub fn leave(&mut self) {
        self.next = Some(Request::Leave);
        self.joined = false;
        self.ended_ms = None;
    }

    /// The session ended. A JOIN the radio thread has not taken is void: no radio starts for a session that is over.
    pub fn session_over(&mut self, now_ms: u32) {
        if matches!(self.next, Some(Request::Join(_))) {
            self.next = None;
        }
        if self.joined && self.ended_ms.is_none() {
            self.ended_ms = Some(now_ms);
        }
    }

    /// The clock, once per pass.
    pub fn tick(&mut self, now_ms: u32) {
        if self.ended_ms.is_some_and(|at| now_ms.wrapping_sub(at) >= GRACE_MS) {
            self.leave();
        }
    }

    /// A host asked for the station, and no LEAVE followed.
    pub fn joined(&self) -> bool {
        self.joined
    }

    /// A LEAVE the radio thread has not taken: what it is doing is not wanted any more.
    pub fn leave_waits(&self) -> bool {
        self.next == Some(Request::Leave)
    }

    /// Something the radio thread has not taken.
    pub fn waits(&self) -> bool {
        self.next.is_some()
    }

    pub fn take(&mut self) -> Option<Request> {
        self.next.take()
    }
}

impl Default for Wish {
    fn default() -> Self {
        Wish::new()
    }
}
