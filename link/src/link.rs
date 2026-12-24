//! The link state machine: handshake, sequence, credits and window. One [`Link`] per end; the same code runs on
//! the P4 (`Role::Host`, sends HELLO) and the C6 (`Role::Device`, answers it). No I/O: the caller hands in received
//! bytes and gets bytes to transmit in buffers it owns.
//!
//! Rules :
//! - Handshake frames use session 0, channel 0, seq 0, ack 0, credit 0. After HELLO_ACK both ends use the session tag
//!   the device chose (sent in HELLO_ACK) and restart both sequences at 0. A HELLO with a nonce among the last
//!   [`NONCE_RING`] accepted ones is refused (`Nonce`), so a host that retries after a lost ACK must send a fresh nonce.
//! - Every frame carries the cumulative ack. A frame with a payload takes one sequence number, one channel credit
//!   and one window slot (window = frames sent and not yet acked). An empty frame (a carrier) takes none of them and
//!   carries only ack and credit grants; its seq is the sender's next, so a lost frame still shows as a gap.
//! - Credits: the receiver grants with [`Link::grant`] only when it has a free buffer. The header credit field is the
//!   CUMULATIVE number of credits granted on that channel (mod 2^16) since the session began, on every frame of the
//!   channel; the sender applies the difference to what it saw last, so a duplicated frame grants nothing twice. A sender without credit or window gets `WouldBlock`, nothing is dropped.
//! - Commit on encode: `send`, `send_control`, `carrier` and `start` update the link when they build a frame. The
//!   caller must transmit that buffer; if it cannot, the peer would see a gap, so call [`Link::link_lost`] and
//!   handshake again.
//! - `on_frame` needs a reply buffer of at least [`REPLY_MIN`] bytes; a smaller one is `Refusal::ReplyBuffer`.
//! - Window reserve (#636): when both ends speak minor 1 or later and the window has at least 2 slots, the last
//!   [`CONTROL_RESERVE`] slot is for the control channel alone, so bulk can never fill the window and starve control.
//!   Both the sender (`WouldBlock`) and the receiver (`WindowOverflow`) apply it; carriers and heartbeats take no slot.
//! - Heartbeat (#636): between minor-1 peers an idle end sends an empty control frame every `heartbeat_ms` (default
//!   [`HEARTBEAT_DEFAULT_MS`]; no new wire message, no credit, no window slot). With `loss_ms` set, an end that accepted
//!   no frame for that long declares the peer lost (never against a minor-0 peer, which sends none and which a device
//!   therefore grants no radio channel, [`RADIO_CAPS`]): [`Link::tick`] reports [`Event::PeerLost`] and the link goes
//!   down; the host then starts a new handshake, and a device accepts any
//!   HELLO whatever state it is in, so either end can reset without the other being re-initialised. Time comes only
//!   from [`Link::tick`]; `on_frame` stamps liveness with the last tick and the first tick after a handshake rebases
//!   the timers, so call tick every pass.
//! - A refused frame changes no link state and bumps exactly one counter.
//! - HELLO refusal precedence on the device: Major, Nonce, Caps, Frame.

use crate::frame::{
    decode, encode, peek_raw, Channel, EncodeError, Frame, Header, Refusal, CAP_BT, CHANNELS, HEADER_LEN, KNOWN_CAPS,
    MAX_FRAME, MINOR_DELTAS, MINOR_TIME, RADIO_CAPS, VERSION_MAJOR, VERSION_MINOR,
};
use crate::msg::{Control, Hello, RefuseReason, MAX_CONTROL, T_BT_SET, T_HELLO, T_HELLO_ACK, T_REFUSE};

/// Smallest agreed frame size: a control message and a header must fit.
pub const MIN_FRAME: u16 = 128;
/// Largest credit count a channel may announce: the cumulative grant field is read mod 2^16 as a delta, which is
/// unambiguous only while a delta stays below half the range.
pub const MAX_CREDIT: u16 = 0x7FFF;
/// Window slots only the control channel may use (minor 1 and later, window of at least 2).
pub const CONTROL_RESERVE: u32 = 1;
/// Heartbeat interval used when `Config::heartbeat_ms` is 0: heartbeats are mandatory between minor-1 peers, because
/// the peer's loss detection relies on them. A smaller `heartbeat_ms` overrides it; a larger one is capped to it.
pub const HEARTBEAT_DEFAULT_MS: u32 = 1000;
/// How many accepted HELLO nonces the device remembers; an older one is accepted again.
pub const NONCE_RING: usize = 4;
/// Smallest reply buffer `on_frame` needs: a header and the largest control message.
pub const REPLY_MIN: usize = HEADER_LEN + MAX_CONTROL;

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
    /// Send an empty control frame after this many ms without sending anything; 0 or above [`HEARTBEAT_DEFAULT_MS`]
    /// = [`HEARTBEAT_DEFAULT_MS`].
    /// Heartbeats cannot be switched off towards a minor-1 peer; a minor-0 peer is never sent one.
    pub heartbeat_ms: u32,
    /// Declare the peer lost after this many ms without an accepted frame; 0 = never. Only armed against a minor-1
    /// peer (a minor-0 peer sends no heartbeats). Either 0 or at least twice [`HEARTBEAT_DEFAULT_MS`] (the peer's interval
    /// is at most that), so one lost heartbeat does not drop the link; [`Config::usable`] refuses anything else.
    pub loss_ms: u32,
}

#[allow(clippy::indexing_slicing)] // i < CHANNELS
const fn credits_ok(c: &[u16; CHANNELS]) -> bool {
    let mut ok = true;
    let mut i = 0;
    while i < CHANNELS {
        ok &= c[i] <= MAX_CREDIT;
        i = i.wrapping_add(1);
    }
    ok
}

impl Config {
    pub const fn usable(&self) -> bool {
        self.max_frame >= MIN_FRAME
            && self.max_frame as usize <= MAX_FRAME
            && self.window >= 1
            && self.credits[0] >= 1
            && credits_ok(&self.credits)
            && self.caps & Channel::Control.cap() != 0
            && (self.loss_ms == 0 || self.loss_ms >= 2 * HEARTBEAT_DEFAULT_MS)
    }
}

/// Per-channel state, 14 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Chan {
    /// Frames this end may still send on the channel, and the most it can ever hold (the peer's announcement).
    tx_credit: u16,
    tx_max: u16,
    /// Credits announced to the peer and not yet used, credits granted but not yet announced, and the maximum.
    rx_sent: u16,
    rx_pending: u16,
    rx_max: u16,
    /// The peer's cumulative grant total last seen (the header credit field), and ours announced so far. Grants
    /// are cumulative so a duplicated frame changes nothing.
    tx_seen: u16,
    rx_total: u16,
}

/// Link-wide session state, at most 80 bytes.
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
    /// The last [`NONCE_RING`] accepted HELLO nonces (device), and the previous session tag.
    recent: [u32; NONCE_RING],
    recent_len: u8,
    recent_pos: u8,
    last_session: u16,
    /// The peer's protocol minor (0 while down); minor-1 messages and the window reserve need >= 1.
    peer_minor: u8,
    /// The minor this end announces: [`VERSION_MINOR`], or [`COMPAT_MINOR`] after [`Link::set_compat`] (host).
    minor: u8,
    /// The clock as of the last [`Link::tick`], the last accepted frame and the last frame built (ms, wrapping).
    now: u32,
    last_rx: u32,
    last_tx: u32,
    /// False from establish until the first [`Link::tick`], which rebases the two stamps above onto its own clock:
    /// the clock only moves in `tick`, so a stamp taken in `on_frame` may be arbitrarily old.
    armed: bool,
}

const _: () = assert!(core::mem::size_of::<Chan>() <= 16);

/// The minor a host falls back to for a device that does not answer minor 3 or later (#899): the last with the short HELLO.
pub const COMPAT_MINOR: u8 = MINOR_TIME;
/// The channels the minor-2 contract defined (bodies of Wifi, Hci, Lora and Net came later).
pub const COMPAT_CAPS: u32 =
    (1 << Channel::Control as u32) | (1 << Channel::Diag as u32) | (1 << Channel::Backlight as u32);
const _: () = assert!(core::mem::size_of::<Session>() <= 80);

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
    /// A carrier or heartbeat: only ack and credit changes.
    Ack,
    /// [`Link::tick`]: no frame was accepted for `loss_ms`; the link is down and needs a new handshake.
    PeerLost,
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

/// Tag the device picks and sends in HELLO_ACK; never 0 (0 is the handshake session) and never `previous`.
fn session_tag(host_nonce: u32, device_nonce: u32, previous: u16) -> u16 {
    let x = host_nonce ^ device_nonce.rotate_left(13);
    let mut t = ((x >> 16) ^ (x & 0xFFFF)) as u16;
    if t == 0 {
        t = 1;
    }
    if t == previous {
        t = t.wrapping_add(1);
        if t == 0 {
            t = 1;
        }
    }
    t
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
    peer_minor: u8,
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
                recent: [0; NONCE_RING],
                recent_len: 0,
                recent_pos: 0,
                last_session: 0,
                peer_minor: 0,
                minor: VERSION_MINOR,
                now: 0,
                last_rx: 0,
                last_tx: 0,
                armed: false,
            },
            chans: [Chan { tx_credit: 0, tx_max: 0, rx_sent: 0, rx_pending: 0, rx_max: 0, tx_seen: 0, rx_total: 0 };
                CHANNELS],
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
    /// The sequence number up to which the peer has acked our frames, and how many are out beyond it.
    pub fn acks(&self) -> (u32, u32) {
        (self.s.tx_acked, self.s.tx_next.wrapping_sub(self.s.tx_acked))
    }
    /// Frames this end may still send on `ch`.
    pub fn tx_credit(&self, ch: Channel) -> u16 {
        self.chan(ch).tx_credit
    }
    /// True when a carrier would tell the peer something (a new ack or a grant on any channel).
    pub fn needs_carrier(&self) -> bool {
        self.s.state == State::Up && (self.s.rx_next != self.s.ack_out || self.chans.iter().any(|c| c.rx_pending != 0))
    }

    fn seen_nonce(&self, n: u32) -> bool {
        self.s.recent.iter().take(usize::from(self.s.recent_len)).any(|r| *r == n)
    }

    #[allow(clippy::indexing_slicing)] // recent_pos is kept below NONCE_RING
    fn remember_nonce(&mut self, n: u32) {
        self.s.recent[usize::from(self.s.recent_pos)] = n;
        self.s.recent_pos = (usize::from(self.s.recent_pos).wrapping_add(1) % NONCE_RING) as u8;
        self.s.recent_len = self.s.recent_len.saturating_add(1).min(NONCE_RING as u8);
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
        self.s.peer_minor = 0;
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
        Header { major: VERSION_MAJOR, minor: self.s.minor, channel: ch, session, seq, ack, credit }
    }

    fn hello_body(&self, caps: u32, max_frame: u16) -> Hello {
        Hello {
            major: VERSION_MAJOR,
            minor: self.s.minor,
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

    /// Host: announce the minor-2 contract (`COMPAT_MINOR`) in the next HELLO and in every frame of the session, with
    /// only the channels that contract defined (control, diag, backlight). A device image that predates minor 3 (the
    /// `c6rec` recovery image in flash is only rewritten when its fw_id changes) refuses the longer minor-3 HELLO in
    /// silence (#899); this is how a current P4 still reaches it. Off restores the full contract.
    pub fn set_compat(&mut self, on: bool) {
        if self.s.role == Role::Host {
            self.s.minor = if on { COMPAT_MINOR } else { VERSION_MINOR };
        }
    }

    /// Whether the next HELLO announces the minor-2 contract.
    pub fn compat(&self) -> bool {
        self.s.minor != VERSION_MINOR
    }

    fn announced_caps(&self) -> u32 {
        if self.compat() {
            KNOWN_CAPS & COMPAT_CAPS
        } else {
            KNOWN_CAPS
        }
    }

    /// What this end may be granted: for a host what its HELLO offered (a compat HELLO offers only the minor-2 channels,
    /// so an ACK granting more than that is refused), for a device its own configuration.
    fn offered_caps(&self) -> u32 {
        match self.s.role {
            Role::Host => self.cfg.caps & self.announced_caps(),
            Role::Device => self.cfg.caps & KNOWN_CAPS,
        }
    }

    /// Host: builds HELLO into `out` and waits for the answer. `nonce` must be fresh for every attempt.
    pub fn start(&mut self, nonce: u32, out: &mut [u8]) -> Result<usize, SendError> {
        if self.s.role != Role::Host || !self.cfg.usable() {
            return Err(SendError::NotAllowed);
        }
        let prev = self.s.nonce;
        self.s.nonce = nonce;
        let hello = Control::Hello(self.hello_body(self.cfg.caps & self.announced_caps(), self.cfg.max_frame));
        match self.handshake_frame(&hello, out) {
            Some(n) => {
                if self.s.state == State::Up {
                    Counters::bump(&mut self.counters.down);
                }
                self.s.state = State::HelloSent;
                self.s.session = 0;
                self.s.caps = 0;
                self.s.peer_minor = 0;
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
        if let Err(e) = r
            && let Some(c) = self.counters.refused.get_mut(e as usize)
        {
            Counters::bump(c);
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
                self.s.peer_minor = 0;
                let event = Event::Refused {
                    reason: RefuseReason::MajorMismatch,
                    local: false,
                    peer_major: maj,
                    peer_minor: min,
                };
                Ok(Rx { event, reply: 0 })
            }
            (Role::Device, _, Some(T_HELLO)) => self.refuse(RefuseReason::MajorMismatch, (maj, min), 0, reply), // no echo: the nonce's place is unknown across majors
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
            (Role::Host, Control::HelloAck { hello, echo, session }) if waiting => self.on_ack(&hello, echo, session),
            (Role::Host, Control::Refuse { reason, major, minor, echo }) if waiting => {
                if echo != self.s.nonce {
                    return Err(Refusal::StaleSession); // an answer to an earlier attempt
                }
                self.s.state = State::Down;
                self.s.peer_minor = 0;
                Ok(Rx {
                    event: Event::Refused { reason, local: false, peer_major: major, peer_minor: minor },
                    reply: 0,
                })
            }
            _ => Err(Refusal::NotAllowed),
        }
    }

    /// Device: what a HELLO gets of what it asks. No radio for a peer without heartbeats: it could be gone for hours and
    /// the radio would stay on for it.
    fn granted(&self, h: &Hello) -> u32 {
        let radio = if h.minor < MINOR_DELTAS { RADIO_CAPS } else { 0 };
        h.caps & self.cfg.caps & KNOWN_CAPS & !radio
    }

    /// Device: judges a HELLO. `None` = accept.
    fn judge_hello(&self, h: &Hello) -> Option<RefuseReason> {
        if h.major != VERSION_MAJOR {
            return Some(RefuseReason::MajorMismatch);
        }
        if self.seen_nonce(h.nonce) {
            return Some(RefuseReason::Nonce);
        }
        let caps = self.granted(h);
        if caps & Channel::Control.cap() == 0 || caps & self.cfg.required != self.cfg.required {
            return Some(RefuseReason::Caps);
        }
        let frame = h.max_frame.min(self.cfg.max_frame);
        if !self.cfg.usable()
            || frame < MIN_FRAME
            || h.window == 0
            || !credits_ok(&h.credits)
            || h.credits.first().copied().unwrap_or(0) == 0
        {
            return Some(RefuseReason::Frame);
        }
        None
    }

    fn refuse<'a>(
        &mut self,
        reason: RefuseReason,
        peer: (u8, u8),
        echo: u32,
        reply: &mut [u8],
    ) -> Result<Rx<'a>, Refusal> {
        let (pmaj, pmin) = peer;
        let msg = Control::Refuse { reason, major: VERSION_MAJOR, minor: VERSION_MINOR, echo };
        let n = self.handshake_frame(&msg, reply).ok_or(Refusal::ReplyBuffer)?;
        Counters::bump(&mut self.counters.hello_refused);
        if reason == RefuseReason::Nonce {
            Counters::bump(&mut self.counters.nonce_replay);
        }
        let event = Event::Refused { reason, local: true, peer_major: pmaj, peer_minor: pmin };
        Ok(Rx { event, reply: n })
    }

    fn on_hello<'a>(&mut self, h: &Hello, reply: &mut [u8]) -> Result<Rx<'a>, Refusal> {
        if let Some(reason) = self.judge_hello(h) {
            return self.refuse(reason, (h.major, h.minor), h.nonce, reply);
        }
        let caps = self.granted(h);
        let max_frame = h.max_frame.min(self.cfg.max_frame);
        let session = session_tag(h.nonce, self.s.nonce, self.s.last_session);
        let ack = Control::HelloAck { hello: self.hello_body(caps, max_frame), echo: h.nonce, session };
        let n = self.handshake_frame(&ack, reply).ok_or(Refusal::ReplyBuffer)?;
        let p = Params {
            session,
            caps,
            max_frame,
            peer_window: h.window,
            tx_credits: masked(&h.credits, caps),
            peer_minor: h.minor,
        };
        let restarted = self.establish(&p);
        self.remember_nonce(h.nonce);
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

    fn on_ack<'a>(&mut self, a: &Hello, echo: u32, session: u16) -> Result<Rx<'a>, Refusal> {
        if echo != self.s.nonce {
            return Err(Refusal::StaleSession);
        }
        let reason = if a.major != VERSION_MAJOR {
            Some(RefuseReason::MajorMismatch)
        } else if a.caps & !self.offered_caps() != 0
            || a.caps & Channel::Control.cap() == 0
            || a.caps & self.cfg.required != self.cfg.required
        {
            Some(RefuseReason::Caps)
        } else if a.max_frame > self.cfg.max_frame
            || a.max_frame < MIN_FRAME
            || a.window == 0
            || session == 0
            || !credits_ok(&a.credits)
            || a.credits.first().copied().unwrap_or(0) == 0
        {
            Some(RefuseReason::Frame)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.s.state = State::Down;
            self.s.peer_minor = 0;
            let event = Event::Refused { reason, local: true, peer_major: a.major, peer_minor: a.minor };
            return Ok(Rx { event, reply: 0 });
        }
        let p = Params {
            session,
            caps: a.caps,
            max_frame: a.max_frame,
            peer_window: a.window,
            tx_credits: masked(&a.credits, a.caps),
            peer_minor: a.minor,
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
        self.s.last_session = p.session;
        self.s.caps = p.caps;
        self.s.max_frame = p.max_frame;
        self.s.tx_window = p.peer_window;
        self.s.tx_next = 0;
        self.s.tx_acked = 0;
        self.s.rx_next = 0;
        self.s.ack_out = 0;
        self.s.peer_minor = p.peer_minor;
        self.s.armed = false;
        let rx = masked(&self.cfg.credits, p.caps);
        for ((ch, tx), rx) in self.chans.iter_mut().zip(p.tx_credits).zip(rx) {
            *ch = Chan { tx_credit: tx, tx_max: tx, rx_sent: rx, rx_pending: 0, rx_max: rx, tx_seen: 0, rx_total: 0 };
        }
        Counters::bump(&mut self.counters.up);
        restarted
    }

    fn on_session<'a>(&mut self, f: &Frame<'a>) -> Result<Rx<'a>, Refusal> {
        let chk = self.check(f)?;
        self.s.last_rx = self.s.now; // only an accepted session frame is liveness (not a refused HELLO)
        let h = &f.header;
        self.s.tx_acked = h.ack;
        let c = self.chan_mut(h.channel);
        c.tx_credit = chk.credit;
        c.tx_seen = chk.seen;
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
        if data && h.seq.wrapping_sub(s.ack_out) >= self.window_limit(u32::from(self.cfg.window), h.channel) {
            return Err(Refusal::WindowOverflow);
        }
        // the field is the peer's cumulative total: only the part we have not seen is new
        let grant = h.credit.wrapping_sub(c.tx_seen);
        let credit = c.tx_credit.checked_add(grant).filter(|v| *v <= c.tx_max).ok_or(Refusal::CreditOverflow)?;
        let control = if data && h.channel == Channel::Control {
            match Control::decode(f.payload) {
                Some(m) if self.control_allowed(&m, false) => Some(m),
                Some(_) => return Err(Refusal::NotAllowed),
                None => return Err(Refusal::BadControl),
            }
        } else {
            None
        };
        Ok(Checked { credit, seen: h.credit, control })
    }

    /// Slots of `window` that `ch` may fill: bulk channels leave [`CONTROL_RESERVE`] for control when both ends speak
    /// minor 1 or later and the window has room for both.
    fn window_limit(&self, window: u32, ch: Channel) -> u32 {
        if ch != Channel::Control && self.s.peer_minor >= MINOR_DELTAS && window > CONTROL_RESERVE {
            window.saturating_sub(CONTROL_RESERVE)
        } else {
            window
        }
    }

    /// Whether this end may carry `m` on the control channel: `sending` for outgoing, else incoming. Minor-1 messages
    /// need a minor-1 peer, because a minor-0 peer would refuse them and then see a gap on every later frame.
    fn control_allowed(&self, m: &Control, sending: bool) -> bool {
        let new = self.s.peer_minor >= MINOR_DELTAS;
        let time = self.s.peer_minor >= MINOR_TIME;
        let bt = self.s.caps & CAP_BT != 0;
        let (host, dev) = (self.s.role == Role::Host, self.s.role == Role::Device);
        match m {
            Control::IdentReq | Control::Ident(_) => true,
            Control::Quiesce { .. } => new && if sending { host } else { dev },
            Control::QuiesceAck { .. } => new && if sending { dev } else { host },
            Control::Error { .. } => new,
            // minor 2 (#779): the host asks, the device answers
            Control::TimeReq { .. } => time && if sending { host } else { dev },
            Control::Time { .. } => time && if sending { dev } else { host },
            // #873: only when both ends know them
            Control::BtSet { .. } => bt && if sending { host } else { dev },
            Control::BtState(_) => bt && if sending { dev } else { host },
            _ => false,
        }
    }

    /// Builds a payload frame on `ch` into `out`. Consumes one credit, one window slot and one sequence number.
    pub fn send(&mut self, ch: Channel, payload: &[u8], out: &mut [u8]) -> Result<usize, SendError> {
        self.can_send(ch, payload.len())?;
        let c = *self.chan(ch);
        let hdr = self.hdr0(self.s.session, ch, self.s.tx_next, self.s.rx_next, c.rx_total.wrapping_add(c.rx_pending));
        let n = encode(&hdr, payload, out).map_err(|e| match e {
            EncodeError::TooLarge => SendError::TooLarge,
            EncodeError::BufferTooSmall => SendError::BufferTooSmall,
        })?;
        self.s.tx_next = self.s.tx_next.wrapping_add(1);
        self.s.last_tx = self.s.now;
        self.chan_mut(ch).tx_credit = c.tx_credit.saturating_sub(1);
        self.announced(ch);
        Counters::bump(&mut self.counters.tx_ok);
        Ok(n)
    }

    fn can_send(&mut self, ch: Channel, len: usize) -> Result<(), SendError> {
        let r = self.send_gate(ch, len);
        match r {
            Err(SendError::WouldBlock(Block::Credit)) => Counters::bump(&mut self.counters.blocked_credit),
            Err(SendError::WouldBlock(Block::Window)) => Counters::bump(&mut self.counters.blocked_window),
            _ => {}
        }
        r
    }

    /// Whether a payload frame of `len` bytes could be built on `ch` now (no counters, no state change).
    fn send_gate(&self, ch: Channel, len: usize) -> Result<(), SendError> {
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
            return Err(SendError::WouldBlock(Block::Credit));
        }
        if self.in_flight() >= self.window_limit(u32::from(self.s.tx_window), ch) {
            return Err(SendError::WouldBlock(Block::Window));
        }
        Ok(())
    }

    /// True when a frame on `ch` would be accepted by `send` right now: the channel is on, has a credit and a window
    /// slot (counting the control reserve). The scheduler asks this; it changes nothing.
    pub fn may_send(&self, ch: Channel) -> bool {
        self.send_gate(ch, 1).is_ok()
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
        let total = self.chan(ch).rx_total.wrapping_add(pending);
        let hdr = self.hdr0(self.s.session, ch, self.s.tx_next, self.s.rx_next, total);
        let n = encode(&hdr, &[], out).map_err(|_| SendError::BufferTooSmall)?;
        self.announced(ch);
        self.s.last_tx = self.s.now;
        Ok(n)
    }

    /// Advances the clock (ms, wrapping) and does the timed work. Call it every pass of the link task, in any state,
    /// at least every heartbeat interval: `Ok(Some)` with `Event::PeerLost` when nothing was accepted for `loss_ms`
    /// (the link is then down), or with `Event::Ack` and a heartbeat in `out` to transmit when nothing was sent for
    /// the heartbeat interval. The first tick after a handshake only starts the timers (the clock does not move
    /// between ticks). Between minor-1 peers heartbeats are mandatory and loss detection is armed; a minor-0 peer sends
    /// none, so it gets neither. `Err(BufferTooSmall)` when `out` cannot hold a header; nothing changes then.
    pub fn tick(&mut self, now_ms: u32, out: &mut [u8]) -> Result<Option<Rx<'static>>, SendError> {
        self.s.now = now_ms;
        if self.s.state != State::Up || self.s.peer_minor < MINOR_DELTAS {
            return Ok(None);
        }
        if !self.s.armed {
            self.s.armed = true;
            self.s.last_rx = now_ms;
            self.s.last_tx = now_ms;
            return Ok(None);
        }
        if self.cfg.loss_ms != 0 && now_ms.wrapping_sub(self.s.last_rx) >= self.cfg.loss_ms {
            self.link_lost();
            return Ok(Some(Rx { event: Event::PeerLost, reply: 0 }));
        }
        // never slower than the default, so the peer's interval is at most HEARTBEAT_DEFAULT_MS by construction
        let every = match self.cfg.heartbeat_ms {
            0 => HEARTBEAT_DEFAULT_MS,
            ms => ms.min(HEARTBEAT_DEFAULT_MS),
        };
        if now_ms.wrapping_sub(self.s.last_tx) < every {
            return Ok(None);
        }
        let ch = Channel::Control;
        let total = self.chan(ch).rx_total.wrapping_add(self.chan(ch).rx_pending);
        let hdr = self.hdr0(self.s.session, ch, self.s.tx_next, self.s.rx_next, total);
        let n = encode(&hdr, &[], out).map_err(|_| SendError::BufferTooSmall)?;
        self.announced(ch);
        self.s.last_tx = now_ms;
        Ok(Some(Rx { event: Event::Ack, reply: n }))
    }

    /// Bookkeeping after a frame left: the ack is out and the channel's grants are announced.
    fn announced(&mut self, ch: Channel) {
        self.s.ack_out = self.s.rx_next;
        let c = self.chan_mut(ch);
        c.rx_sent = c.rx_sent.saturating_add(c.rx_pending);
        c.rx_total = c.rx_total.wrapping_add(c.rx_pending);
        c.rx_pending = 0;
    }

    /// IDENT_REQ, IDENT, (to a minor-1 peer) QUIESCE, QUIESCE_ACK and ERROR, (to a minor-2 peer) TIME_REQ and TIME, and
    /// (when both ends agreed on [`CAP_BT`]) BT_SET and BT_STATE, on the control channel.
    pub fn send_control(&mut self, msg: &Control, out: &mut [u8]) -> Result<usize, SendError> {
        if !self.control_allowed(msg, true) {
            return Err(SendError::NotAllowed);
        }
        let mut body = [0u8; MAX_CONTROL];
        let n = msg.encode(&mut body).ok_or(SendError::TooLarge)?;
        self.send(Channel::Control, body.get(..n).unwrap_or(&[]), out)
    }

    /// `send_control` of a BT_SET, without the code of every other message: the P4 has little room for it.
    pub fn send_bt_set(&mut self, on: bool, out: &mut [u8]) -> Result<usize, SendError> {
        if !self.control_allowed(&Control::BtSet { on }, true) {
            return Err(SendError::NotAllowed);
        }
        self.send(Channel::Control, &[T_BT_SET, u8::from(on)], out)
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
    seen: u16,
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
