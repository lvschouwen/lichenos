//! The Wi-Fi page of Settings (#863): the scan list, joining with a typed password, the station's state and addresses,
//! disconnecting and forgetting. The model here is pure: it talks to the real services through `WifiPort` (the system
//! service's Wi-Fi ops, the net service's addresses and the app secret service), and the host tests drive it with a
//! scripted port. The screen over it is `wifiscreen`.
//!
//! Credentials: the passphrase is typed into a buffer that is wiped as soon as the join is sent (or abandoned); the kernel
//! keeps what it needs for the session (`WIFI_JOIN`), and the secret service keeps the remembered network when it is there
//! (it is session-only today, #772, and not served yet on the badge: `keep` then answers `false` and the page says so).
//! Nothing here prints or logs an SSID or a password.
use core::fmt::Write;
use core::net::{Ipv4Addr, Ipv6Addr};
use lichen_home::home::Line;
use lichen_sdk::abi::err;
use lichen_sdk::abi::svc::system::wifi_creds_ok;
use lichen_sdk::abi::wipe;
use lichen_sdk::system::{
    ScanState, WifiAuth, WifiFail, WifiNetwork, WifiSta, WifiStatus, WIFI_PSK_MAX, WIFI_PSK_MIN, WIFI_SSID_MAX,
};
use lichen_sdk::Error;

/// Networks the page lists (the C6 keeps the strongest 36).
pub const NETS_MAX: usize = 36;
/// A scan that has not finished after this long is reported, not waited for for ever (R5).
pub const SCAN_TIMEOUT_MS: u32 = 20_000;
/// The state is read this often while the page is open.
pub const POLL_MS: u32 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortError {
    /// No service, no Wi-Fi in this build, or no link to the radio.
    Unavailable,
    /// The service is busy (a scan is still being asked).
    Busy,
    /// The service refused the values.
    Invalid,
    /// This app may not do it.
    Denied,
    Failed,
}

impl From<Error> for PortError {
    fn from(e: Error) -> Self {
        match e.0 {
            err::ENOTSUP | err::ENODEV | err::ENOSYS | err::EPIPE => PortError::Unavailable,
            err::EBUSY | err::EAGAIN => PortError::Busy,
            err::EINVAL => PortError::Invalid,
            err::EPERM => PortError::Denied,
            _ => PortError::Failed,
        }
    }
}

/// The addresses the interface holds (IPv4 with its prefix, the IPv6 global address or else the link-local one).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Addresses {
    pub v4: Option<(Ipv4Addr, u8)>,
    pub v6: Option<Ipv6Addr>,
}

/// A remembered network, as the secret service holds it: SSID and passphrase. Wiped on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    ssid: [u8; WIFI_SSID_MAX],
    ssid_len: u8,
    psk: [u8; WIFI_PSK_MAX],
    psk_len: u8,
}

impl core::fmt::Debug for Saved {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Saved {{ ssid: {} B, psk: {} B }}", self.ssid_len, self.psk_len)
    }
}

impl Drop for Saved {
    fn drop(&mut self) {
        wipe(&mut self.ssid);
        wipe(&mut self.psk);
    }
}

impl Saved {
    pub fn new(ssid: &[u8], psk: &[u8]) -> Option<Saved> {
        if !wifi_creds_ok(ssid, psk) {
            return None;
        }
        let mut s = Saved {
            ssid: [0; WIFI_SSID_MAX],
            ssid_len: ssid.len() as u8,
            psk: [0; WIFI_PSK_MAX],
            psk_len: psk.len() as u8,
        };
        s.ssid.get_mut(..ssid.len())?.copy_from_slice(ssid);
        s.psk.get_mut(..psk.len())?.copy_from_slice(psk);
        Some(s)
    }
    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.ssid_len)).unwrap_or(&[])
    }
    pub fn psk(&self) -> &[u8] {
        self.psk.get(..usize::from(self.psk_len)).unwrap_or(&[])
    }
    /// The secret service's record: ssid length, ssid, passphrase.
    pub fn to_record(&self, out: &mut [u8; 1 + WIFI_SSID_MAX + WIFI_PSK_MAX]) -> usize {
        out[0] = self.ssid_len;
        let n = usize::from(self.ssid_len);
        let m = usize::from(self.psk_len);
        out[1..1 + n].copy_from_slice(self.ssid());
        out[1 + n..1 + n + m].copy_from_slice(self.psk());
        1 + n + m
    }
    pub fn from_record(rec: &[u8]) -> Option<Saved> {
        let (&n, rest) = rec.split_first()?;
        let (ssid, psk) = rest.split_at_checked(usize::from(n))?;
        Saved::new(ssid, psk)
    }
}

/// What the page needs from the badge.
pub trait WifiPort {
    fn scan(&mut self) -> Result<(), PortError>;
    fn status(&mut self) -> Result<WifiStatus, PortError>;
    fn network(&mut self, index: u8) -> Result<Option<WifiNetwork>, PortError>;
    fn join(&mut self, ssid: &[u8], psk: &[u8]) -> Result<(), PortError>;
    fn leave(&mut self) -> Result<(), PortError>;
    /// The interface's addresses; empty when the net service is not there.
    fn addresses(&mut self) -> Addresses;
    /// The remembered network, if the secret service holds one.
    fn recall(&mut self) -> Option<Saved>;
    /// Remember the network; false when it could not be kept (no secret service).
    fn keep(&mut self, saved: &Saved) -> bool;
    fn forget(&mut self);
}

/// One scanned network: name, signal, protection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Net {
    ssid: [u8; WIFI_SSID_MAX],
    len: u8,
    pub rssi: i8,
    pub auth: WifiAuth,
}

impl Net {
    const NONE: Net = Net { ssid: [0; WIFI_SSID_MAX], len: 0, rssi: 0, auth: WifiAuth::Open };
    fn of(n: &WifiNetwork) -> Net {
        let mut s = Net { ssid: [0; WIFI_SSID_MAX], len: n.ssid().len() as u8, rssi: n.rssi, auth: n.auth };
        for (d, b) in s.ssid.iter_mut().zip(n.ssid()) {
            *d = *b;
        }
        s
    }
    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.len)).unwrap_or(&[])
    }
    pub fn secured(&self) -> bool {
        self.auth != WifiAuth::Open
    }
}

/// Printable ASCII only: the 10x20 font has no more, so any other byte is shown as `?` (R2: the name is never dropped).
pub fn ssid_text(ssid: &[u8]) -> Line {
    let mut l = Line::new();
    for &b in ssid {
        let _ = l.write_char(if (0x20..0x7f).contains(&b) { b as char } else { '?' });
    }
    l
}

pub fn auth_name(a: WifiAuth) -> &'static str {
    match a {
        WifiAuth::Open => "Open",
        WifiAuth::Wep => "WEP",
        WifiAuth::Wpa => "WPA",
        WifiAuth::Wpa2 => "WPA2",
        WifiAuth::Wpa3 => "WPA3",
        WifiAuth::Wpa2Wpa3 => "WPA2/3",
        WifiAuth::Enterprise => "Login",
        WifiAuth::Other => "Secured",
    }
}

pub fn signal_word(rssi: i8) -> &'static str {
    match rssi {
        i8::MIN..=-71 => "weak",
        -70..=-56 => "good",
        _ => "strong",
    }
}

/// A row's value (R3): protection and signal in words (R4).
pub fn net_value(n: &Net) -> Line {
    let mut l = Line::new();
    let _ = write!(l, "{}, {}", auth_name(n.auth), signal_word(n.rssi));
    l
}

/// The page's rows, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Scan,
    Disconnect,
    Reconnect,
    Forget,
    Net(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    List,
    /// Typing the password of `Wifi::target`.
    Entry,
}

/// What the keys of the entry page are (the list page uses the UI library's keys).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum In {
    Char(char),
    Backspace,
    Enter,
    Back,
    Up,
    Down,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scanning {
    No,
    Since(u32),
}

pub struct Wifi<P: WifiPort> {
    port: P,
    mode: Mode,
    status: Option<WifiStatus>,
    nets: [Net; NETS_MAX],
    n_nets: usize,
    scanning: Scanning,
    addrs: Addresses,
    saved: Option<Saved>,
    /// The network joined in this app run when nothing is remembered: its name only.
    joined: Option<Net>,
    target: Net,
    pass: [u8; WIFI_PSK_MAX],
    pass_len: usize,
    reveal: bool,
    notice: Line,
    last_poll: u32,
}

impl<P: WifiPort> Wifi<P> {
    /// Opens the page: reads the state and asks for a scan when the radio is there and nothing is joining.
    pub fn new(port: P, now: u32) -> Self {
        let mut w = Wifi {
            port,
            mode: Mode::List,
            status: None,
            nets: [Net::NONE; NETS_MAX],
            n_nets: 0,
            scanning: Scanning::No,
            addrs: Addresses::default(),
            saved: None,
            joined: None,
            target: Net::NONE,
            pass: [0; WIFI_PSK_MAX],
            pass_len: 0,
            reveal: false,
            notice: Line::new(),
            last_poll: now,
        };
        w.saved = w.port.recall();
        w.refresh();
        w.load_nets();
        if w.status.is_some_and(|s| s.sta != WifiSta::Joining) {
            w.start_scan(now);
        }
        w
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }
    pub fn status(&self) -> Option<WifiStatus> {
        self.status
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }
    pub fn nets(&self) -> &[Net] {
        &self.nets[..self.n_nets]
    }
    pub fn target(&self) -> &Net {
        &self.target
    }
    pub fn reveal(&self) -> bool {
        self.reveal
    }
    pub fn toggle_reveal(&mut self) {
        self.reveal = !self.reveal;
    }
    pub fn port(&mut self) -> &mut P {
        &mut self.port
    }
    pub fn addresses(&self) -> Addresses {
        self.addrs
    }
    pub fn scanning(&self) -> bool {
        self.scanning != Scanning::No
    }
    /// Whether a network is remembered (the secret service holds it).
    pub fn remembered(&self) -> bool {
        self.saved.is_some()
    }
    pub fn clear_notice(&mut self) {
        self.notice = Line::new();
    }

    /// The password as typed, for the screen to mask or show; never copied elsewhere.
    pub fn typed(&self) -> &[u8] {
        self.pass.get(..self.pass_len).unwrap_or(&[])
    }

    /// The network's name for the status line: the remembered one, else the one joined in this run.
    pub fn name(&self) -> Option<Line> {
        let s = self.saved.as_ref().map(|s| ssid_text(s.ssid()));
        s.or_else(|| self.joined.as_ref().map(|n| ssid_text(n.ssid())))
    }

    fn say(&mut self, text: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(text);
    }

    fn refresh(&mut self) {
        self.status = self.port.status().ok();
        if self.status.is_some_and(|s| s.sta == WifiSta::Up) {
            self.addrs = self.port.addresses();
        } else {
            self.addrs = Addresses::default();
        }
    }

    /// Whether the kernel holds a network to join (the page's Disconnect, Reconnect and Forget rows hang on it).
    fn wanted(&self) -> bool {
        self.status.is_some_and(|s| s.wanted)
    }

    /// Which action rows are shown (Disconnect or Reconnect, Forget): when it changes, the rows under a remembered focus
    /// are other rows, so the screen moves the focus to the first.
    pub fn shape(&self) -> (bool, bool) {
        (self.wanted(), self.saved.is_some())
    }

    pub fn rows(&self) -> usize {
        self.row_list().0
    }

    /// The row at `i`, in the order Scan, [Disconnect | Reconnect], [Forget], networks.
    pub fn row(&self, i: usize) -> Option<Row> {
        let (n, acts, k) = self.row_list();
        if i >= n {
            return None;
        }
        if i < k {
            return acts.get(i).copied().flatten();
        }
        Some(Row::Net(i - k))
    }

    fn row_list(&self) -> (usize, [Option<Row>; 3], usize) {
        let mut acts = [Some(Row::Scan), None, None];
        let mut k = 1;
        if self.wanted() {
            acts[k] = Some(Row::Disconnect);
            k += 1;
        } else if self.saved.is_some() {
            acts[k] = Some(Row::Reconnect);
            k += 1;
        }
        if self.wanted() || self.saved.is_some() {
            acts[k] = Some(Row::Forget);
            k += 1;
        }
        (k + self.n_nets, acts, k)
    }

    fn start_scan(&mut self, now: u32) {
        match self.port.scan() {
            Ok(()) => {
                self.scanning = Scanning::Since(now);
                self.n_nets = 0;
                self.clear_notice();
            }
            Err(PortError::Busy) => self.say("A scan is still being asked. Try again in a moment."),
            Err(PortError::Unavailable) => self.say("The Wi-Fi radio is not ready. Try again in a moment."),
            Err(_) => self.say("Could not start a scan."),
        }
    }

    /// Reads the scan list the radio holds, strongest first and one row per name (a name heard from several access
    /// points once, its strongest; a hidden network, which has no name to join by, is left out).
    fn load_nets(&mut self) {
        self.n_nets = 0;
        let count = self.status.filter(|s| s.scan == ScanState::Done).map_or(0, |s| s.scan_count);
        for i in 0..count {
            let Ok(Some(n)) = self.port.network(i) else { break };
            if n.ssid().is_empty() {
                continue;
            }
            self.insert(Net::of(&n));
        }
    }

    fn insert(&mut self, n: Net) {
        if let Some(at) = self.nets[..self.n_nets].iter().position(|e| e.ssid() == n.ssid()) {
            if n.rssi > self.nets[at].rssi {
                self.nets[at] = n;
                self.sort();
            }
            return;
        }
        if self.n_nets < NETS_MAX {
            self.nets[self.n_nets] = n;
            self.n_nets += 1;
            self.sort();
        }
    }

    /// Strongest first. An insertion sort: at most 36 rows, and the generic sort costs 2 KB of a core app's text.
    fn sort(&mut self) {
        for i in 1..self.n_nets {
            let mut j = i;
            while j > 0 && self.nets[j - 1].rssi < self.nets[j].rssi {
                self.nets.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    /// Time passes: read the state, take a finished scan, end a scan that never answers.
    pub fn poll(&mut self, now: u32) {
        if now.wrapping_sub(self.last_poll) < POLL_MS {
            return;
        }
        self.last_poll = now;
        self.refresh();
        let Scanning::Since(at) = self.scanning else { return };
        match self.status.map(|s| s.scan) {
            Some(ScanState::Done) => {
                self.scanning = Scanning::No;
                self.load_nets();
                if self.n_nets == 0 {
                    self.say("No networks heard. Move closer and scan again.");
                }
            }
            Some(ScanState::Busy) => {
                self.scanning = Scanning::No;
                self.say("Cannot scan while joining. Try again in a moment.");
            }
            Some(ScanState::Fault) => {
                self.scanning = Scanning::No;
                self.say("The radio could not scan. Try again.");
            }
            _ if now.wrapping_sub(at) > SCAN_TIMEOUT_MS => {
                self.scanning = Scanning::No;
                self.say("The scan did not finish. Choose Scan to try again.");
            }
            _ => {}
        }
    }

    /// Enter on row `i` of the list page.
    pub fn activate(&mut self, i: usize, now: u32) {
        match self.row(i) {
            Some(Row::Scan) => self.start_scan(now),
            Some(Row::Disconnect) => self.disconnect(),
            Some(Row::Reconnect) => self.reconnect(),
            Some(Row::Forget) => self.forget(),
            Some(Row::Net(k)) => self.choose(k),
            None => {}
        }
    }

    fn choose(&mut self, k: usize) {
        let Some(&n) = self.nets().get(k) else { return };
        match n.auth {
            WifiAuth::Enterprise => self.say("This network needs a login this badge cannot do yet."),
            WifiAuth::Open => self.join(n, &[]),
            _ => {
                self.target = n;
                self.mode = Mode::Entry;
                self.clear_notice();
            }
        }
    }

    /// Sends the join. A refusal is told in words; on success the page keeps the network's name, remembers it when it
    /// can, and the state line takes over from there.
    fn join(&mut self, n: Net, psk: &[u8]) {
        match self.port.join(n.ssid(), psk) {
            Ok(()) => {
                self.joined = Some(n);
                let kept = Saved::new(n.ssid(), psk).is_some_and(|s| {
                    let kept = self.port.keep(&s);
                    if kept {
                        self.saved = Some(s);
                    }
                    kept
                });
                self.say(if kept {
                    "Joining the network."
                } else {
                    "Joining. This network is not remembered after a restart."
                });
                self.refresh();
            }
            Err(PortError::Invalid) => self.say("The name or password is not valid."),
            Err(PortError::Denied) => self.say("Settings may not change the network."),
            Err(PortError::Unavailable) => self.say("The Wi-Fi radio is not ready. Try again in a moment."),
            Err(_) => self.say("Could not join. Try again."),
        }
    }

    fn disconnect(&mut self) {
        match self.port.leave() {
            Ok(()) => {
                self.say("Disconnected.");
                self.refresh();
            }
            Err(_) => self.say("Could not disconnect. Try again."),
        }
    }

    fn reconnect(&mut self) {
        let Some(s) = self.saved.clone() else { return };
        match self.port.join(s.ssid(), s.psk()) {
            Ok(()) => {
                self.say("Joining the network.");
                self.refresh();
            }
            Err(_) => self.say("Could not join. Try again."),
        }
    }

    fn forget(&mut self) {
        let left = self.port.leave();
        self.port.forget();
        self.saved = None;
        self.joined = None;
        self.say(if left.is_ok() {
            "Forgot the network."
        } else {
            "Forgot the network, but the radio did not answer."
        });
        self.refresh();
    }

    /// A key of the entry page. Typing goes into the password whatever is focused; Enter joins; Back clears what was
    /// typed first and only then leaves the page (R6).
    pub fn entry_key(&mut self, k: In) {
        match k {
            In::Char(c) => self.push(c),
            In::Backspace => {
                self.pass_len = self.pass_len.saturating_sub(1);
                if let Some(b) = self.pass.get_mut(self.pass_len) {
                    *b = 0;
                }
            }
            In::Enter => self.submit(),
            In::Back if self.pass_len > 0 => self.wipe_pass(),
            In::Back => {
                self.mode = Mode::List;
                self.clear_notice();
            }
            In::Up | In::Down => {}
        }
    }

    fn push(&mut self, c: char) {
        if !(' '..='~').contains(&c) {
            return;
        }
        if let Some(b) = self.pass.get_mut(self.pass_len) {
            *b = c as u8;
            self.pass_len += 1;
        }
    }

    fn wipe_pass(&mut self) {
        wipe(&mut self.pass);
        self.pass_len = 0;
    }

    fn submit(&mut self) {
        let psk = &self.pass[..self.pass_len];
        if !wifi_creds_ok(self.target.ssid(), psk) {
            let mut l = Line::new();
            let _ =
                write!(l, "The password needs {WIFI_PSK_MIN} to {} characters, or 64 hex digits.", WIFI_PSK_MAX - 1);
            self.notice = l;
            return;
        }
        let (n, pass, len) = (self.target, self.pass, self.pass_len);
        self.join(n, &pass[..len]);
        // `pass` above is a copy on this frame's stack: wiped here, the page's own buffer too
        let mut pass = pass;
        wipe(&mut pass);
        self.wipe_pass();
        self.mode = Mode::List;
    }
}

impl<P: WifiPort> Drop for Wifi<P> {
    fn drop(&mut self) {
        self.wipe_pass();
    }
}

/// The state line (R3, R5): what is true now, in plain words, ending in a final state or a retry that says so.
pub fn state_line(status: Option<WifiStatus>, name: Option<Line>) -> Line {
    let mut l = Line::new();
    let Some(s) = status else {
        let _ = l.write_str("Wi-Fi is not available right now.");
        return l;
    };
    let on = name.as_ref().map_or("the network", |n| n.as_str());
    let _ = match (s.sta, s.fail, s.halted) {
        (_, _, true) => l.write_str("The password was not accepted. Choose the network and type it again."),
        (WifiSta::Up, _, _) => write!(l, "Connected to {on}, signal {}", signal_word(s.rssi)),
        (WifiSta::Joining, _, _) => write!(l, "Connecting to {on}..."),
        (WifiSta::Retry, WifiFail::Auth, _) => l.write_str("The password was not accepted. Trying again."),
        (WifiSta::Retry, WifiFail::NoAp, _) => l.write_str("The network was not found. Trying again."),
        (WifiSta::Retry, WifiFail::Lost, _) => l.write_str("The connection was lost. Trying again."),
        (WifiSta::Retry, _, _) => l.write_str("Could not connect. Trying again."),
        (WifiSta::Fault, _, _) => l.write_str("The Wi-Fi radio did not start. Trying again."),
        (WifiSta::Off, _, _) if s.wanted => l.write_str("Waiting for the radio."),
        (WifiSta::Off, _, _) => l.write_str("Not connected."),
    };
    l
}

/// The address line: IPv4 and IPv6 when the station is up (R3: a wait says what it waits for).
pub fn address_line(up: bool, a: &Addresses) -> Line {
    let mut l = Line::new();
    if !up {
        return l;
    }
    let _ = match (a.v4, a.v6) {
        (None, None) => l.write_str("Waiting for an address..."),
        (Some((v4, p)), None) => write_v4(&mut l, v4, p),
        (None, Some(v6)) => write_v6(&mut l, "IPv6 ", v6),
        (Some((v4, p)), Some(v6)) => {
            write_v4(&mut l, v4, p).and_then(|()| l.write_str("   ")).and_then(|()| write_v6(&mut l, "IPv6 ", v6))
        }
    };
    l
}

/// `IPv4 a.b.c.d/p`, by hand: `core`'s Display for an address pads and checks widths, which is 0.6 KB of a core app.
fn write_v4(l: &mut Line, a: Ipv4Addr, prefix: u8) -> core::fmt::Result {
    l.write_str("IPv4 ")?;
    for (i, o) in a.octets().iter().enumerate() {
        if i > 0 {
            l.write_char('.')?;
        }
        write!(l, "{o}")?;
    }
    write!(l, "/{prefix}")
}

/// An IPv6 address with its longest run of zero groups as `::`. Written here because `core`'s Display for it is 1.5 KB of
/// a core app's 64 KiB text.
fn write_v6(l: &mut Line, head: &str, a: Ipv6Addr) -> core::fmt::Result {
    let g = a.segments();
    let (mut best, mut blen, mut i) = (0, 0, 0);
    while i < 8 {
        let mut j = i;
        while j < 8 && g[j] == 0 {
            j += 1;
        }
        if j - i > blen.max(1) {
            (best, blen) = (i, j - i);
        }
        i = j.max(i + 1);
    }
    l.write_str(head)?;
    let mut i = 0;
    while i < 8 {
        if blen > 0 && i == best {
            l.write_str("::")?;
            i += blen;
            continue;
        }
        if i > 0 && !(blen > 0 && i == best + blen) {
            l.write_char(':')?;
        }
        write!(l, "{:x}", g[i])?;
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
