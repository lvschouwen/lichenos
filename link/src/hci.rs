//! Bluetooth HCI over the link (channel 5, #873): one HCI packet per payload in the H4 framing (a one-byte packet
//! indicator, then the packet), so the P4 can run a host stack over the C6's controller. Pure and host-tested: framing and
//! length checks, the few commands bring-up and advertising need, the events that answer them, and the bring-up sequence
//! (reset, read the version, set the event masks) as a state machine a mock controller can drive.
//!
//! Off by default: nothing here is reached until the C6's policy (#638) enables Bluetooth. A packet that does not parse is a
//! refusal, never a guess; the controller's bytes are as untrusted as the air's.
//!
//! Only what the first slices need is typed; every other packet passes as a checked frame (`Packet::Event`/`Acl` with raw
//! bytes), so a host stack that wants more (`trouble-host` and `bt-hci`) can sit on the same channel unchanged.

// Every index and sum below is bounded by a length checked just before it (and the whole module is run over every
// two-byte prefix by `nothing_panics_on_arbitrary_bytes`).
#![allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

pub const IND_COMMAND: u8 = 1;
pub const IND_ACL: u8 = 2;
pub const IND_SCO: u8 = 3;
pub const IND_EVENT: u8 = 4;

/// Longest command parameter block (one length byte).
pub const CMD_PARAMS_MAX: usize = 255;
/// Longest ACL data a controller of this class takes (LE data length extension limit).
pub const ACL_MAX: usize = 251;
pub const EVENT_PARAMS_MAX: usize = 255;

/// Opcodes (OGF << 10 | OCF).
pub mod opcode {
    pub const RESET: u16 = 0x0C03;
    pub const SET_EVENT_MASK: u16 = 0x0C01;
    pub const READ_LOCAL_VERSION: u16 = 0x1001;
    pub const LE_SET_EVENT_MASK: u16 = 0x2001;
    pub const LE_SET_ADV_PARAMS: u16 = 0x2006;
    pub const LE_SET_ADV_DATA: u16 = 0x2008;
    pub const LE_SET_SCAN_RSP_DATA: u16 = 0x2009;
    pub const LE_SET_ADV_ENABLE: u16 = 0x200A;
}

pub mod event {
    pub const DISCONNECTION_COMPLETE: u8 = 0x05;
    pub const COMMAND_COMPLETE: u8 = 0x0E;
    pub const COMMAND_STATUS: u8 = 0x0F;
    pub const HARDWARE_ERROR: u8 = 0x10;
    pub const LE_META: u8 = 0x3E;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HciError {
    Empty,
    /// A packet indicator this link does not carry (SCO is refused: no voice over this channel).
    BadIndicator,
    /// The length field disagrees with the payload.
    BadLength,
    Oversize,
    /// A typed event whose parameters are shorter than its definition.
    Short,
}

/// A received packet, checked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Packet<'a> {
    Command { opcode: u16, params: &'a [u8] },
    Acl { handle: u16, flags: u8, data: &'a [u8] },
    Event { code: u8, params: &'a [u8] },
}

/// Parses one H4 payload. The length fields must account for every byte.
pub fn decode(payload: &[u8]) -> Result<Packet<'_>, HciError> {
    let (&ind, rest) = payload.split_first().ok_or(HciError::Empty)?;
    match ind {
        IND_COMMAND => {
            let [o0, o1, n, params @ ..] = rest else { return Err(HciError::BadLength) };
            if usize::from(*n) != params.len() {
                return Err(HciError::BadLength);
            }
            Ok(Packet::Command { opcode: u16::from_le_bytes([*o0, *o1]), params })
        }
        IND_ACL => {
            let [h0, h1, l0, l1, data @ ..] = rest else { return Err(HciError::BadLength) };
            let len = usize::from(u16::from_le_bytes([*l0, *l1]));
            if len != data.len() {
                return Err(HciError::BadLength);
            }
            if len > ACL_MAX {
                return Err(HciError::Oversize);
            }
            let h = u16::from_le_bytes([*h0, *h1]);
            Ok(Packet::Acl { handle: h & 0x0FFF, flags: (h >> 12) as u8, data })
        }
        IND_EVENT => {
            let [code, n, params @ ..] = rest else { return Err(HciError::BadLength) };
            if usize::from(*n) != params.len() {
                return Err(HciError::BadLength);
            }
            Ok(Packet::Event { code: *code, params })
        }
        _ => Err(HciError::BadIndicator),
    }
}

/// Writes a command packet into `out`; returns its length.
pub fn encode_command(opcode: u16, params: &[u8], out: &mut [u8]) -> Result<usize, HciError> {
    if params.len() > CMD_PARAMS_MAX {
        return Err(HciError::Oversize);
    }
    let n = 4 + params.len();
    let out = out.get_mut(..n).ok_or(HciError::Oversize)?;
    out[0] = IND_COMMAND;
    out[1..3].copy_from_slice(&opcode.to_le_bytes());
    out[3] = params.len() as u8;
    out[4..].copy_from_slice(params);
    Ok(n)
}

/// Writes an ACL packet (handle 12 bits, flags 4 bits).
pub fn encode_acl(handle: u16, flags: u8, data: &[u8], out: &mut [u8]) -> Result<usize, HciError> {
    if data.len() > ACL_MAX || handle > 0x0FFF || flags > 0x0F {
        return Err(HciError::Oversize);
    }
    let n = 5 + data.len();
    let out = out.get_mut(..n).ok_or(HciError::Oversize)?;
    out[0] = IND_ACL;
    out[1..3].copy_from_slice(&(handle | u16::from(flags) << 12).to_le_bytes());
    out[3..5].copy_from_slice(&(data.len() as u16).to_le_bytes());
    out[5..].copy_from_slice(data);
    Ok(n)
}

/// Writes an event packet (the controller's side; the host side uses it in tests).
pub fn encode_event(code: u8, params: &[u8], out: &mut [u8]) -> Result<usize, HciError> {
    if params.len() > EVENT_PARAMS_MAX {
        return Err(HciError::Oversize);
    }
    let n = 3 + params.len();
    let out = out.get_mut(..n).ok_or(HciError::Oversize)?;
    out[0] = IND_EVENT;
    out[1] = code;
    out[2] = params.len() as u8;
    out[3..].copy_from_slice(params);
    Ok(n)
}

/// What a controller answered to a command.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer<'a> {
    /// Command Complete: the opcode, the status byte and the return parameters after it.
    Complete { opcode: u16, status: u8, ret: &'a [u8] },
    /// Command Status: accepted (status 0) or refused; the result comes as a later event.
    Status { opcode: u16, status: u8 },
}

/// Reads Command Complete and Command Status events; None for any other event.
pub fn answer<'a>(code: u8, params: &'a [u8]) -> Result<Option<Answer<'a>>, HciError> {
    Ok(match code {
        event::COMMAND_COMPLETE => {
            let [_credits, o0, o1, status, ret @ ..] = params else { return Err(HciError::Short) };
            Some(Answer::Complete { opcode: u16::from_le_bytes([*o0, *o1]), status: *status, ret })
        }
        event::COMMAND_STATUS => {
            let [status, _credits, o0, o1] = params else { return Err(HciError::Short) };
            Some(Answer::Status { opcode: u16::from_le_bytes([*o0, *o1]), status: *status })
        }
        _ => None,
    })
}

/// The controller's identity from Read Local Version (the return parameters).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Version {
    pub hci_version: u8,
    pub hci_revision: u16,
    pub lmp_version: u8,
    pub manufacturer: u16,
    pub lmp_subversion: u16,
}

pub fn parse_version(ret: &[u8]) -> Result<Version, HciError> {
    let [hv, r0, r1, lv, m0, m1, s0, s1] = ret else { return Err(HciError::Short) };
    Ok(Version {
        hci_version: *hv,
        hci_revision: u16::from_le_bytes([*r0, *r1]),
        lmp_version: *lv,
        manufacturer: u16::from_le_bytes([*m0, *m1]),
        lmp_subversion: u16::from_le_bytes([*s0, *s1]),
    })
}

/// Advertising parameters for a connectable undirected advertiser on all three channels (the common case).
pub fn adv_params(interval_min: u16, interval_max: u16, connectable: bool) -> [u8; 15] {
    let mut p = [0u8; 15];
    p[0..2].copy_from_slice(&interval_min.to_le_bytes());
    p[2..4].copy_from_slice(&interval_max.to_le_bytes());
    p[4] = if connectable { 0x00 } else { 0x03 }; // ADV_IND, or ADV_NONCONN_IND
    p[5] = 0x00; // own address: public
    p[13] = 0x07; // all three advertising channels
    p
}

/// Advertising or scan-response data: a length byte and 31 bytes, zero padded. `None` when it is over 31 bytes.
pub fn adv_data(data: &[u8]) -> Option<[u8; 32]> {
    if data.len() > 31 {
        return None;
    }
    let mut p = [0u8; 32];
    p[0] = data.len() as u8;
    p[1..=data.len()].copy_from_slice(data);
    Some(p)
}

/// The bring-up sequence: reset, read the version, set the event masks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Reset,
    ReadVersion,
    EventMask,
    LeEventMask,
    Ready,
    Failed(BringupError),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BringupError {
    /// The controller refused a command (the status byte).
    Refused {
        opcode: u16,
        status: u8,
    },
    /// An answer that is not a Command Complete for the command in flight.
    Unexpected,
    BadVersion,
}

/// The classic event mask the host wants: the default (0x00001FFFFFFFFFFF) with the LE meta event bit (61) on.
pub const EVENT_MASK: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x1F, 0x00, 0x20];
/// The LE event mask: connection complete, advertising report, connection update, read remote features (bits 0..=3).
pub const LE_EVENT_MASK: [u8; 8] = [0x0F, 0, 0, 0, 0, 0, 0, 0];

/// The host side of bring-up: `command` says what to send, `on_answer` takes the controller's reply. A timeout is the
/// caller's (it knows the clock); it abandons the session.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bringup {
    step: Step,
    version: Option<Version>,
}

impl Bringup {
    pub const fn new() -> Self {
        Bringup { step: Step::Reset, version: None }
    }

    /// The command to send now, as (opcode, parameters), or None when finished or failed.
    pub fn command(&self) -> Option<(u16, &'static [u8])> {
        match self.step {
            Step::Reset => Some((opcode::RESET, &[])),
            Step::ReadVersion => Some((opcode::READ_LOCAL_VERSION, &[])),
            Step::EventMask => Some((opcode::SET_EVENT_MASK, &EVENT_MASK)),
            Step::LeEventMask => Some((opcode::LE_SET_EVENT_MASK, &LE_EVENT_MASK)),
            Step::Ready | Step::Failed(_) => None,
        }
    }

    /// Feeds the controller's answer to the command in flight.
    pub fn on_answer(&mut self, a: &Answer<'_>) {
        let Some((want, _)) = self.command() else { return };
        let Answer::Complete { opcode, status, ret } = *a else {
            self.step = Step::Failed(BringupError::Unexpected);
            return;
        };
        if opcode != want {
            self.step = Step::Failed(BringupError::Unexpected);
        } else if status != 0 {
            self.step = Step::Failed(BringupError::Refused { opcode, status });
        } else {
            self.step = match self.step {
                Step::Reset => Step::ReadVersion,
                Step::ReadVersion => match parse_version(ret) {
                    Ok(v) => {
                        self.version = Some(v);
                        Step::EventMask
                    }
                    Err(_) => Step::Failed(BringupError::BadVersion),
                },
                Step::EventMask => Step::LeEventMask,
                _ => Step::Ready,
            };
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }
    pub fn ready(&self) -> bool {
        self.step == Step::Ready
    }
    /// The controller's version, once read.
    pub fn version(&self) -> Option<Version> {
        self.version
    }
}

impl Default for Bringup {
    fn default() -> Self {
        Bringup::new()
    }
}

#[cfg(test)]
mod tests;
