//! Wi-Fi channel bodies (channel 4, #770): the host asks the device's station to join or leave a network, the device
//! reports where its station stands. The first payload byte is the kind; fields follow in little endian, no padding, and
//! a body must be consumed exactly (trailing bytes are a refusal).
//!
//! | kind | name       | direction      | layout after the kind byte                                                    |
//! |------|------------|----------------|-------------------------------------------------------------------------------|
//! | 1    | JOIN       | host to device | ssid_len u8 (1..=32), ssid, psk_len u8 (0 open, 8..=63 passphrase, 64 hex), psk |
//! | 2    | LEAVE      | host to device | nothing                                                                       |
//! | 3    | STATUS_REQ | host to device | nothing                                                                       |
//! | 4    | SCAN_REQ   | host to device | nothing                                                                       |
//! | 0x81 | STATUS     | device to host | state u8, reason u8, channel u8, rssi i8, mac 6 B, joins u16, fails u16      |
//! | 0x82 | SCAN_RESULT| device to host | status u8, page u8, pages u8, count u8, then count entries (see [`ScanPage`])  |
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
pub const W_SCAN_REQ: u8 = 4;
pub const W_STATUS: u8 = 0x81;
pub const W_SCAN_RESULT: u8 = 0x82;
pub const SSID_MAX: usize = 32;
/// WPA2 passphrase bounds (IEEE 802.11i): 8..=63 printable characters, or exactly 64 hex digits (the raw PSK).
pub const PSK_MIN: usize = 8;
pub const PSK_MAX: usize = 64;
/// The longest Wi-Fi body (a JOIN with the longest SSID and PSK).
pub const BODY_MAX: usize = 3 + SSID_MAX + PSK_MAX;
/// A STATUS body's length.
pub const STATUS_LEN: usize = 15;
/// The longest a join runs on the device, for all access points with the network's name together: its driver looks at every
/// channel first (about 1.5 s), then tries them one after the other. A LEAVE ends it at once, a JOIN for another network waits
/// for its end: until then an "up" can still be the old network's, and the host counts on this limit (#965, #770).
pub const JOIN_LIMIT_MS: u32 = 15_000;
/// The longest the device waits for its driver to confirm that it left a network.
pub const LEAVE_LIMIT_MS: u32 = 1_000;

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
    /// Scan for networks (#871): answered with SCAN_RESULT pages, or one page saying `Busy` while a join is in progress.
    ScanReq,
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
            Request::ScanReq => put(out, 0, &[W_SCAN_REQ]),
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
            W_SCAN_REQ if rest.is_empty() => Some(Request::ScanReq),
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

/// Entries a SCAN_RESULT page carries, and the longest entry (ssid length, ssid, bssid, channel, rssi, auth).
pub const SCAN_PAGE_ENTRIES: usize = 6;
pub const SCAN_ENTRY_MAX: usize = 1 + SSID_MAX + 6 + 3;
/// The longest SCAN_RESULT body.
pub const SCAN_PAGE_MAX: usize = 5 + SCAN_PAGE_ENTRIES * SCAN_ENTRY_MAX;
/// Most pages of one scan (the device keeps the strongest `SCAN_MAX_APS` networks).
pub const SCAN_MAX_PAGES: usize = 6;
pub const SCAN_MAX_APS: usize = SCAN_PAGE_ENTRIES * SCAN_MAX_PAGES;

/// How a network protects itself, as far as the station can tell from the beacon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Auth {
    Open = 0,
    Wep = 1,
    Wpa = 2,
    Wpa2 = 3,
    Wpa3 = 4,
    /// WPA2 and WPA3 both (transition mode).
    Wpa2Wpa3 = 5,
    /// 802.1X / enterprise: this station cannot join it.
    Enterprise = 6,
    Other = 7,
}

impl Auth {
    pub const fn from_u8(n: u8) -> Option<Auth> {
        match n {
            0 => Some(Auth::Open),
            1 => Some(Auth::Wep),
            2 => Some(Auth::Wpa),
            3 => Some(Auth::Wpa2),
            4 => Some(Auth::Wpa3),
            5 => Some(Auth::Wpa2Wpa3),
            6 => Some(Auth::Enterprise),
            7 => Some(Auth::Other),
            _ => None,
        }
    }
}

/// One network in a scan. The SSID is a neighbour's public beacon, but `Debug` shows its length only (bench logs are
/// quoted in public issues); the console word that lists a scan prints it on purpose, to the person at the bench.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ScanEntry {
    ssid: [u8; SSID_MAX],
    ssid_len: u8,
    pub bssid: [u8; 6],
    pub channel: u8,
    pub rssi: i8,
    pub auth: Auth,
}

impl core::fmt::Debug for ScanEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ScanEntry {{ ssid: {} B, ch {}, rssi {}, {:?} }}", self.ssid_len, self.channel, self.rssi, self.auth)
    }
}

impl ScanEntry {
    /// `None` for an SSID over 32 bytes (a hidden network has an empty one, which is allowed).
    pub fn new(ssid: &[u8], bssid: [u8; 6], channel: u8, rssi: i8, auth: Auth) -> Option<ScanEntry> {
        let mut e = ScanEntry { ssid: [0; SSID_MAX], ssid_len: ssid.len() as u8, bssid, channel, rssi, auth };
        e.ssid.get_mut(..ssid.len())?.copy_from_slice(ssid);
        Some(e)
    }

    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.ssid_len)).unwrap_or(&[])
    }

    fn encode(&self, out: &mut [u8], at: usize) -> Option<usize> {
        let n = put(out, at, &[self.ssid_len])?;
        let n = put(out, n, self.ssid())?;
        let n = put(out, n, &self.bssid)?;
        let [rssi] = self.rssi.to_le_bytes();
        put(out, n, &[self.channel, rssi, self.auth as u8])
    }

    fn decode(b: &[u8]) -> Option<(ScanEntry, &[u8])> {
        let (&sl, rest) = b.split_first()?;
        let (ssid, rest) = rest.split_at_checked(usize::from(sl))?;
        let (bssid, rest) = rest.split_first_chunk::<6>()?;
        let (&[channel, rssi, auth], rest) = rest.split_first_chunk::<3>()?;
        Some((ScanEntry::new(ssid, *bssid, channel, i8::from_le_bytes([rssi]), Auth::from_u8(auth)?)?, rest))
    }
}

/// How a scan went.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ScanStatus {
    /// Results follow (`pages` of them; possibly zero entries when nothing was heard).
    Done = 0,
    /// A join is in progress: the radio does not scan during one (#502). Ask again after the station reports.
    Busy = 1,
    /// The radio could not scan.
    Fault = 2,
}

/// One page of a scan's result. A scan with `pages` pages sends pages `0..pages` in order; `Busy` and `Fault` are a single
/// page with `pages` 0 and no entries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScanPage {
    pub status: ScanStatus,
    pub page: u8,
    pub pages: u8,
    count: u8,
    entries: [Option<ScanEntry>; SCAN_PAGE_ENTRIES],
}

impl ScanPage {
    /// A `Busy` or `Fault` answer.
    pub const fn refused(status: ScanStatus) -> ScanPage {
        ScanPage { status, page: 0, pages: 0, count: 0, entries: [None; SCAN_PAGE_ENTRIES] }
    }

    /// Page `page` of `pages` holding `entries` (at most [`SCAN_PAGE_ENTRIES`]).
    pub fn new(page: u8, pages: u8, entries: &[ScanEntry]) -> Option<ScanPage> {
        if entries.len() > SCAN_PAGE_ENTRIES || page >= pages || usize::from(pages) > SCAN_MAX_PAGES {
            return None;
        }
        let mut p = ScanPage {
            status: ScanStatus::Done,
            page,
            pages,
            count: entries.len() as u8,
            entries: [None; SCAN_PAGE_ENTRIES],
        };
        for (slot, e) in p.entries.iter_mut().zip(entries) {
            *slot = Some(*e);
        }
        Some(p)
    }

    pub fn entries(&self) -> impl Iterator<Item = &ScanEntry> {
        self.entries.iter().flatten()
    }

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut n = put(out, 0, &[W_SCAN_RESULT, self.status as u8, self.page, self.pages, self.count])?;
        for e in self.entries() {
            n = e.encode(out, n)?;
        }
        Some(n)
    }

    /// A SCAN_RESULT body (kind byte included), consumed exactly; `None` for anything else.
    pub fn decode(body: &[u8]) -> Option<ScanPage> {
        let (&[k, st, page, pages, count], mut rest) = body.split_first_chunk::<5>()?;
        let status = match st {
            0 => ScanStatus::Done,
            1 => ScanStatus::Busy,
            2 => ScanStatus::Fault,
            _ => return None,
        };
        if k != W_SCAN_RESULT || usize::from(count) > SCAN_PAGE_ENTRIES || usize::from(pages) > SCAN_MAX_PAGES {
            return None;
        }
        // a refusal is one empty page 0 of 0; a result has its page inside its pages
        if (status != ScanStatus::Done && (pages != 0 || page != 0 || count != 0))
            || (status == ScanStatus::Done && page >= pages)
        {
            return None;
        }
        let mut p = ScanPage { status, page, pages, count, entries: [None; SCAN_PAGE_ENTRIES] };
        for slot in p.entries.iter_mut().take(usize::from(count)) {
            let (e, r) = ScanEntry::decode(rest)?;
            *slot = Some(e);
            rest = r;
        }
        rest.is_empty().then_some(p)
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
    use proptest::prelude::*;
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

    fn ap(name: &[u8], ch: u8, rssi: i8, auth: Auth) -> ScanEntry {
        ScanEntry::new(name, [2, 0, 0, 0, 0, ch], ch, rssi, auth).unwrap()
    }

    #[test]
    fn scan_req_is_one_byte() {
        let mut b = [0u8; 2];
        assert_eq!(Request::ScanReq.encode(&mut b), Some(1));
        assert_eq!(b[0], W_SCAN_REQ);
        assert_eq!(Request::decode(&[W_SCAN_REQ]), Some(Request::ScanReq));
        assert_eq!(Request::decode(&[W_SCAN_REQ, 1]), None);
    }

    #[test]
    fn a_scan_page_round_trips_and_its_layout_is_pinned() {
        let es = [ap(b"lab", 6, -50, Auth::Wpa2), ap(b"", 11, -80, Auth::Open)];
        let p = ScanPage::new(1, 3, &es).unwrap();
        let mut b = [0u8; SCAN_PAGE_MAX];
        let n = p.encode(&mut b).unwrap();
        assert_eq!(
            &b[..n],
            &[0x82, 0, 1, 3, 2, 3, b'l', b'a', b'b', 2, 0, 0, 0, 0, 6, 6, 0xCE, 3, 0, 2, 0, 0, 0, 0, 11, 11, 0xB0, 0]
        );
        assert_eq!(ScanPage::decode(&b[..n]), Some(p));
        assert_eq!(p.entries().count(), 2);
        // exactly consumed: one byte short or long is refused
        assert_eq!(ScanPage::decode(&b[..n - 1]), None);
        let mut long = b;
        long[n] = 0;
        assert_eq!(ScanPage::decode(&long[..n + 1]), None);
    }

    #[test]
    fn a_full_page_fits_the_stated_maximum() {
        let es: [ScanEntry; SCAN_PAGE_ENTRIES] = core::array::from_fn(|i| ap(&[b'x'; 32], i as u8, -40, Auth::Wpa3));
        let p = ScanPage::new(0, 1, &es).unwrap();
        let mut b = [0u8; SCAN_PAGE_MAX];
        assert_eq!(p.encode(&mut b), Some(SCAN_PAGE_MAX));
        assert_eq!(ScanPage::decode(&b), Some(p));
        const { assert!(SCAN_PAGE_MAX < 300 && SCAN_MAX_APS == 36) };
    }

    #[test]
    fn busy_and_fault_are_single_empty_pages_and_bad_pages_are_refused() {
        for st in [ScanStatus::Busy, ScanStatus::Fault] {
            let p = ScanPage::refused(st);
            let mut b = [0u8; 8];
            let n = p.encode(&mut b).unwrap();
            assert_eq!(n, 5);
            assert_eq!(ScanPage::decode(&b[..n]), Some(p));
        }
        assert_eq!(ScanPage::decode(&[0x82, 1, 0, 1, 0]), None, "a refusal with pages");
        assert_eq!(ScanPage::decode(&[0x82, 0, 2, 2, 0]), None, "page past the pages");
        assert_eq!(ScanPage::decode(&[0x82, 0, 0, 7, 0]), None, "more pages than a scan has");
        assert_eq!(ScanPage::decode(&[0x82, 3, 0, 0, 0]), None, "unknown status");
        assert_eq!(ScanPage::decode(&[0x82, 0, 0, 1, 7]), None, "more entries than a page holds");
        assert_eq!(ScanPage::decode(&[0x81, 0, 0, 1, 0]), None, "a status body");
        // an entry with an SSID past the body, an SSID over 32 bytes, an unknown auth
        assert_eq!(ScanPage::decode(&[0x82, 0, 0, 1, 1, 9, b'a']), None);
        let mut big = std::vec![0x82, 0, 0, 1, 1, 33];
        big.extend_from_slice(&[b'a'; 33]);
        big.extend_from_slice(&[0; 9]);
        assert_eq!(ScanPage::decode(&big), None);
        assert_eq!(ScanPage::decode(&[0x82, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 1, 1, 0xF0, 9]), None);
        assert!(ScanPage::new(2, 2, &[]).is_none() && ScanPage::new(0, 7, &[]).is_none());
        assert!(ScanPage::new(0, 1, &[ap(b"a", 1, 0, Auth::Open); SCAN_PAGE_ENTRIES + 1]).is_none());
    }

    #[test]
    fn a_scan_entry_never_shows_its_ssid_in_debug() {
        let s = format!("{:?}", ap(b"neighbour", 1, -70, Auth::Wpa2));
        assert!(!s.contains("neighbour") && s.contains("9 B"), "{s}");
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

    /// Whatever a decoder takes, it took whole: encoded again it is the same bytes.
    fn canonical(bytes: &[u8]) -> Result<(), TestCaseError> {
        let mut b = [0u8; SCAN_PAGE_MAX];
        if let Some(r) = Request::decode(bytes) {
            if let Request::Join(c) = &r {
                prop_assert!((1..=SSID_MAX).contains(&c.ssid().len()) && c.psk().len() <= PSK_MAX);
            }
            let n = r.encode(&mut b).unwrap();
            prop_assert_eq!(&b[..n], bytes);
        }
        if let Some(s) = Status::decode(bytes) {
            let n = s.encode(&mut b).unwrap();
            prop_assert_eq!(&b[..n], bytes);
        }
        if let Some(p) = ScanPage::decode(bytes) {
            prop_assert!(p.entries().count() <= SCAN_PAGE_ENTRIES && usize::from(p.pages) <= SCAN_MAX_PAGES);
            let n = p.encode(&mut b).unwrap();
            prop_assert_eq!(&b[..n], bytes);
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn any_bytes_decode_whole_or_not_at_all(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
            canonical(&bytes)?;
        }

        #[test]
        fn a_join_with_any_lengths_is_taken_whole_or_not_at_all(
            sl in 0u8..40, pl in 0u8..70, psk in "[0-9a-f]{0,70}", cut in 0usize..4,
        ) {
            let mut v = std::vec![W_JOIN, sl];
            v.extend((0..sl).map(|i| b'a' + i % 26));
            v.push(pl);
            v.extend(psk.bytes().cycle().take(if psk.is_empty() { 0 } else { usize::from(pl) }));
            v.truncate(v.len() - cut.min(v.len()));
            let good = cut == 0 && (1..=32).contains(&sl) && (pl == 0 || (!psk.is_empty() && (8..=64).contains(&pl)));
            prop_assert_eq!(Request::decode(&v).is_some(), good);
            canonical(&v)?;
        }

        #[test]
        fn a_damaged_status_or_scan_page_decodes_whole_or_not_at_all(
            n in 0usize..=6, at in any::<proptest::sample::Index>(), to in any::<u8>(), tail in 0usize..3,
        ) {
            let found: std::vec::Vec<_> = (0..n).map(|i| ap(&b"network"[..i], 1, -70, Auth::Wpa2)).collect();
            let mut b = [0u8; SCAN_PAGE_MAX];
            let len = ScanPage::new(0, 1, &found).unwrap().encode(&mut b).unwrap();
            let mut st = [0u8; STATUS_LEN];
            Status::OFF.encode(&mut st).unwrap();
            for good in [&b[..len], &st[..]] {
                let mut v = good.to_vec();
                *at.get_mut(&mut v) = to;
                v.extend(std::iter::repeat_n(0, tail));
                canonical(&v)?;
            }
        }
    }
}
