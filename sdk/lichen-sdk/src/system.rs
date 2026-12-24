//! The system service (system, service 1): log, system info and health, settings and power. Privileged ops (power,
//! update, setting writes, secret reads) need capabilities the manifest asks for and the origin allows; the kernel
//! attests the caller's caps to the server, so the SDK does not (and cannot) check them here.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::system::{self, Reply, Request, KEY_MAX, LABEL_MAX, LOG_MAX, VALUE_MAX};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::system::{
    ClockState, Health, Level, LinkState, Net, PowerOp, Psk, Radio, RadioState, ScanState, SyncInfo, SyncOutcome,
    TimeInfo, TimeSource, UpdateOp, UpdateState, WifiAuth, WifiFail, WifiSta, WifiState, WifiStatus, NO_SLOT,
    WIFI_PSK_MAX, WIFI_PSK_MIN, WIFI_SSID_MAX,
};

/// One network of a scan (#863): an owned copy, since the reply buffer does not outlive the call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WifiNetwork {
    ssid: [u8; WIFI_SSID_MAX],
    len: u8,
    pub rssi: i8,
    pub channel: u8,
    pub auth: WifiAuth,
}

impl WifiNetwork {
    /// `None` for an SSID over 32 bytes. Apps build one only in tests and fakes; the service's answer is the real source.
    pub fn new(ssid: &[u8], rssi: i8, channel: u8, auth: WifiAuth) -> Option<WifiNetwork> {
        let mut n = WifiNetwork { ssid: [0; WIFI_SSID_MAX], len: ssid.len() as u8, rssi, channel, auth };
        n.ssid.get_mut(..ssid.len())?.copy_from_slice(ssid);
        Some(n)
    }
    /// The network name as heard: up to 32 bytes, not necessarily UTF-8, empty for a hidden network.
    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

/// One saved network (#863): its name and whether it is the one joined at link-up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SavedNetwork {
    ssid: [u8; WIFI_SSID_MAX],
    len: u8,
    pub active: bool,
}

impl core::fmt::Debug for SavedNetwork {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SavedNetwork {{ ssid: {} B, active: {} }}", self.len, self.active)
    }
}

impl SavedNetwork {
    pub fn new(ssid: &[u8], active: bool) -> Option<SavedNetwork> {
        let mut n = SavedNetwork { ssid: [0; WIFI_SSID_MAX], len: ssid.len() as u8, active };
        n.ssid.get_mut(..ssid.len())?.copy_from_slice(ssid);
        Some(n)
    }
    pub fn ssid(&self) -> &[u8] {
        self.ssid.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

impl core::fmt::Debug for WifiNetwork {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "WifiNetwork {{ ssid: {} B, ch {}, rssi {}, {:?} }}", self.len, self.channel, self.rssi, self.auth)
    }
}

/// The wall clock (#764). UTC is `None` while the clock is unknown: uptime is never offered in its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallTime {
    pub state: ClockState,
    pub source: TimeSource,
    /// Microseconds since the Unix epoch; only meaningful when `state` is not `Unknown`.
    pub(crate) utc_us: u64,
    /// How far off the reading may be, in µs (`u64::MAX` when unknown).
    pub uncertainty_us: u64,
}

impl WallTime {
    /// A reading from the wire form (for fakes in an app's own tests; the service's answer is the real source).
    pub fn from_info(i: TimeInfo) -> Self {
        Self::new(i)
    }
    fn new(i: TimeInfo) -> Self {
        WallTime { state: i.state, source: i.source, utc_us: i.utc_us, uncertainty_us: i.uncertainty_us }
    }
    /// UTC in µs since the Unix epoch, or None when the clock has never been set since boot.
    pub fn utc_us(&self) -> Option<u64> {
        (self.state != ClockState::Unknown).then_some(self.utc_us)
    }
    /// Whether security checks (TLS validity, one-time passwords) may lean on it: only an authenticated, fresh
    /// source. Anything weaker is for display and logs; certificate checks use the reading's uncertainty themselves.
    pub fn is_trusted(&self) -> bool {
        self.state == ClockState::Trusted
    }
}

/// The pocket lock as `System::lock_state` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockState {
    pub locked: bool,
    pub progress: u8,
}

/// What covers the screen, as `System::screen_state` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenState {
    pub locked: bool,
    pub progress: u8,
    /// The clock screensaver is on (#948).
    pub saver: bool,
}

/// What `System::log_read` found: the history's index of the first byte copied, the bytes written since boot, and how
/// many bytes were copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogChunk {
    pub at: u32,
    pub total: u32,
    pub len: usize,
}

/// A short label from the service (a build id, a firmware version), owned and cut to `LABEL_MAX` bytes.
#[derive(Clone, Copy, Debug)]
pub struct Label {
    buf: [u8; LABEL_MAX],
    len: u8,
}

impl Label {
    /// A label holding `s`, cut at a character boundary to `LABEL_MAX` bytes.
    pub fn new(s: &str) -> Self {
        let s = clip(s, LABEL_MAX);
        let mut buf = [0; LABEL_MAX];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        Label { buf, len: s.len() as u8 }
    }
    pub fn as_str(&self) -> &str {
        // copied whole from a `&str`, cut at a character boundary
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }
}

/// `SysInfo` with an owned build label.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub build: Label,
    pub abi: u32,
    pub uptime_us: u64,
    pub cpu_mhz: u16,
    pub psram_bytes: u32,
    pub flash_bytes: u32,
    /// The kernel slot booted: 0 = A, 1 = B, `NO_SLOT` without one.
    pub slot: u8,
}

/// The update state: what the Updater shows.
#[derive(Clone, Copy, Debug)]
pub struct UpdateStatus {
    pub state: UpdateState,
    /// 0..=100.
    pub progress: u8,
    /// The staged image's label, empty for none.
    pub staged: Label,
}

/// The C6 radio coprocessor's state.
#[derive(Clone, Copy, Debug)]
pub struct C6Status {
    pub state: LinkState,
    pub fw: Label,
    pub resets: u32,
}

impl C6Status {
    /// The chip does not run its own image: no Wi-Fi and no LoRa until it gets that back. What helps is in `fw`
    /// (`system::C6_RECOVERY`, `C6_RECOVERY_HELD`, `C6_RECOVERY_SPENT`).
    pub fn recovery(&self) -> bool {
        self.state == LinkState::Fault && self.fw.as_str().starts_with(system::C6_RECOVERY)
    }
}

#[derive(Debug)]
pub struct System<O: Os = Sys> {
    c: Client<O>,
}

/// `s` cut to at most `max` bytes at a character boundary.
pub fn clip(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

impl<O: Os> System<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(System { c: Client::connect(os, id::SYSTEM, None)? })
    }
    /// The install calls (`pkginstall`) over their own payload types: an app that only installs links only those codecs.
    #[inline(always)] // as `Client::call_timeout`
    pub(crate) fn call_pkg<'b>(
        &mut self,
        req: &crate::abi::svc::pkginstall::PkgRequest<'_>,
        buf: &'b mut [u8; MSG_MAX],
    ) -> Result<crate::abi::svc::pkginstall::PkgReply<'b>> {
        self.c.call_plain::<_, crate::abi::svc::pkginstall::PkgReply>(req, buf)
    }
    #[inline(always)] // as `Client::call_timeout`
    pub(crate) fn call<'b>(&mut self, req: &Request<'_>, buf: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>> {
        self.c.call_plain::<_, Reply>(req, buf)
    }
    /// One log line (cut to `LOG_MAX` bytes).
    pub fn log(&mut self, level: Level, text: &str) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::Log { level, text: clip(text, LOG_MAX) }, &mut b)? {
            Reply::Logged => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    pub fn info(&mut self) -> Result<Info> {
        let mut b = [0; MSG_MAX];
        let Reply::SysInfo(i) = self.call(&Request::SysInfo, &mut b)? else { return Err(Error::PROTO) };
        Ok(Info {
            build: Label::new(i.build),
            abi: i.abi,
            uptime_us: i.uptime_us,
            cpu_mhz: i.cpu_mhz,
            psram_bytes: i.psram_bytes,
            flash_bytes: i.flash_bytes,
            slot: i.slot,
        })
    }
    pub fn health(&mut self) -> Result<Health> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::Health, &mut b)? {
            Reply::Health(h) => Ok(h),
            _ => Err(Error::PROTO),
        }
    }
    /// A setting's value into `out` (at most `VALUE_MAX` bytes); returns its length. A secret key needs the
    /// SETTINGS_READ_SECRET capability, which only system apps from flash can hold (EPERM otherwise).
    pub fn setting_get(&mut self, key: &str, out: &mut [u8]) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        let Reply::Setting { value } = self.call(&Request::SettingGet { key: clip(key, KEY_MAX) }, &mut b)? else {
            return Err(Error::PROTO);
        };
        let n = value.len().min(out.len());
        out[..n].copy_from_slice(&value[..n]);
        if n < value.len() {
            return Err(Error::TOO_BIG);
        }
        Ok(n)
    }
    /// Needs SETTINGS_WRITE.
    pub fn setting_set(&mut self, key: &str, value: &[u8]) -> Result<()> {
        if key.len() > KEY_MAX || value.len() > VALUE_MAX {
            return Err(Error::TOO_BIG);
        }
        let mut b = [0; MSG_MAX];
        match self.call(&Request::SettingSet { key, value }, &mut b)? {
            Reply::SettingSet => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    pub fn update_status(&mut self) -> Result<UpdateStatus> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::UpdateStatus, &mut b)? {
            Reply::UpdateStatus(u) => {
                Ok(UpdateStatus { state: u.state, progress: u.progress, staged: Label::new(u.staged) })
            }
            _ => Err(Error::PROTO),
        }
    }
    /// Check, apply or cancel an update; needs UPDATE.
    pub fn update(&mut self, op: UpdateOp) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::Update { op }, &mut b)? {
            Reply::UpdateAccepted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    pub fn c6_status(&mut self) -> Result<C6Status> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::C6Status, &mut b)? {
            Reply::C6(c) => Ok(C6Status { state: c.state, fw: Label::new(c.fw), resets: c.resets }),
            _ => Err(Error::PROTO),
        }
    }
    pub fn net_status(&mut self) -> Result<Net> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::NetStatus, &mut b)? {
            Reply::Net(n) => Ok(n),
            _ => Err(Error::PROTO),
        }
    }
    pub fn radio_status(&mut self) -> Result<Radio> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::RadioStatus, &mut b)? {
            Reply::Radio(r) => Ok(r),
            _ => Err(Error::PROTO),
        }
    }
    /// Tells the shell how many things wait for the person in this app (unread messages): shown on Home's strip while the
    /// app runs behind another. 0 takes it away. Needs `cap::BACKGROUND` (EPERM otherwise); ENOSPC when four other apps
    /// already hold one. The count goes with this connection: keep the `System` for as long as the app runs.
    pub fn notify(&mut self, count: u16) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::NotifySet { count }, &mut b)? {
            Reply::NotifySet => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// The notice at `index` (the shell only: EPERM for anyone else), ENOENT past the last.
    pub fn notice(&mut self, index: u8) -> Result<system::Notice> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::NotifyGet { index }, &mut b)? {
            Reply::Notice(n) => Ok(n),
            _ => Err(Error::PROTO),
        }
    }
    /// The pocket lock: whether it is on, and how far the unlocking hold (Esc and Backspace) has got, 0 to 100. Any
    /// app may ask (Home draws the cover from it); ENOTSUP where the kernel has no lock.
    pub fn lock_state(&mut self) -> Result<LockState> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::LockState, &mut b)? {
            Reply::Lock { locked, progress } => Ok(LockState { locked, progress }),
            _ => Err(Error::PROTO),
        }
    }
    /// The pocket lock and the clock screensaver in one call: Home draws what covers the screen from it. Any app may
    /// ask; ENOTSUP where the kernel has neither.
    pub fn screen_state(&mut self) -> Result<ScreenState> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::ScreenState, &mut b)? {
            Reply::Screen { locked, progress, saver } => Ok(ScreenState { locked, progress, saver }),
            _ => Err(Error::PROTO),
        }
    }
    /// The kernel log's history from byte `offset` of everything written since boot, into `out` (needs `cap::LOGS`,
    /// EPERM otherwise; ENOTSUP where the kernel keeps none). An offset that was overwritten starts at the oldest
    /// byte kept, so read `at` of the answer rather than assuming `offset`.
    pub fn log_read(&mut self, offset: u32, out: &mut [u8]) -> Result<LogChunk> {
        let mut b = [0; MSG_MAX];
        let Reply::LogChunk { at, total, data } = self.call(&Request::LogRead { offset }, &mut b)? else {
            return Err(Error::PROTO);
        };
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        Ok(LogChunk { at, total, len: n })
    }
    /// The wall clock; any app may read it. Timezones are the app's business (`time.zone` setting).
    pub fn time(&mut self) -> Result<WallTime> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::TimeGet, &mut b)? {
            Reply::Time(t) => Ok(WallTime::new(t)),
            _ => Err(Error::PROTO),
        }
    }
    /// Sets the global wall clock; needs TIME_SET (EPERM otherwise). `source` is `Manual`, `Network` or
    /// `NetworkAuth`; a time before 2025 or after 2100, or another source, is EINVAL, and an unauthenticated
    /// `Network` time over a still-trusted reading is EBUSY. Returns the clock as it reads after the correction.
    pub fn set_time(&mut self, utc_us: u64, source: TimeSource, uncertainty_us: u64) -> Result<WallTime> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::TimeSet { utc_us, source, uncertainty_us }, &mut b)? {
            Reply::TimeSet(t) => Ok(WallTime::new(t)),
            _ => Err(Error::PROTO),
        }
    }
    /// Asks the C6 for a scan (needs SETTINGS_WRITE). The answer is `wifi_status().scan` and `wifi_ap`. EBUSY: the
    /// previous ask has not gone out; ENODEV: no link to the C6.
    pub fn wifi_scan(&mut self) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiScan, &mut b)? {
            Reply::WifiScanAsked => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// The station's and the last scan's state, numbers only; any app may read it.
    pub fn wifi_status(&mut self) -> Result<WifiStatus> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiStatus, &mut b)? {
            Reply::Wifi(w) => Ok(w),
            _ => Err(Error::PROTO),
        }
    }
    /// Network `index` of the last scan (needs SETTINGS_WRITE); `None` past the end of the list.
    pub fn wifi_ap(&mut self, index: u8) -> Result<Option<WifiNetwork>> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiAp { index }, &mut b) {
            Ok(Reply::WifiAp(a)) => {
                let mut ssid = [0; WIFI_SSID_MAX];
                ssid.get_mut(..a.ssid.len()).ok_or(Error::PROTO)?.copy_from_slice(a.ssid);
                Ok(Some(WifiNetwork { ssid, len: a.ssid.len() as u8, rssi: a.rssi, channel: a.channel, auth: a.auth }))
            }
            Ok(_) => Err(Error::PROTO),
            Err(e) if e.0 == crate::abi::err::ENOENT => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// Joins a network (needs SETTINGS_WRITE): the kernel keeps the credentials for the session and sends them again
    /// at every link-up. An empty `psk` is an open network. EINVAL: the SSID or passphrase is malformed (see
    /// `abi::svc::system::wifi_creds_ok`). The request buffer is wiped before this returns.
    pub fn wifi_join(&mut self, ssid: &[u8], psk: &[u8]) -> Result<()> {
        let mut b = [0; MSG_MAX];
        let r = match self.call(&Request::WifiJoin { ssid, psk: Psk(psk) }, &mut b) {
            Ok(Reply::WifiJoined) => Ok(()),
            Ok(_) => Err(Error::PROTO),
            Err(e) => Err(e),
        };
        crate::abi::wipe(&mut b); // the request buffer held the passphrase
        r
    }
    /// Saved network `index` (needs SETTINGS_WRITE): its name and whether the kernel joins it by itself at link-up; `None`
    /// past the end. The passphrase never comes back to the app.
    pub fn wifi_saved(&mut self, index: u8) -> Result<Option<SavedNetwork>> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiSaved { index }, &mut b) {
            Ok(Reply::WifiSaved { ssid, active }) => {
                let mut n = [0; WIFI_SSID_MAX];
                n.get_mut(..ssid.len()).ok_or(Error::PROTO)?.copy_from_slice(ssid);
                Ok(Some(SavedNetwork { ssid: n, len: ssid.len() as u8, active }))
            }
            Ok(_) => Err(Error::PROTO),
            Err(e) if e.0 == crate::abi::err::ENOENT => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// Deletes a saved network by name and leaves it when it is the one joined (needs SETTINGS_WRITE); ENOENT if none.
    pub fn wifi_forget(&mut self, ssid: &[u8]) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiForget { ssid }, &mut b)? {
            Reply::WifiForgotten => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// Joins a saved network by name with the passphrase the kernel holds for it (needs SETTINGS_WRITE); ENOENT if none.
    pub fn wifi_join_saved(&mut self, ssid: &[u8]) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiJoinSaved { ssid }, &mut b)? {
            Reply::WifiJoinedSaved => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// Leaves the network and makes the kernel forget its credentials (needs SETTINGS_WRITE).
    pub fn wifi_leave(&mut self) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::WifiLeave, &mut b)? {
            Reply::WifiLeft => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// How the last time-sync attempt ended and how long ago (any app may read it).
    pub fn time_sync(&mut self) -> Result<SyncInfo> {
        self.sync_call(SyncOutcome::None)
    }
    /// The sync process says how its attempt ended (needs TIME_SET; EPERM otherwise). `SyncOutcome::None` is a plain read.
    pub fn report_time_sync(&mut self, outcome: SyncOutcome) -> Result<SyncInfo> {
        self.sync_call(outcome)
    }
    fn sync_call(&mut self, report: SyncOutcome) -> Result<SyncInfo> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::TimeSync { report }, &mut b)? {
            Reply::TimeSync(i) => Ok(i),
            _ => Err(Error::PROTO),
        }
    }
    /// Needs POWER; the service answers before the badge acts.
    pub fn power(&mut self, op: PowerOp) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.call(&Request::Power { op }, &mut b)? {
            Reply::PowerAccepted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

/// The settings keys any app may read (`system::PUBLIC_KEYS`); every other key is secret.
pub const PUBLIC_KEYS: [&str; system::PUBLIC_KEYS.len()] = system::PUBLIC_KEYS;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::rc::Rc;
    use std::string::String;

    #[test]
    fn log_cuts_at_a_character_boundary_and_settings_gate_secrets() {
        let os = MockOs::new();
        let lines: Rc<RefCell<std::vec::Vec<String>>> = Rc::default();
        let l2 = lines.clone();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Log { text, .. } => {
                    l2.borrow_mut().push(text.into());
                    reply(&h, &Reply::Logged, None)
                }
                Request::SettingGet { key } if system::key_class(key) == system::KeyClass::Secret => {
                    error(&h, crate::abi::err::EPERM)
                }
                Request::SettingGet { .. } => reply(&h, &Reply::Setting { value: b"dark" }, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut sys = System::connect(&os).unwrap();
        let long: String = core::iter::repeat_n('\u{e9}', 150).collect(); // 300 bytes of two-byte characters
        sys.log(Level::Info, &long).unwrap();
        assert_eq!(lines.borrow()[0].len(), LOG_MAX);
        let mut v = [0u8; 8];
        assert_eq!(sys.setting_get("ui.theme", &mut v), Ok(4));
        assert_eq!(&v[..4], b"dark");
        assert_eq!(sys.setting_get("radio.wifi.psk", &mut v), Err(Error::PERM));
        assert_eq!(sys.setting_get("ui.theme", &mut [0u8; 2]), Err(Error::TOO_BIG));
        assert_eq!(sys.setting_set("k", &[0; VALUE_MAX + 1]), Err(Error::TOO_BIG));
    }

    #[test]
    fn a_notice_is_set_and_read_back_and_the_refusals_come_through() {
        let os = MockOs::new();
        let held: Rc<RefCell<Option<u16>>> = Rc::default();
        let h2 = held.clone();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::NotifySet { count: 9 } => error(&h, crate::abi::err::ENOSPC),
                Request::NotifySet { count } => {
                    *h2.borrow_mut() = Some(count);
                    reply(&h, &Reply::NotifySet, None)
                }
                Request::NotifyGet { index: 0 } => match *h2.borrow() {
                    Some(count) => reply(&h, &Reply::Notice(system::Notice { pid: 12, count }), None),
                    None => error(&h, crate::abi::err::ENOENT),
                },
                Request::NotifyGet { .. } => error(&h, crate::abi::err::EPERM),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut sys = System::connect(&os).unwrap();
        assert_eq!(sys.notice(0), Err(Error::NOENT));
        sys.notify(3).unwrap();
        assert_eq!(sys.notice(0), Ok(system::Notice { pid: 12, count: 3 }));
        assert_eq!(sys.notice(1), Err(Error::PERM));
        assert_eq!(sys.notify(9), Err(Error::NOSPC));
    }

    #[test]
    fn screen_state_reports_the_screensaver() {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::ScreenState => reply(&h, &Reply::Screen { locked: false, progress: 0, saver: true }, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut sys = System::connect(&os).unwrap();
        assert_eq!(sys.screen_state(), Ok(ScreenState { locked: false, progress: 0, saver: true }));
    }

    #[test]
    fn lock_state_reports_the_lock_and_the_hold() {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::LockState => reply(&h, &Reply::Lock { locked: true, progress: 40 }, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut sys = System::connect(&os).unwrap();
        assert_eq!(sys.lock_state(), Ok(LockState { locked: true, progress: 40 }));
    }

    #[test]
    fn log_read_gives_the_chunk_and_where_it_starts() {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::LogRead { offset: 0 } => reply(&h, &Reply::LogChunk { at: 4, total: 9, data: b"abcde" }, None),
                Request::LogRead { .. } => error(&h, crate::abi::err::EPERM),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut sys = System::connect(&os).unwrap();
        let mut out = [0u8; 3];
        assert_eq!(sys.log_read(0, &mut out), Ok(LogChunk { at: 4, total: 9, len: 3 }), "cut to the buffer");
        assert_eq!(&out, b"abc");
        assert_eq!(sys.log_read(1, &mut out), Err(Error::PERM));
    }

    #[test]
    fn status_calls_return_owned_values() {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::UpdateStatus => reply(
                    &h,
                    &Reply::UpdateStatus(system::Update {
                        state: UpdateState::Staged,
                        progress: 100,
                        staged: "fw-abc",
                    }),
                    None,
                ),
                Request::Update { .. } => reply(&h, &Reply::UpdateAccepted, None),
                Request::C6Status => {
                    reply(&h, &Reply::C6(system::C6 { state: LinkState::Up, fw: "c6-1", resets: 2 }), None)
                }
                Request::NetStatus => {
                    reply(&h, &Reply::Net(Net { wifi: WifiState::Off, rssi: 0, has_ip: false }), None)
                }
                Request::RadioStatus => {
                    reply(&h, &Reply::Radio(Radio { lora: RadioState::Idle, freq_khz: 869_618, airplane: false }), None)
                }
                Request::SysInfo => reply(
                    &h,
                    &Reply::SysInfo(system::SysInfo {
                        build: "fw-1234abcd",
                        abi: 1,
                        uptime_us: 9,
                        cpu_mhz: 360,
                        psram_bytes: 1,
                        flash_bytes: 2,
                        slot: 1,
                    }),
                    None,
                ),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = System::connect(&os).unwrap();
        let u = s.update_status().unwrap();
        assert_eq!((u.state, u.progress, u.staged.as_str()), (UpdateState::Staged, 100, "fw-abc"));
        assert_eq!(s.update(UpdateOp::Check), Ok(()));
        let c = s.c6_status().unwrap();
        assert_eq!((c.state, c.fw.as_str(), c.resets), (LinkState::Up, "c6-1", 2));
        assert!(!s.net_status().unwrap().has_ip);
        assert_eq!(s.radio_status().unwrap().freq_khz, 869_618);
        assert_eq!(s.info().unwrap().build.as_str(), "fw-1234abcd");
    }

    #[test]
    fn an_unknown_clock_has_no_utc_and_a_set_reads_back() {
        let os = MockOs::new();
        let t = Rc::new(RefCell::new(None::<u64>));
        let t2 = t.clone();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let info = |u: Option<u64>| match u {
                None => TimeInfo {
                    state: ClockState::Unknown,
                    source: TimeSource::None,
                    utc_us: 0,
                    uncertainty_us: u64::MAX,
                },
                Some(utc_us) => {
                    TimeInfo { state: ClockState::Estimated, source: TimeSource::Manual, utc_us, uncertainty_us: 5 }
                }
            };
            match req.unwrap() {
                Request::TimeGet => reply(&h, &Reply::Time(info(*t2.borrow())), None),
                Request::TimeSet { utc_us, .. } => {
                    *t2.borrow_mut() = Some(utc_us);
                    reply(&h, &Reply::TimeSet(info(Some(utc_us))), None)
                }
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = System::connect(&os).unwrap();
        let w = s.time().unwrap();
        assert_eq!((w.utc_us(), w.is_trusted()), (None, false));
        let w = s.set_time(1_800_000_000_000_000, TimeSource::Manual, 5).unwrap();
        assert_eq!(w.utc_us(), Some(1_800_000_000_000_000));
        assert!(!w.is_trusted());
        assert_eq!(s.time().unwrap().utc_us(), Some(1_800_000_000_000_000));
    }

    #[test]
    fn clip_never_splits_a_character() {
        assert_eq!(clip("a\u{e9}b", 2), "a");
        assert_eq!(clip("abc", 9), "abc");
    }

    #[test]
    fn wifi_calls_scan_list_join_leave() {
        let os = MockOs::new();
        type Joined = Option<(std::vec::Vec<u8>, std::vec::Vec<u8>)>;
        let joined: Rc<RefCell<Joined>> = Rc::default();
        let j2 = joined.clone();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::WifiScan => reply(&h, &Reply::WifiScanAsked, None),
                Request::WifiStatus => reply(
                    &h,
                    &Reply::Wifi(WifiStatus {
                        sta: WifiSta::Up,
                        fail: WifiFail::None,
                        halted: false,
                        wanted: true,
                        rssi: -60,
                        channel: 6,
                        scan: ScanState::Done,
                        scan_count: 1,
                    }),
                    None,
                ),
                Request::WifiAp { index: 0 } => reply(
                    &h,
                    &Reply::WifiAp(system::WifiAp { ssid: b"lab", rssi: -50, channel: 6, auth: WifiAuth::Wpa2 }),
                    None,
                ),
                Request::WifiAp { .. } => error(&h, crate::abi::err::ENOENT),
                Request::WifiJoin { ssid, psk } => {
                    *j2.borrow_mut() = Some((ssid.to_vec(), psk.0.to_vec()));
                    reply(&h, &Reply::WifiJoined, None)
                }
                Request::WifiLeave => {
                    *j2.borrow_mut() = None;
                    reply(&h, &Reply::WifiLeft, None)
                }
                Request::TimeSync { report } => reply(
                    &h,
                    &Reply::TimeSync(SyncInfo {
                        outcome: report,
                        age_s: if report == SyncOutcome::None { u32::MAX } else { 0 },
                    }),
                    None,
                ),
                Request::WifiSaved { index: 0 } => reply(&h, &Reply::WifiSaved { ssid: b"lab", active: true }, None),
                Request::WifiSaved { .. } => error(&h, crate::abi::err::ENOENT),
                Request::WifiForget { ssid: b"lab" } => reply(&h, &Reply::WifiForgotten, None),
                Request::WifiForget { .. } => error(&h, crate::abi::err::ENOENT),
                Request::WifiJoinSaved { ssid } => {
                    *j2.borrow_mut() = Some((ssid.to_vec(), std::vec::Vec::new()));
                    reply(&h, &Reply::WifiJoinedSaved, None)
                }
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = System::connect(&os).unwrap();
        assert_eq!(s.wifi_scan(), Ok(()));
        let st = s.wifi_status().unwrap();
        assert_eq!((st.sta, st.scan, st.scan_count, st.channel), (WifiSta::Up, ScanState::Done, 1, 6));
        let ap = s.wifi_ap(0).unwrap().unwrap();
        assert_eq!((ap.ssid(), ap.rssi, ap.auth), (&b"lab"[..], -50, WifiAuth::Wpa2));
        assert!(!std::format!("{ap:?}").contains("lab"), "Debug shows the length only");
        assert_eq!(s.wifi_ap(1), Ok(None));
        assert_eq!(s.wifi_join(b"lab", b"correct horse"), Ok(()));
        assert_eq!(*joined.borrow(), Some((b"lab".to_vec(), b"correct horse".to_vec())));
        assert_eq!(s.wifi_leave(), Ok(()));
        assert!(joined.borrow().is_none());
        assert_eq!(s.time_sync().unwrap().outcome, SyncOutcome::None);
        assert_eq!(s.report_time_sync(SyncOutcome::Failed).unwrap().outcome, SyncOutcome::Failed);
        let saved = s.wifi_saved(0).unwrap().unwrap();
        assert_eq!((saved.ssid(), saved.active), (&b"lab"[..], true));
        assert_eq!(s.wifi_saved(1), Ok(None));
        assert_eq!(s.wifi_join_saved(b"lab"), Ok(()));
        assert_eq!(joined.borrow().as_ref().map(|j| j.0.clone()), Some(b"lab".to_vec()));
        assert_eq!(s.wifi_forget(b"lab"), Ok(()));
        assert_eq!(s.wifi_forget(b"other"), Err(Error(crate::abi::err::ENOENT)));
    }
}
