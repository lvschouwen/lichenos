//! The system service, protocol version 1 (#624): log, system information, health, settings, power, updates and
//! the state of the C6, the network and the radio. Every op is checked against the caller's manifest; POWER, UPDATE
//! and SETTING_SET are for system apps (settings, updater) only, and radio keys are read-only (the registry's rule).
//! Nothing here carries an address, a MAC, an SSID or a key: status is state and numbers only.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 1;
pub const LOG_MAX: usize = 200;
pub const KEY_MAX: usize = 32;
pub const VALUE_MAX: usize = 160;
/// A build id or firmware version label (`fw-<sha>`).
pub const LABEL_MAX: usize = 40;

/// Whether a settings key may be read by any app or only by one holding `cap::SETTINGS_READ_SECRET`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyClass {
    Public,
    Secret,
}

/// The settings keys any app may read, an exact allow list (not prefixes: `radio.wifi.psk` is a different key from
/// `radio.wifi`). Everything else is secret, so a new key fails closed until someone lists it here. Read secrecy is
/// separate from write protection: radio keys are read-only for everyone yet may still be secret.
pub const PUBLIC_KEYS: [&str; 10] = [
    "radio.airplane",
    "radio.wifi",
    "radio.lora",
    "radio.bt",
    "display.brightness",
    "display.timeout",
    "audio.volume",
    "ui.theme",
    "input.kbd_backlight",
    "time.zone",
];

pub const fn key_class(key: &str) -> KeyClass {
    let k = key.as_bytes();
    let mut i = 0;
    while i < PUBLIC_KEYS.len() {
        let p = PUBLIC_KEYS[i].as_bytes();
        if k.len() == p.len() {
            let mut j = 0;
            while j < p.len() && k[j] == p[j] {
                j += 1;
            }
            if j == p.len() {
                return KeyClass::Public;
            }
        }
        i += 1;
    }
    KeyClass::Secret
}

pub mod op {
    pub const LOG: u16 = 1;
    pub const SYSINFO: u16 = 2;
    pub const HEALTH: u16 = 3;
    pub const SETTING_GET: u16 = 4;
    pub const SETTING_SET: u16 = 5;
    pub const POWER: u16 = 6;
    pub const UPDATE_STATUS: u16 = 7;
    pub const UPDATE: u16 = 8;
    pub const C6_STATUS: u16 = 9;
    pub const NET_STATUS: u16 = 10;
    pub const RADIO_STATUS: u16 = 11;
    /// Wall clock reading (#764): any caller.
    pub const TIME_GET: u16 = 12;
    /// Set or correct the wall clock (#764): needs `cap::TIME_SET`.
    pub const TIME_SET: u16 = 13;
}

wire_enum! {
    pub enum Level {
        Error = 1,
        Warn = 2,
        Info = 3,
        Debug = 4,
    }
}

wire_enum! {
    pub enum PowerOp {
        Reboot = 1,
        PowerOff = 2,
        Sleep = 3,
    }
}

wire_enum! {
    pub enum UpdateOp {
        Check = 1,
        Apply = 2,
        Cancel = 3,
    }
}

wire_enum! {
    pub enum UpdateState {
        Idle = 0,
        Checking = 1,
        Downloading = 2,
        Staged = 3,
        Applying = 4,
        Failed = 5,
    }
}

wire_enum! {
    pub enum LinkState {
        Off = 0,
        Booting = 1,
        Up = 2,
        Fault = 3,
    }
}

wire_enum! {
    pub enum WifiState {
        Off = 0,
        Scanning = 1,
        Connecting = 2,
        Connected = 3,
    }
}

wire_enum! {
    pub enum RadioState {
        Off = 0,
        Idle = 1,
        Rx = 2,
        Tx = 3,
        Fault = 4,
    }
}

wire_enum! {
    /// How far the wall clock can be believed (#764). `Unknown`: nothing has set it since boot, so there is no UTC and
    /// `TimeInfo::utc_us` is 0; uptime is never offered as UTC.
    pub enum ClockState {
        Unknown = 0,
        /// Set by the owner, a retained RTC or an unauthenticated network source: fine to display and log, limited
        /// assurance for security uses (see `kcore::clock::Need`).
        Estimated = 1,
        /// Set by an authenticated source and still within its uncertainty bound.
        Trusted = 2,
    }
}

wire_enum! {
    /// Where the current wall time came from. A caller of TIME_SET may name `Manual`, `Network` or `NetworkAuth`; `Rtc`
    /// is the kernel's own restore of retained evidence (none on this board yet) and `None` is the unknown clock.
    pub enum TimeSource {
        None = 0,
        Manual = 1,
        Rtc = 2,
        Network = 3,
        NetworkAuth = 4,
    }
}

/// Wire: state u8, source u8, utc_us u64 (microseconds since the Unix epoch, 0 when unknown), uncertainty_us u64
/// (u64::MAX when unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeInfo {
    pub state: ClockState,
    pub source: TimeSource,
    pub utc_us: u64,
    pub uncertainty_us: u64,
}

/// `SysInfo::slot` of a boot without a slot (a RAM load).
pub const NO_SLOT: u8 = 0xFF;

/// Wire: build (str), abi u32, uptime_us u64, cpu_mhz u16, psram_bytes u32, flash_bytes u32, slot u8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysInfo<'a> {
    pub build: &'a str,
    pub abi: u32,
    pub uptime_us: u64,
    pub cpu_mhz: u16,
    pub psram_bytes: u32,
    pub flash_bytes: u32,
    /// The kernel slot the badge booted: 0 = A, 1 = B, `NO_SLOT` without one.
    pub slot: u8,
}

/// Wire: internal_free u32, psram_free u32, procs u16, faults u32, temp_mc i32, battery_mv u16, storage_degraded bool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Health {
    pub internal_free: u32,
    pub psram_free: u32,
    pub procs: u16,
    /// Processes ended by a fault since boot.
    pub faults: u32,
    /// Chip temperature in milli-degrees Celsius.
    pub temp_mc: i32,
    /// 0 when there is no battery reading.
    pub battery_mv: u16,
    /// The storage service failed for good after it reached the medium (#831): the OS runs on without storage.
    pub storage_degraded: bool,
}

/// Wire: state u8, progress u8 (0..=100), staged (str, the staged image's label, empty for none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Update<'a> {
    pub state: UpdateState,
    pub progress: u8,
    pub staged: &'a str,
}

/// Wire: state u8, fw (str), resets u32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct C6<'a> {
    pub state: LinkState,
    pub fw: &'a str,
    /// C6 resets since boot.
    pub resets: u32,
}

/// Wire: wifi u8, rssi i8 (dBm, 0 when not connected), has_ip bool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    pub wifi: WifiState,
    pub rssi: i8,
    pub has_ip: bool,
}

/// Wire: lora u8, freq_khz u32, airplane bool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Radio {
    pub lora: RadioState,
    pub freq_khz: u32,
    pub airplane: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Log { level: Level, text: &'a str },
    SysInfo,
    Health,
    SettingGet { key: &'a str },
    SettingSet { key: &'a str, value: &'a [u8] },
    Power { op: PowerOp },
    UpdateStatus,
    Update { op: UpdateOp },
    C6Status,
    NetStatus,
    RadioStatus,
    TimeGet,
    TimeSet { utc_us: u64, source: TimeSource, uncertainty_us: u64 },
}

impl<'a> Request<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Log { .. } => op::LOG,
            Request::SysInfo => op::SYSINFO,
            Request::Health => op::HEALTH,
            Request::SettingGet { .. } => op::SETTING_GET,
            Request::SettingSet { .. } => op::SETTING_SET,
            Request::Power { .. } => op::POWER,
            Request::UpdateStatus => op::UPDATE_STATUS,
            Request::Update { .. } => op::UPDATE,
            Request::C6Status => op::C6_STATUS,
            Request::NetStatus => op::NET_STATUS,
            Request::RadioStatus => op::RADIO_STATUS,
            Request::TimeGet => op::TIME_GET,
            Request::TimeSet { .. } => op::TIME_SET,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Log { level, text } => {
                level.put(w)?;
                w.str(text, LOG_MAX)
            }
            Request::SettingGet { key } => w.str(key, KEY_MAX),
            Request::SettingSet { key, value } => {
                w.str(key, KEY_MAX)?;
                w.bytes(value, VALUE_MAX)
            }
            Request::Power { op } => op.put(w),
            Request::Update { op } => op.put(w),
            Request::SysInfo | Request::Health | Request::UpdateStatus => Ok(()),
            Request::C6Status | Request::NetStatus | Request::RadioStatus | Request::TimeGet => Ok(()),
            Request::TimeSet { utc_us, source, uncertainty_us } => {
                w.u64(utc_us)?;
                source.put(w)?;
                w.u64(uncertainty_us)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::LOG => Request::Log { level: Level::get(r)?, text: r.str(LOG_MAX)? },
            op::SYSINFO => Request::SysInfo,
            op::HEALTH => Request::Health,
            op::SETTING_GET => Request::SettingGet { key: r.str(KEY_MAX)? },
            op::SETTING_SET => Request::SettingSet { key: r.str(KEY_MAX)?, value: r.bytes(VALUE_MAX)? },
            op::POWER => Request::Power { op: PowerOp::get(r)? },
            op::UPDATE_STATUS => Request::UpdateStatus,
            op::UPDATE => Request::Update { op: UpdateOp::get(r)? },
            op::C6_STATUS => Request::C6Status,
            op::NET_STATUS => Request::NetStatus,
            op::RADIO_STATUS => Request::RadioStatus,
            op::TIME_GET => Request::TimeGet,
            op::TIME_SET => {
                Request::TimeSet { utc_us: r.u64()?, source: TimeSource::get(r)?, uncertainty_us: r.u64()? }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::SYSTEM, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Logged,
    SysInfo(SysInfo<'a>),
    Health(Health),
    Setting {
        value: &'a [u8],
    },
    SettingSet,
    /// Sent before the badge acts on it.
    PowerAccepted,
    UpdateStatus(Update<'a>),
    UpdateAccepted,
    C6(C6<'a>),
    Net(Net),
    Radio(Radio),
    /// TIME_GET's reading, and TIME_SET's reading after the correction.
    Time(TimeInfo),
    TimeSet(TimeInfo),
}

impl<'a> Reply<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Logged => op::LOG,
            Reply::SysInfo(_) => op::SYSINFO,
            Reply::Health(_) => op::HEALTH,
            Reply::Setting { .. } => op::SETTING_GET,
            Reply::SettingSet => op::SETTING_SET,
            Reply::PowerAccepted => op::POWER,
            Reply::UpdateStatus(_) => op::UPDATE_STATUS,
            Reply::UpdateAccepted => op::UPDATE,
            Reply::C6(_) => op::C6_STATUS,
            Reply::Net(_) => op::NET_STATUS,
            Reply::Radio(_) => op::RADIO_STATUS,
            Reply::Time(_) => op::TIME_GET,
            Reply::TimeSet(_) => op::TIME_SET,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Logged | Reply::SettingSet | Reply::PowerAccepted | Reply::UpdateAccepted => Ok(()),
            Reply::SysInfo(s) => {
                w.str(s.build, LABEL_MAX)?;
                w.u32(s.abi)?;
                w.u64(s.uptime_us)?;
                w.u16(s.cpu_mhz)?;
                w.u32(s.psram_bytes)?;
                w.u32(s.flash_bytes)?;
                w.u8(s.slot)
            }
            Reply::Health(h) => {
                w.u32(h.internal_free)?;
                w.u32(h.psram_free)?;
                w.u16(h.procs)?;
                w.u32(h.faults)?;
                w.i32(h.temp_mc)?;
                w.u16(h.battery_mv)?;
                w.bool(h.storage_degraded)
            }
            Reply::Setting { value } => w.bytes(value, VALUE_MAX),
            Reply::UpdateStatus(u) => {
                if u.progress > 100 {
                    return Err(WireError::BadValue);
                }
                u.state.put(w)?;
                w.u8(u.progress)?;
                w.str(u.staged, LABEL_MAX)
            }
            Reply::C6(c) => {
                c.state.put(w)?;
                w.str(c.fw, LABEL_MAX)?;
                w.u32(c.resets)
            }
            Reply::Net(n) => {
                n.wifi.put(w)?;
                w.i8(n.rssi)?;
                w.bool(n.has_ip)
            }
            Reply::Radio(r) => {
                r.lora.put(w)?;
                w.u32(r.freq_khz)?;
                w.bool(r.airplane)
            }
            Reply::Time(t) | Reply::TimeSet(t) => {
                t.state.put(w)?;
                t.source.put(w)?;
                w.u64(t.utc_us)?;
                w.u64(t.uncertainty_us)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::LOG => Reply::Logged,
            op::SYSINFO => Reply::SysInfo(SysInfo {
                build: r.str(LABEL_MAX)?,
                abi: r.u32()?,
                uptime_us: r.u64()?,
                cpu_mhz: r.u16()?,
                psram_bytes: r.u32()?,
                flash_bytes: r.u32()?,
                slot: r.u8()?,
            }),
            op::HEALTH => Reply::Health(Health {
                internal_free: r.u32()?,
                psram_free: r.u32()?,
                procs: r.u16()?,
                faults: r.u32()?,
                temp_mc: r.i32()?,
                battery_mv: r.u16()?,
                storage_degraded: r.bool()?,
            }),
            op::SETTING_GET => Reply::Setting { value: r.bytes(VALUE_MAX)? },
            op::SETTING_SET => Reply::SettingSet,
            op::POWER => Reply::PowerAccepted,
            op::UPDATE_STATUS => {
                let (state, progress) = (UpdateState::get(r)?, r.u8()?);
                if progress > 100 {
                    return Err(WireError::BadValue);
                }
                Reply::UpdateStatus(Update { state, progress, staged: r.str(LABEL_MAX)? })
            }
            op::UPDATE => Reply::UpdateAccepted,
            op::C6_STATUS => Reply::C6(C6 { state: LinkState::get(r)?, fw: r.str(LABEL_MAX)?, resets: r.u32()? }),
            op::NET_STATUS => Reply::Net(Net { wifi: WifiState::get(r)?, rssi: r.i8()?, has_ip: r.bool()? }),
            op::RADIO_STATUS => {
                Reply::Radio(Radio { lora: RadioState::get(r)?, freq_khz: r.u32()?, airplane: r.bool()? })
            }
            op::TIME_GET => Reply::Time(get_time(r)?),
            op::TIME_SET => Reply::TimeSet(get_time(r)?),
            _ => return Err(WireError::UnknownOp),
        })
    }
}

fn get_time(r: &mut Reader<'_>) -> WireResult<TimeInfo> {
    Ok(TimeInfo { state: ClockState::get(r)?, source: TimeSource::get(r)?, utc_us: r.u64()?, uncertainty_us: r.u64()? })
}
payload!(Reply<'a>, id::SYSTEM, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{encode, MSG_MAX};
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Log { level: Level::Warn, text: "low battery" },
                Request::SysInfo,
                Request::Health,
                Request::SettingGet { key: "display.brightness" },
                Request::SettingSet { key: "display.brightness", value: &[80] },
                Request::Power { op: PowerOp::Reboot },
                Request::UpdateStatus,
                Request::Update { op: UpdateOp::Apply },
                Request::C6Status,
                Request::NetStatus,
                Request::RadioStatus,
                Request::TimeGet,
                Request::TimeSet {
                    utc_us: 1_800_000_000_000_000,
                    source: TimeSource::Manual,
                    uncertainty_us: 1_000_000,
                },
            ]
        );
        assert!((op::LOG..=op::TIME_SET).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Logged,
                Reply::SysInfo(SysInfo {
                    build: "fw-b8cb44c6",
                    abi: 1,
                    uptime_us: 1 << 33,
                    cpu_mhz: 360,
                    psram_bytes: 32 << 20,
                    flash_bytes: 16 << 20,
                    slot: 1,
                }),
                Reply::Health(Health {
                    internal_free: 100_000,
                    psram_free: 20 << 20,
                    procs: 9,
                    faults: 0,
                    temp_mc: -5_000,
                    battery_mv: 3_900,
                    storage_degraded: true,
                }),
                Reply::Setting { value: b"80" },
                Reply::SettingSet,
                Reply::PowerAccepted,
                Reply::UpdateStatus(Update { state: UpdateState::Downloading, progress: 42, staged: "" }),
                Reply::UpdateAccepted,
                Reply::C6(C6 { state: LinkState::Up, fw: "c6-1.2.3", resets: 1 }),
                Reply::Net(Net { wifi: WifiState::Connected, rssi: -61, has_ip: true }),
                Reply::Radio(Radio { lora: RadioState::Rx, freq_khz: 869_618, airplane: false }),
                Reply::Time(TimeInfo {
                    state: ClockState::Trusted,
                    source: TimeSource::NetworkAuth,
                    utc_us: 1_800_000_000_000_000,
                    uncertainty_us: 40_000,
                }),
                Reply::TimeSet(TimeInfo {
                    state: ClockState::Unknown,
                    source: TimeSource::None,
                    utc_us: 0,
                    uncertainty_us: u64::MAX,
                }),
            ]
        );
        assert!((op::LOG..=op::TIME_SET).all(|o| ops[o as usize]));
    }

    #[test]
    fn rejects() {
        let mut buf = [0u8; MSG_MAX];
        let pct = Reply::UpdateStatus(Update { state: UpdateState::Idle, progress: 101, staged: "" });
        assert_eq!(encode(&pct, 1, &mut buf), Err(WireError::BadValue));
        let key = core::str::from_utf8(&[b'k'; KEY_MAX + 1]).unwrap();
        assert_eq!(encode(&Request::SettingGet { key }, 1, &mut buf), Err(WireError::TooLong));
        let value = [0u8; VALUE_MAX + 1];
        assert_eq!(encode(&Request::SettingSet { key: "k", value: &value }, 1, &mut buf), Err(WireError::TooLong));
    }

    #[test]
    fn key_classes_fail_closed() {
        for k in PUBLIC_KEYS {
            assert_eq!(key_class(k), KeyClass::Public, "{k}");
        }
        for k in [
            "radio.wifi.psk",
            "radio.lora.key",
            "ui.lock.pin",
            "net.wifi.psk",
            "display",
            "display.",
            "display.brightnes",
            "display.brightness.x",
            "Display.brightness",
            "",
        ] {
            assert_eq!(key_class(k), KeyClass::Secret, "{k}");
        }
    }
}
