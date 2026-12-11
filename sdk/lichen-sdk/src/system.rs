//! The system service (system, service 1): log, system info and health, settings and power. Privileged ops (power,
//! update, setting writes, secret reads) need capabilities the manifest asks for and the origin allows; the kernel
//! attests the caller's caps to the server, so the SDK does not (and cannot) check them here.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::system::{self, Reply, Request, KEY_MAX, LABEL_MAX, LOG_MAX, VALUE_MAX};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::system::{
    ClockState, Health, Level, LinkState, Net, PowerOp, Radio, RadioState, TimeInfo, TimeSource, UpdateOp, UpdateState,
    WifiState, NO_SLOT,
};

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

/// A short label from the service (a build id, a firmware version), owned and cut to `LABEL_MAX` bytes.
#[derive(Clone, Copy, Debug)]
pub struct Label {
    buf: [u8; LABEL_MAX],
    len: u8,
}

impl Label {
    fn new(s: &str) -> Self {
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
    fn call<'b>(&mut self, req: &Request<'_>, buf: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>> {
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
pub const PUBLIC_KEYS: [&str; 10] = system::PUBLIC_KEYS;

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
}
