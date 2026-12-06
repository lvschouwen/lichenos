//! The link state machine: handshake, sequence, credits and window. One [`Link`] per end; the same code runs on
//! the P4 (`Role::Host`, sends HELLO) and the C6 (`Role::Device`, answers it). No I/O: the caller hands in received
//! bytes and gets bytes to transmit in buffers it owns.
//!
//! Rules (the C reference slave implements the same):
//! - Handshake frames use session 0, channel 0, seq 0, ack 0, credit 0. After HELLO_ACK both ends use the session tag
//!   derived from the two nonces and restart both sequences at 0. A HELLO with a nonce equal to the last accepted
//!   one is refused (`Nonce`), so a host that retries after a lost ACK must send a fresh nonce.
//! - Every frame carries the cumulative ack. A frame with a payload takes one sequence number, one channel credit
//!   and one window slot (window = frames sent and not yet acked). An empty frame (a carrier) takes none of them and
//!   carries only ack and credit grants; its seq is the sender's next, so a lost frame still shows as a gap.
//! - Credits: the receiver grants with [`Link::grant`] only when it has a free buffer; grants ride on the next frame
//!   or carrier of that channel. A sender without credit or window gets `WouldBlock`, nothing is dropped.
//! - A refused frame changes no link state and bumps exactly one counter.
//! - HELLO refusal precedence on the device: Major, Nonce, Caps, Frame.

use crate::frame::{
    decode, encode, peek_raw, Channel, EncodeError, Frame, Header, Refusal, CHANNELS, HEADER_LEN, KNOWN_CAPS,
    MAX_FRAME, VERSION_MAJOR, VERSION_MINOR,
};
use crate::msg::{Control, Hello, RefuseReason, MAX_CONTROL, T_HELLO, T_HELLO_ACK, T_REFUSE};

/// Smallest agreed frame size: a control message and a header must fit.
pub const MIN_FRAME: u16 = 128;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// The P4: starts the handshake.
    Host,
    /// The C6: answers it.
    Device,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Down,
    /// Host only: HELLO sent, waiting for HELLO_ACK or REFUSE.
    HelloSent,
    Up,
}

/// What this end offers. `credits[n]` and `window` are the buffers this end has for receiving.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    /// Capability bitmap: bit n enables channel n. Control must be set.
    pub caps: u32,
    /// Capabilities without which this end refuses the link.
    pub required: u32,
    pub max_frame: u16,
    pub window: u16,
    pub credits: [u16; CHANNELS],
    pub build_id: u32,
}

impl Config {
    pub const fn usable(&self) -> bool {
        self.max_frame >= MIN_FRAME
            && self.max_frame as usize <= MAX_FRAME
            && self.window >= 1
            && self.credits[0] >= 1
            && self.caps & Channel::Control.cap() != 0
    }
}

/// Per-channel state, 10 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Chan {
    /// Frames this end may still send on the channel, and the most it can ever hold (the peer's announcement).
    tx_credit: u16,
    tx_max: u16,
    /// Credits announced to the peer and not yet used, credits granted but not yet announced, and the maximum.
    rx_sent: u16,
    rx_pending: u16,
    rx_max: u16,
}

/// Link-wide session state, at most 64 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Session {
    role: Role,
    state: State,
    session: u16,
    caps: u32,
    max_frame: u16,
    tx_window: u16,
    tx_next: u32,
    tx_acked: u32,
    rx_next: u32,
    /// The ack value of the last frame this end transmitted.
    ack_out: u32,
    nonce: u32,
    last_nonce: u32,
    have_last: bool,
}

const _: () = assert!(core::mem::size_of::<Chan>() <= 16);
const _: () = assert!(core::mem::size_of::<Session>() <= 64);

/// Counters for diagnostics; never reset by the link.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counters {
    /// Refused frames by [`Refusal`] (index = discriminant).
    pub refused: [u32; Refusal::COUNT],
    pub hello_refused: u32,
    pub nonce_replay: u32,
    pub up: u32,
    pub down: u32,
    pub rx_ok: u32,
    pub tx_ok: u32,
    pub blocked_credit: u32,
    pub blocked_window: u32,
}

impl Counters {
    pub fn refused(&self, r: Refusal) -> u32 {
        self.refused.get(r as usize).copied().unwrap_or(0)
    }
    fn bump(c: &mut u32) {
        *c = c.saturating_add(1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Block {
    Credit,
    Window,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SendError {
    NotUp,
    ChannelOff,
    /// Use [`Link::carrier`] for empty frames.
    Empty,
    TooLarge,
    BufferTooSmall,
    /// No credit or no window: retry after a frame from the peer. Nothing was sent or dropped.
    WouldBlock(Block),
    /// [`Link::carrier`] with no ack or grant to carry.
    Nothing,
    /// Wrong role, unusable config or a message type that does not belong here.
    NotAllowed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GrantError {
    NotUp,
    ChannelOff,
    /// More credits than the channel's announced maximum (a buffer would be promised twice).
    Overflow,
}

/// What the handshake agreed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Established {
    pub caps: u32,
    pub max_frame: u16,
    pub peer_major: u8,
    pub peer_minor: u8,
    pub peer_build: u32,
    /// The device accepted a new HELLO while a session was up: every in-flight sequence is void.
    pub restarted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event<'a> {
    /// Handshake complete (the device's reply holds the HELLO_ACK).
    Up(Established),
    /// The handshake was refused. `local`: this end refused (the device's reply holds the REFUSE; a host that
    /// rejects the ACK has no reply); otherwise the peer refused.
    Refused { reason: RefuseReason, local: bool, peer_major: u8, peer_minor: u8 },
    /// A payload frame on a data channel.
    Data { channel: Channel, payload: &'a [u8] },
    /// IDENT_REQ or IDENT on the control channel.
    Control(Control),
    /// A carrier: only ack and credit changes.
    Ack,
}

/// Outcome of one received frame: the event, and how many bytes of `reply` to transmit (0 = none).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rx<'a> {
    pub event: Event<'a>,
    pub reply: usize,
}

#[derive(Clone, Debug)]
pub struct Link {
    cfg: Config,
    s: Session,
    chans: [Chan; CHANNELS],
    counters: Counters,
}

/// Tag shared by both ends after the handshake; never 0 (0 is the handshake session).
fn session_tag(host_nonce: u32, device_nonce: u32) -> u16 {
    let x = host_nonce ^ device_nonce.rotate_left(13);
    let t = ((x >> 16) ^ x) as u16;
    if t == 0 {
        1
    } else {
        t
    }
}

fn masked(credits: &[u16; CHANNELS], caps: u32) -> [u16; CHANNELS] {
    let mut out = *credits;
    for (i, c) in out.iter_mut().enumerate() {
        if caps.checked_shr(i as u32).unwrap_or(0) & 1 == 0 {
            *c = 0;
        }
    }
    out
}

/// The agreed parameters of a session, whichever end computed them.
struct Params {
    session: u16,
    caps: u32,
    max_frame: u16,
    peer_window: u16,
    tx_credits: [u16; CHANNELS],
}

impl Link {
    pub const fn new(role: Role, cfg: Config) -> Link {
        Link {
            cfg,
            s: Session {
                role,
                state: State::Down,
                session: 0,
                caps: 0,
                max_frame: 0,
                tx_window: 0,
                tx_next: 0,
                tx_acked: 0,
                rx_next: 0,
                ack_out: 0,
                nonce: 0,
                last_nonce: 0,
                have_last: false,
            },
            chans: [Chan { tx_credit: 0, tx_max: 0, rx_sent: 0, rx_pending: 0, rx_max: 0 }; CHANNELS],
            counters: Counters {
                refused: [0; Refusal::COUNT],
                hello_refused: 0,
                nonce_replay: 0,
                up: 0,
                down: 0,
                rx_ok: 0,
                tx_ok: 0,
                blocked_credit: 0,
                blocked_window: 0,
            },
        }
    }

    pub fn state(&self) -> State {
        self.s.state
    }
    pub fn role(&self) -> Role {
        self.s.role
    }
    pub fn counters(&self) -> &Counters {
        &self.counters
    }
    /// The session tag (0 while down).
    pub fn session(&self) -> u16 {
        self.s.session
    }
    /// Agreed capabilities (0 while down).
    pub fn caps(&self) -> u32 {
        self.s.caps
    }
    /// Frames sent and not yet acked.
    pub fn in_flight(&self) -> u32 {
        self.s.tx_next.wrapping_sub(self.s.tx_acked)
    }
    /// Frames this end may still send on `ch`.
    pub fn tx_credit(&self, ch: Channel) -> u16 {
        self.chan(ch).tx_credit
    }
    /// True when a carrier would tell the peer something (a new ack or a grant on any channel).
    pub fn needs_carrier(&self) -> bool {
        self.s.state == State::Up && (self.s.rx_next != self.s.ack_out || self.chans.iter().any(|c| c.rx_pending != 0))
    }

    /// The device's nonce for its next HELLO_ACK; the caller refreshes it from a random source after each handshake.
    pub fn set_nonce(&mut self, nonce: u32) {
        self.s.nonce = nonce;
    }

    /// Host-loss / link-down hook (#638): the session is void, nothing is sent or accepted until a new handshake.
    /// The last accepted nonce is kept so a replayed HELLO stays refused.
    pub fn link_lost(&mut self) {
        if self.s.state != State::Down {
            Counters::bump(&mut self.counters.down);
        }
        self.s.state = State::Down;
        self.s.session = 0;
        self.s.caps = 0;
    }

    #[allow(clippy::indexing_slicing)] // Channel is 0..CHANNELS by construction
    fn chan(&self, ch: Channel) -> &Chan {
        &self.chans[ch.index()]
    }

    #[allow(clippy::indexing_slicing)] // Channel is 0..CHANNELS by construction
    fn chan_mut(&mut self, ch: Channel) -> &mut Chan {
        &mut self.chans[ch.index()]
    }

    fn hdr0(&self, session: u16, ch: Channel, seq: u32, ack: u32, credit: u16) -> Header {
        Header { major: VERSION_MAJOR, minor: VERSION_MINOR, channel: ch, session, seq, ack, credit }
    }

    fn hello_body(&self, caps: u32, max_frame: u16) -> Hello {
        Hello {
            major: VERSION_MAJOR,
            minor: VERSION_MINOR,
            caps,
            max_frame,
            window: self.cfg.window,
            credits: masked(&self.cfg.credits, caps),
            nonce: self.s.nonce,
            build_id: self.cfg.build_id,
        }
    }

    /// A session-0 frame carrying `msg`.
    fn handshake_frame(&self, msg: &Control, out: &mut [u8]) -> Option<usize> {
        let mut body = [0u8; MAX_CONTROL];
        let n = msg.encode(&mut body)?;
        let payload = body.get(..n)?;
        encode(&self.hdr0(0, Channel::Control, 0, 0, 0), payload, out).ok()
    }

    /// Host: builds HELLO into `out` and waits for the answer. `nonce` must be fresh for every attempt.
    pub fn start(&mut self, nonce: u32, out: &mut [u8]) -> Result<usize, SendError> {
        if self.s.role != Role::Host || !self.cfg.usable() {
            return Err(SendError::NotAllowed);
        }
        let prev = self.s.nonce;
        self.s.nonce = nonce;
        let hello = Control::Hello(self.hello_body(self.cfg.caps & KNOWN_CAPS, self.cfg.max_frame));
        match self.handshake_frame(&hello, out) {
            Some(n) => {
                if self.s.state == State::Up {
                    Counters::bump(&mut self.counters.down);
                }
                self.s.state = State::HelloSent;
                self.s.session = 0;
                self.s.caps = 0;
                Ok(n)
            }
            None => {
                self.s.nonce = prev;
                Err(SendError::BufferTooSmall)
            }
        }
    }

    /// Feeds one received frame (exactly the frame's bytes). Refusals are counted and change nothing else.
    pub fn on_frame<'a>(&mut self, bytes: &'a [u8], reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        let r = self.process(bytes, reply);
        if let Err(e) = r {
            if let Some(c) = self.counters.refused.get_mut(e as usize) {
                Counters::bump(c);
            }
        }
        r
    }

    fn process<'a>(&mut self, bytes: &'a [u8], reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        let f = match decode(bytes) {
            Ok(f) => f,
            Err(Refusal::Version) => return self.foreign_major(bytes, reply),
            Err(e) => return Err(e),
        };
        let r = if f.header.session == 0 { self.on_handshake(&f, reply) } else { self.on_session(&f) };
        if r.is_ok() {
            Counters::bump(&mut self.counters.rx_ok);
        }
        r
    }

    /// A frame whose major is not ours (CRC and length held): the only things it may still do are end our wait
    /// for HELLO_ACK (host) or be answered with REFUSE{major} (device).
    fn foreign_major<'a>(&mut self, bytes: &[u8], reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        let raw = peek_raw(bytes).ok_or(Refusal::Version)?;
        if raw.channel != Channel::Control as u8 || raw.session != 0 {
            return Err(Refusal::Version);
        }
        let (maj, min) = (raw.major, raw.minor);
        match (self.s.role, self.s.state, raw.msg_type) {
            (Role::Host, State::HelloSent, Some(T_REFUSE | T_HELLO_ACK)) => {
                self.s.state = State::Down;
                let event = Event::Refused {
                    reason: RefuseReason::MajorMismatch,
                    local: false,
                    peer_major: maj,
                    peer_minor: min,
                };
                Ok(Rx { event, reply: 0 })
            }
            (Role::Device, _, Some(T_HELLO)) => self.refuse(RefuseReason::MajorMismatch, maj, min, reply),
            _ => Err(Refusal::Version),
        }
    }

    fn on_handshake<'a>(&mut self, f: &Frame<'_>, reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        let h = &f.header;
        if h.channel != Channel::Control || h.seq != 0 || h.ack != 0 || h.credit != 0 {
            return Err(Refusal::NotAllowed);
        }
        let msg = Control::decode(f.payload).ok_or(Refusal::BadControl)?;
        let waiting = self.s.state == State::HelloSent;
        match (self.s.role, msg) {
            (Role::Device, Control::Hello(hello)) => self.on_hello(&hello, reply),
            (Role::Host, Control::HelloAck { hello, echo }) if waiting => self.on_ack(&hello, echo),
            (Role::Host, Control::Refuse { reason, major, minor }) if waiting => {
                self.s.state = State::Down;
                Ok(Rx {
                    event: Event::Refused { reason, local: false, peer_major: major, peer_minor: minor },
                    reply: 0,
                })
            }
            _ => Err(Refusal::NotAllowed),
        }
    }

    /// Device: judges a HELLO. `None` = accept.
    fn judge_hello(&self, h: &Hello) -> Option<RefuseReason> {
        if h.major != VERSION_MAJOR {
            return Some(RefuseReason::MajorMismatch);
        }
        if self.s.have_last && h.nonce == self.s.last_nonce {
            return Some(RefuseReason::Nonce);
        }
        let caps = h.caps & self.cfg.caps & KNOWN_CAPS;
        if caps & Channel::Control.cap() == 0 || caps & self.cfg.required != self.cfg.required {
            return Some(RefuseReason::Caps);
        }
        let frame = h.max_frame.min(self.cfg.max_frame);
        if !self.cfg.usable() || frame < MIN_FRAME || h.window == 0 || h.credits.first().copied().unwrap_or(0) == 0 {
            return Some(RefuseReason::Frame);
        }
        None
    }

    fn refuse<'a>(&mut self, reason: RefuseReason, pmaj: u8, pmin: u8, reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        let msg = Control::Refuse { reason, major: VERSION_MAJOR, minor: VERSION_MINOR };
        let n = self.handshake_frame(&msg, reply).ok_or(Refusal::Oversize)?;
        Counters::bump(&mut self.counters.hello_refused);
        if reason == RefuseReason::Nonce {
            Counters::bump(&mut self.counters.nonce_replay);
        }
        let event = Event::Refused { reason, local: true, peer_major: pmaj, peer_minor: pmin };
        Ok(Rx { event, reply: n })
    }

    fn on_hello<'a>(&mut self, h: &Hello, reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        if let Some(reason) = self.judge_hello(h) {
            return self.refuse(reason, h.major, h.minor, reply);
        }
        let caps = h.caps & self.cfg.caps & KNOWN_CAPS;
        let max_frame = h.max_frame.min(self.cfg.max_frame);
        let ack = Control::HelloAck { hello: self.hello_body(caps, max_frame), echo: h.nonce };
        let n = self.handshake_frame(&ack, reply).ok_or(Refusal::Oversize)?;
        let p = Params {
            session: session_tag(h.nonce, self.s.nonce),
            caps,
            max_frame,
            peer_window: h.window,
            tx_credits: masked(&h.credits, caps),
        };
        let restarted = self.establish(&p);
        self.s.last_nonce = h.nonce;
        self.s.have_last = true;
        let up = Established {
            caps,
            max_frame,
            peer_major: h.major,
            peer_minor: h.minor,
            peer_build: h.build_id,
            restarted,
        };
        Ok(Rx { event: Event::Up(up), reply: n })
    }

    fn on_ack<'a>(&mut self, a: &Hello, echo: u32) -> Result<Rx<'a>, Refusal> {
        if echo != self.s.nonce {
            return Err(Refusal::StaleSession);
        }
        let reason = if a.major != VERSION_MAJOR {
            Some(RefuseReason::MajorMismatch)
        } else if a.caps & !(self.cfg.caps & KNOWN_CAPS) != 0
            || a.caps & Channel::Control.cap() == 0
            || a.caps & self.cfg.required != self.cfg.required
        {
            Some(RefuseReason::Caps)
        } else if a.max_frame > self.cfg.max_frame
            || a.max_frame < MIN_FRAME
            || a.window == 0
            || a.credits.first().copied().unwrap_or(0) == 0
        {
            Some(RefuseReason::Frame)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.s.state = State::Down;
            let event = Event::Refused { reason, local: true, peer_major: a.major, peer_minor: a.minor };
            return Ok(Rx { event, reply: 0 });
        }
        let p = Params {
            session: session_tag(self.s.nonce, a.nonce),
            caps: a.caps,
            max_frame: a.max_frame,
            peer_window: a.window,
            tx_credits: masked(&a.credits, a.caps),
        };
        let restarted = self.establish(&p);
        let up = Established {
            caps: a.caps,
            max_frame: a.max_frame,
            peer_major: a.major,
            peer_minor: a.minor,
            peer_build: a.build_id,
            restarted,
        };
        Ok(Rx { event: Event::Up(up), reply: 0 })
    }

    /// Starts a session: sequences at 0, credits as announced. Returns whether a session was up before.
    fn establish(&mut self, p: &Params) -> bool {
        let restarted = self.s.state == State::Up;
        self.s.state = State::Up;
        self.s.session = p.session;
        self.s.caps = p.caps;
        self.s.max_frame = p.max_frame;
        self.s.tx_window = p.peer_window;
        self.s.tx_next = 0;
        self.s.tx_acked = 0;
        self.s.rx_next = 0;
        self.s.ack_out = 0;
        let rx = masked(&self.cfg.credits, p.caps);
        for ((ch, tx), rx) in self.chans.iter_mut().zip(p.tx_credits).zip(rx) {
            *ch = Chan { tx_credit: tx, tx_max: tx, rx_sent: rx, rx_pending: 0, rx_max: rx };
        }
        Counters::bump(&mut self.counters.up);
        restarted
    }

    fn on_session<'a>(&mut self, f: &Frame<'a>) -> Result<Rx<'a>, Refusal> {
        let chk = self.check(f)?;
        let h = &f.header;
        self.s.tx_acked = h.ack;
        let c = self.chan_mut(h.channel);
        c.tx_credit = chk.credit;
        let event = if f.payload.is_empty() {
            Event::Ack
        } else {
            c.rx_sent = c.rx_sent.saturating_sub(1);
            self.s.rx_next = self.s.rx_next.wrapping_add(1);
            match chk.control {
                Some(m) => Event::Control(m),
                None => Event::Data { channel: h.channel, payload: f.payload },
            }
        };
        Ok(Rx { event, reply: 0 })
    }

    /// Every check of a session frame, without touching state: a refused frame leaves the link as it was.
    fn check(&self, f: &Frame<'_>) -> Result<Checked, Refusal> {
        let (s, h) = (&self.s, &f.header);
        if s.state != State::Up {
            return Err(Refusal::NotUp);
        }
        if h.session != s.session {
            return Err(Refusal::StaleSession);
        }
        if s.caps & h.channel.cap() == 0 {
            return Err(Refusal::ChannelOff);
        }
        if f.payload.len() > usize::from(s.max_frame).saturating_sub(HEADER_LEN) {
            return Err(Refusal::Oversize);
        }
        let behind = h.seq.wrapping_sub(s.rx_next);
        if behind != 0 {
            return Err(if behind >= 0x8000_0000 { Refusal::Duplicate } else { Refusal::Gap });
        }
        if h.ack.wrapping_sub(s.tx_acked) > s.tx_next.wrapping_sub(s.tx_acked) {
            return Err(Refusal::BadAck);
        }
        let c = self.chan(h.channel);
        let data = !f.payload.is_empty();
        if data && c.rx_sent == 0 {
            return Err(Refusal::CreditOverflow);
        }
        if data && h.seq.wrapping_sub(s.ack_out) >= u32::from(self.cfg.window) {
            return Err(Refusal::WindowOverflow);
        }
        let credit = c.tx_credit.checked_add(h.credit).filter(|v| *v <= c.tx_max).ok_or(Refusal::CreditOverflow)?;
        let control = if data && h.channel == Channel::Control {
            match Control::decode(f.payload) {
                Some(m @ (Control::IdentReq | Control::Ident(_))) => Some(m),
                Some(_) => return Err(Refusal::NotAllowed),
                None => return Err(Refusal::BadControl),
            }
        } else {
            None
        };
        Ok(Checked { credit, control })
    }

    /// Builds a payload frame on `ch` into `out`. Consumes one credit, one window slot and one sequence number.
    pub fn send(&mut self, ch: Channel, payload: &[u8], out: &mut [u8]) -> Result<usize, SendError> {
        self.can_send(ch, payload.len())?;
        let c = *self.chan(ch);
        let hdr = self.hdr0(self.s.session, ch, self.s.tx_next, self.s.rx_next, c.rx_pending);
        let n = encode(&hdr, payload, out).map_err(|e| match e {
            EncodeError::TooLarge => SendError::TooLarge,
            EncodeError::BufferTooSmall => SendError::BufferTooSmall,
        })?;
        self.s.tx_next = self.s.tx_next.wrapping_add(1);
        self.chan_mut(ch).tx_credit = c.tx_credit.saturating_sub(1);
        self.announced(ch);
        Counters::bump(&mut self.counters.tx_ok);
        Ok(n)
    }

    fn can_send(&mut self, ch: Channel, len: usize) -> Result<(), SendError> {
        if self.s.state != State::Up {
            return Err(SendError::NotUp);
        }
        if self.s.caps & ch.cap() == 0 {
            return Err(SendError::ChannelOff);
        }
        if len == 0 {
            return Err(SendError::Empty);
        }
        if len > usize::from(self.s.max_frame).saturating_sub(HEADER_LEN) {
            return Err(SendError::TooLarge);
        }
        if self.chan(ch).tx_credit == 0 {
            Counters::bump(&mut self.counters.blocked_credit);
            return Err(SendError::WouldBlock(Block::Credit));
        }
        if self.in_flight() >= u32::from(self.s.tx_window) {
            Counters::bump(&mut self.counters.blocked_window);
            return Err(SendError::WouldBlock(Block::Window));
        }
        Ok(())
    }

    /// An empty frame on `ch` that carries the current ack and any pending grant for `ch`. Takes no credit, no
    /// window and no sequence number, so it can always be sent.
    pub fn carrier(&mut self, ch: Channel, out: &mut [u8]) -> Result<usize, SendError> {
        if self.s.state != State::Up {
            return Err(SendError::NotUp);
        }
        if self.s.caps & ch.cap() == 0 {
            return Err(SendError::ChannelOff);
        }
        let pending = self.chan(ch).rx_pending;
        if pending == 0 && self.s.rx_next == self.s.ack_out {
            return Err(SendError::Nothing);
        }
        let hdr = self.hdr0(self.s.session, ch, self.s.tx_next, self.s.rx_next, pending);
        let n = encode(&hdr, &[], out).map_err(|_| SendError::BufferTooSmall)?;
        self.announced(ch);
        Ok(n)
    }

    /// Bookkeeping after a frame left: the ack is out and the channel's grants are announced.
    fn announced(&mut self, ch: Channel) {
        self.s.ack_out = self.s.rx_next;
        let c = self.chan_mut(ch);
        c.rx_sent = c.rx_sent.saturating_add(c.rx_pending);
        c.rx_pending = 0;
    }

    /// IDENT_REQ or IDENT on the control channel.
    pub fn send_control(&mut self, msg: &Control, out: &mut [u8]) -> Result<usize, SendError> {
        if !matches!(msg, Control::IdentReq | Control::Ident(_)) {
            return Err(SendError::NotAllowed);
        }
        let mut body = [0u8; MAX_CONTROL];
        let n = msg.encode(&mut body).ok_or(SendError::TooLarge)?;
        self.send(Channel::Control, body.get(..n).unwrap_or(&[]), out)
    }

    /// The receiver has `n` more free buffers on `ch`: promise them to the peer with the next frame or carrier.
    /// Never promises more than the maximum announced in the handshake.
    pub fn grant(&mut self, ch: Channel, n: u16) -> Result<(), GrantError> {
        if self.s.state != State::Up {
            return Err(GrantError::NotUp);
        }
        if self.s.caps & ch.cap() == 0 {
            return Err(GrantError::ChannelOff);
        }
        let c = self.chan_mut(ch);
        let total = c.rx_sent.checked_add(c.rx_pending).and_then(|v| v.checked_add(n)).filter(|v| *v <= c.rx_max);
        c.rx_pending = total.ok_or(GrantError::Overflow)?.saturating_sub(c.rx_sent);
        Ok(())
    }
}

struct Checked {
    credit: u16,
    control: Option<Control>,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Link {
    /// Seeds both sequence counters (for wrap tests): next to send, next expected.
    fn set_seqs(&mut self, tx: u32, rx: u32) {
        self.s.tx_next = tx;
        self.s.tx_acked = tx;
        self.s.rx_next = rx;
        self.s.ack_out = rx;
    }

    fn caps_for_test(&mut self, caps: u32) {
        self.s.caps = caps;
    }
}
