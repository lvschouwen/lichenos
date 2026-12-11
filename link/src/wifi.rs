//! Wi-Fi channel bodies (channel 4, #770): the host asks the device's station to join or leave a network, the device
//! reports where its station stands. The first payload byte is the kind; fields follow in little endian, no padding, and
//! a body must be consumed exactly (trailing bytes are a refusal).
//!
//! | kind | name       | direction      | layout after the kind byte                                                    |
//! |------|------------|----------------|-------------------------------------------------------------------------------|
//! | 1    | JOIN       | host to device | ssid_len u8 (1..=32), ssid, psk_len u8 (0 open, 8..=63 passphrase, 64 hex), psk |
//! | 2    | LEAVE      | host to device | nothing                                                                       |
//! | 3    | STATUS_REQ | host to device | nothing                                                                       |
//! | 0x81 | STATUS     | device to host | state u8, reason u8, channel u8, rssi i8, mac 6 B, joins u16, fails u16      |
//!
//! JOIN is the host's wanted state, not a one-shot: the host sends it (or LEAVE) at every link-up, and the device treats
//! a JOIN for the network it already has as a no-op. The device sends STATUS on every change and on STATUS_REQ.
//!
//! JOIN carries the network's secret. Nothing here formats it: [`Creds`]' `Debug` names the lengths only, so a log line
//! built from a request can never show the SSID or the passphrase (bench logs are quoted in public issues).

/// JOIN, LEAVE and STATUS_REQ (host to device), STATUS (device to host).
pub const W_JOIN: u8 = 1;
pub const W_LEAVE: u8 = 2;
pub const W_STATUS_REQ: u8 = 3;
pub const W_STATUS: u8 = 0x81;
pub const SSID_MAX: usize = 32;
/// WPA2 passphrase bounds (IEEE 802.11i): 8..=63 printable characters, or exactly 64 hex digits (the raw PSK).
pub const PSK_MIN: usize = 8;
pub const PSK_MAX: usize = 64;
/// The longest Wi-Fi body (a JOIN with the longest SSID and PSK).
pub const BODY_MAX: usize = 3 + SSID_MAX + PSK_MAX;
/// A STATUS body's length.
pub const STATUS_LEN: usize = 15;

/// A network to join. Compared whole (a JOIN for the same network is a no-op); never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Creds {
    ssid: [u8; SSID_MAX],
    ssid_len: u8,
    psk: [u8; PSK_MAX],
    psk_len: u8,
}

impl core::fmt::Debug for Creds {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Creds {{ ssid: {} B, psk: {} B }}", self.ssid_len, self.psk_len)
    }
}

impl Creds {
    /// `None` when the SSID is empty or too long, or the passphrase is neither empty (open), 8..=63 bytes, nor 64 hex
    /// digits.
    pub fn new(ssid: &[u8], psk: &[u8]) -> Option<Creds> {
        if ssid.is_empty() || ssid.len() > SSID_MAX || !psk_ok(psk) {
            return None;
        }
        let mut c =
            Creds { ssid: [0; SSID_MAX], ssid_len: ssid.len() as u8, psk: [0; PSK_MAX], psk_len: psk.len() as u8 };
        c.ssid.get_mut(..ssid.len())?.copy_from_slice(ssid);
        c.psk.get_mut(..psk.len())?.copy_from_slice(psk);
        Some(c)
    }

    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.ssid_len)).unwrap_or(&[])
    }

    /// Empty for an open network.
    pub fn psk(&self) -> &[u8] {
        self.psk.get(..usize::from(self.psk_len)).unwrap_or(&[])
    }
}

fn psk_ok(p: &[u8]) -> bool {
    match p.len() {
        0 => true,
        PSK_MAX => p.iter().all(u8::is_ascii_hexdigit),
        n => (PSK_MIN..PSK_MAX).contains(&n),
    }
}

/// What the host asks.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Request {
    Join(Creds),
    Leave,
    StatusReq,
}

/// Where the device's station stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum StaState {
    /// Not started, or left: the radio does not transmit.
    Off = 0,
    /// Started, associating and authenticating.
    Joining = 1,
    /// Associated and authenticated: data frames can flow.
    Up = 2,
    /// A join failed or the link was lost; the next attempt is scheduled.
    Retry = 3,
    /// The radio could not be brought up (init failed); nothing is tried until the next JOIN.
    Fault = 4,
}

impl StaState {
    pub const fn from_u8(n: u8) -> Option<StaState> {
        match n {
            0 => Some(StaState::Off),
            1 => Some(StaState::Joining),
            2 => Some(StaState::Up),
            3 => Some(StaState::Retry),
            4 => Some(StaState::Fault),
            _ => None,
        }
    }
}

/// The device's report. `reason` is the last 802.11 disconnect reason the driver gave (0: none; 1..=255 as the IDF's
/// `wifi_err_reason_t`, values above 255 saturate), `channel` 0 and `rssi` 0 unless up. `mac` is the station's own
/// address (the host's network stack needs it); it is never printed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    pub state: StaState,
    pub reason: u8,
    pub channel: u8,
    pub rssi: i8,
    pub mac: [u8; 6],
    /// Successful joins and failed attempts since the device booted (saturating).
    pub joins: u16,
    pub fails: u16,
}

impl Status {
    pub const OFF: Status =
        Status { state: StaState::Off, reason: 0, channel: 0, rssi: 0, mac: [0; 6], joins: 0, fails: 0 };

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let [j0, j1] = self.joins.to_le_bytes();
        let [f0, f1] = self.fails.to_le_bytes();
        let [m0, m1, m2, m3, m4, m5] = self.mac;
        let [rssi] = self.rssi.to_le_bytes();
        let b = [W_STATUS, self.state as u8, self.reason, self.channel, rssi, m0, m1, m2, m3, m4, m5, j0, j1, f0, f1];
        out.get_mut(..STATUS_LEN)?.copy_from_slice(&b);
        Some(STATUS_LEN)
    }

    /// A STATUS body (kind byte included); `None` for anything else.
    pub fn decode(body: &[u8]) -> Option<Status> {
        let b: &[u8; STATUS_LEN] = body.try_into().ok()?;
        let [k, st, reason, channel, rssi, m0, m1, m2, m3, m4, m5, j0, j1, f0, f1] = *b;
        if k != W_STATUS {
            return None;
        }
        Some(Status {
            state: StaState::from_u8(st)?,
            reason,
            channel,
            rssi: i8::from_le_bytes([rssi]),
            mac: [m0, m1, m2, m3, m4, m5],
            joins: u16::from_le_bytes([j0, j1]),
            fails: u16::from_le_bytes([f0, f1]),
        })
    }
}

impl Request {
    /// Encodes into `out`; `None` if `out` is too small.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        match self {
            Request::Leave => put(out, 0, &[W_LEAVE]),
            Request::StatusReq => put(out, 0, &[W_STATUS_REQ]),
            Request::Join(c) => {
                let n = put(out, 0, &[W_JOIN, c.ssid_len])?;
                let n = put(out, n, c.ssid())?;
                let n = put(out, n, &[c.psk_len])?;
                put(out, n, c.psk())
            }
        }
    }

    /// A host request body; `None` for an unknown kind, a bad length or invalid credentials.
    pub fn decode(body: &[u8]) -> Option<Request> {
        let (&kind, rest) = body.split_first()?;
        match kind {
            W_LEAVE if rest.is_empty() => Some(Request::Leave),
            W_STATUS_REQ if rest.is_empty() => Some(Request::StatusReq),
            W_JOIN => {
                let (&sl, rest) = rest.split_first()?;
                let (ssid, rest) = rest.split_at_checked(usize::from(sl))?;
                let (&pl, psk) = rest.split_first()?;
                if psk.len() != usize::from(pl) {
                    return None;
                }
                Creds::new(ssid, psk).map(Request::Join)
            }
            _ => None,
        }
    }
}

/// `s` into `out` at `at`; the new end.
fn put(out: &mut [u8], at: usize, s: &[u8]) -> Option<usize> {
    let end = at.checked_add(s.len())?;
    out.get_mut(at..end)?.copy_from_slice(s);
    Some(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    fn creds() -> Creds {
        Creds::new(b"labnet", b"correct horse").unwrap()
    }

    #[test]
    fn a_join_round_trips_and_its_layout_is_pinned() {
        let mut b = [0u8; BODY_MAX];
        let n = Request::Join(creds()).encode(&mut b).unwrap();
        assert_eq!(&b[..n], b"\x01\x06labnet\x0dcorrect horse");
        assert_eq!(Request::decode(&b[..n]), Some(Request::Join(creds())));
    }

    #[test]
    fn leave_and_status_req_are_one_byte_each() {
        let mut b = [0u8; 4];
        assert_eq!(Request::Leave.encode(&mut b), Some(1));
        assert_eq!(b[0], W_LEAVE);
        assert_eq!(Request::decode(&[W_LEAVE]), Some(Request::Leave));
        assert_eq!(Request::decode(&[W_STATUS_REQ]), Some(Request::StatusReq));
        assert_eq!(Request::decode(&[W_LEAVE, 0]), None, "trailing bytes are refused");
    }

    #[test]
    fn bad_bodies_are_refused() {
        assert_eq!(Request::decode(&[]), None);
        assert_eq!(Request::decode(&[9]), None);
        assert_eq!(Request::decode(&[W_STATUS]), None, "a device kind from the host");
        // ssid length past the body, psk length that does not match, empty ssid
        assert_eq!(Request::decode(b"\x01\x09lab\x00"), None);
        assert_eq!(Request::decode(b"\x01\x03lab\x09short"), None);
        assert_eq!(Request::decode(b"\x01\x00\x00"), None);
    }

    #[test]
    fn passphrase_bounds_follow_802_11i() {
        assert!(Creds::new(b"n", b"").is_some(), "open");
        assert!(Creds::new(b"n", b"1234567").is_none(), "7 is short");
        assert!(Creds::new(b"n", b"12345678").is_some());
        assert!(Creds::new(b"n", &[b'a'; 63]).is_some());
        assert!(Creds::new(b"n", &[b'a'; 64]).is_some(), "64 hex digits");
        assert!(Creds::new(b"n", &[b'z'; 64]).is_none(), "64 that are not hex");
        assert!(Creds::new(b"n", &[b'a'; 65]).is_none());
        assert!(Creds::new(&[b's'; 33], b"").is_none());
        assert!(Creds::new(&[b's'; 32], b"").is_some());
    }

    #[test]
    fn debug_never_shows_the_ssid_or_the_passphrase() {
        let s = format!("{:?}", Request::Join(creds()));
        assert!(!s.contains("labnet") && !s.contains("horse"), "{s}");
        assert!(s.contains("6 B") && s.contains("13 B"), "{s}");
    }

    #[test]
    fn status_round_trips_and_its_layout_is_pinned() {
        let s = Status {
            state: StaState::Up,
            reason: 15,
            channel: 6,
            rssi: -55,
            mac: [1, 2, 3, 4, 5, 6],
            joins: 0x0102,
            fails: 3,
        };
        let mut b = [0u8; STATUS_LEN];
        assert_eq!(s.encode(&mut b), Some(STATUS_LEN));
        assert_eq!(b, [0x81, 2, 15, 6, 0xC9, 1, 2, 3, 4, 5, 6, 2, 1, 3, 0]);
        assert_eq!(Status::decode(&b), Some(s));
        assert_eq!(Status::decode(&b[..14]), None);
        b[1] = 9;
        assert_eq!(Status::decode(&b), None, "unknown state");
    }
}
