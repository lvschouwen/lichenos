//! The system service, protocol version 1 (#624): log, system information, health, settings, power, updates and
//! the state of the C6, the network and the radio. Every op is checked against the caller's manifest; POWER, UPDATE
//! and SETTING_SET are for system apps (settings, updater) only, and radio keys are read-only (the registry's rule).
//! Status carries state and numbers only: no address, MAC, SSID or key. The Wi-Fi ops (#863) are the one exception, and
//! they are for system apps (`SETTINGS_WRITE`, outside the SD ceiling): a scan entry names a neighbour's SSID, and JOIN
//! carries a passphrase from the app to the kernel, which keeps it in RAM for the session and never logs it.
use super::{id, payload, pkginstall, updater};
use crate::msg::{Header, Kind, HEADER_LEN};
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

/// The owner's radio switches (#952): the only `radio.*` keys a caller may write, `0` or `1`.
pub const RADIO_AIRPLANE: &str = "radio.airplane";
pub const RADIO_WIFI: &str = "radio.wifi";
pub const RADIO_LORA: &str = "radio.lora";
pub const RADIO_SWITCHES: [&str; 3] = [RADIO_AIRPLANE, RADIO_WIFI, RADIO_LORA];

/// The settings keys any app may read, an exact allow list (not prefixes: `radio.wifi.psk` is a different key from
/// `radio.wifi`). Everything else is secret, so a new key fails closed until someone lists it here. Read secrecy is
/// separate from write protection: most radio keys are read-only for everyone yet may still be secret.
pub const PUBLIC_KEYS: [&str; 16] = [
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
    "input.pocket_lock",
    "display.screensaver",
    "display.status_led",
    "ui.alerts",
    "ui.alert_text",
    "ui.alert_sound",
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
    /// Ask the C6 for a scan (#863): needs `cap::SETTINGS_WRITE`.
    pub const WIFI_SCAN: u16 = 14;
    /// The station's and the last scan's state (#863): any caller, numbers only.
    pub const WIFI_STATUS: u16 = 15;
    /// One network of the last scan by index (#863): needs `cap::SETTINGS_WRITE` (the neighbours' names are not for every app).
    pub const WIFI_AP: u16 = 16;
    /// Join a network, SSID and passphrase (#863): needs `cap::SETTINGS_WRITE`.
    pub const WIFI_JOIN: u16 = 17;
    /// Leave the network and forget its credentials (#863): needs `cap::SETTINGS_WRITE`.
    pub const WIFI_LEAVE: u16 = 18;
    /// One saved network by index (#863): its name and whether it is the one joined at link-up. Needs `cap::SETTINGS_WRITE`.
    pub const WIFI_SAVED: u16 = 19;
    /// Delete a saved network by name (#863), and leave it when it is the one joined: needs `cap::SETTINGS_WRITE`.
    pub const WIFI_FORGET: u16 = 20;
    /// Join a saved network by name (#863); its passphrase never leaves the kernel: needs `cap::SETTINGS_WRITE`.
    pub const WIFI_JOIN_SAVED: u16 = 21;
    // 14..=21 are the Wi-Fi ops (#863).
    /// How the last time-sync attempt ended (#872): any caller reads it; a caller holding `cap::TIME_SET` (the sync process)
    /// reports one with the same op.
    pub const TIME_SYNC: u16 = 22;
    /// The P4 slot update's state and the boot record's slots (`svc::updater::Status`, #640): any caller.
    pub const UPDATER_STATUS: u16 = 23;
    /// Install a signed P4 update and its C6 pair from three files on the card (`svc::updater::Install`): needs `cap::UPDATE`.
    pub const UPDATER_INSTALL: u16 = 24;
    /// End the install that is running (the other slot is left unbootable if anything was erased): needs `cap::UPDATE`.
    pub const UPDATER_ABORT: u16 = 25;
    /// Install app `<id>`'s package from the card (#864): `/packages/<id>.pkg`, else `/apps/<id>/app.pkg` (#985). Needs
    /// `cap::UPDATE`. An unknown publisher is asked about at the badge; there is no op that answers.
    pub const PKG_INSTALL: u16 = 26;
    /// The install's state and, while it asks, the question (`svc::pkginstall::PkgStatus`): any caller.
    pub const PKG_STATUS: u16 = 27;
    /// The trusted publishers' ids, one per call (`svc::pkginstall::Publisher`): any caller.
    pub const PUBLISHERS: u16 = 28;
    /// Stop trusting a publisher: needs `cap::SETTINGS_WRITE`. Its installed apps keep launching.
    pub const PUBLISHER_REVOKE: u16 = 29;
    /// A background app's count for the shell's strip (#880): `cap::BACKGROUND`. One count per calling process, 0 clears it.
    pub const NOTIFY_SET: u16 = 30;
    /// The notice at `index` of the few the kernel holds (#880): `cap::SHELL`, so only the launcher reads them.
    pub const NOTIFY_GET: u16 = 31;
    /// The kernel log's history from a byte index (`Reply::LogChunk`): needs `cap::LOGS` (#863).
    pub const LOG_READ: u16 = 32;
    /// Whether the pocket lock is on and how far the unlocking hold has got (#863, `Reply::Lock`): any caller. Home
    /// polls it to draw the cover.
    pub const LOCK_STATE: u16 = 33;
    /// What covers the screen (#863, #948, `Reply::Screen`): LOCK_STATE's two fields and whether the clock screensaver
    /// is on. Any caller; Home polls it.
    pub const SCREEN_STATE: u16 = 34;
    /// What the keeper of the notices (the gfx service, #953) needs of the kernel, `Reply::Alert`: needs `cap::NOTICES`.
    pub const ALERT_STATE: u16 = 35;
    /// Remove an installed app (#892): needs `cap::UPDATE`. EINPROGRESS while it is under way: ask again until it answers.
    pub const APP_REMOVE: u16 = 36;
}

/// How many processes may hold a notice at once.
pub const NOTICES_MAX: usize = 4;

/// NOTIFY_GET's reply: the process that set it (its kernel-attested pid, which the shell matches to the app it launched)
/// and its count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notice {
    pub pid: u32,
    pub count: u16,
}
/// The most log bytes one LOG_READ reply carries.
pub const LOG_CHUNK: usize = VALUE_MAX;

/// The longest SSID, and a passphrase's bounds (IEEE 802.11i: 8..=63 printable characters, or exactly 64 hex digits).
pub const WIFI_SSID_MAX: usize = 32;
pub const WIFI_PSK_MIN: usize = 8;
pub const WIFI_PSK_MAX: usize = 64;

/// Whether a JOIN's SSID and passphrase are well formed: an SSID of 1..=32 bytes and a passphrase that is empty (an open
/// network), 8..=63 bytes or 64 hex digits. The kernel checks the same (`lichen_link::wifi::Creds::new`).
pub fn wifi_creds_ok(ssid: &[u8], psk: &[u8]) -> bool {
    !ssid.is_empty()
        && ssid.len() <= WIFI_SSID_MAX
        && match psk.len() {
            0 => true,
            WIFI_PSK_MAX => psk.iter().all(u8::is_ascii_hexdigit),
            n => (WIFI_PSK_MIN..WIFI_PSK_MAX).contains(&n),
        }
}

/// A passphrase on the wire: `Debug` shows its length only, so a request that is logged or asserted never prints it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Psk<'a>(pub &'a [u8]);

impl core::fmt::Debug for Psk<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Psk({} B)", self.0.len())
    }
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

wire_enum! {
    /// How the last time-sync attempt ended (#872); the sync process reports it, Status shows it.
    pub enum SyncOutcome {
        /// Nothing tried yet (or, as a request, a plain read).
        None = 0,
        Set = 1,
        /// The clock already agreed, or a second opinion is awaited.
        Kept = 2,
        /// No address on the network yet.
        NoNetwork = 3,
        /// No server answered believably.
        Failed = 4,
        /// A server told us to stop.
        Kod = 5,
    }
}

/// Wire: outcome u8, age_s u32 (seconds since that attempt ended, `u32::MAX` when none was reported yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncInfo {
    pub outcome: SyncOutcome,
    pub age_s: u32,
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

wire_enum! {
    /// The Wi-Fi station's state as the C6 reports it (#863).
    pub enum WifiSta {
        Off = 0,
        Joining = 1,
        Up = 2,
        /// The last attempt failed; the next is scheduled.
        Retry = 3,
        /// The radio could not be brought up.
        Fault = 4,
    }
}

wire_enum! {
    /// Why the last attempt failed, in the terms a person acts on (`kcore::wifipolicy::FailKind`).
    pub enum WifiFail {
        None = 0,
        /// The passphrase or the security mode is wrong.
        Auth = 1,
        NoAp = 2,
        Lost = 3,
        Other = 4,
    }
}

wire_enum! {
    /// Where the last scan stands.
    pub enum ScanState {
        Idle = 0,
        Scanning = 1,
        Done = 2,
        /// Refused: a join is in progress (the radio does not scan during one).
        Busy = 3,
        Fault = 4,
    }
}

wire_enum! {
    /// How a scanned network protects itself (`lichen_link::wifi::Auth`).
    pub enum WifiAuth {
        Open = 0,
        Wep = 1,
        Wpa = 2,
        Wpa2 = 3,
        Wpa3 = 4,
        Wpa2Wpa3 = 5,
        /// 802.1X: this station cannot join it.
        Enterprise = 6,
        Other = 7,
    }
}

/// Wire: sta u8, fail u8, halted bool, wanted bool, rssi i8, channel u8, scan u8, scan_count u8. `halted`: the policy
/// gave up on the passphrase; `wanted`: a network is held to be joined (credentials in the kernel); rssi and channel are 0
/// unless up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiStatus {
    pub sta: WifiSta,
    pub fail: WifiFail,
    pub halted: bool,
    pub wanted: bool,
    pub rssi: i8,
    pub channel: u8,
    pub scan: ScanState,
    pub scan_count: u8,
}

/// Wire: ssid (bytes, 0..=32), rssi i8, channel u8, auth u8. No BSSID: the app has no use for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiAp<'a> {
    pub ssid: &'a [u8],
    pub rssi: i8,
    pub channel: u8,
    pub auth: WifiAuth,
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

/// `C6::fw` while the radio chip stays on its recovery image (#984): the state is then `Fault`, because the link works
/// and Wi-Fi and LoRa do not. An update helps (#988). A name and not a state of its own: a client may be older than this.
pub const C6_RECOVERY: &str = "recovery";
/// As `C6_RECOVERY`, but only a restart helps: the chip is held after a failed write, or this start tries a new version that it
/// cannot confirm without the chip.
pub const C6_RECOVERY_HELD: &str = "recovery-held";
/// As `C6_RECOVERY_HELD`, but the tries are used up: only a new installation over USB helps.
pub const C6_RECOVERY_SPENT: &str = "recovery-spent";

/// Wire: state u8, fw (str), resets u32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct C6<'a> {
    pub state: LinkState,
    pub fw: &'a str,
    /// C6 resets since boot.
    pub resets: u32,
}

/// Wire: wifi u8, rssi i8 (dBm, 0 when not connected), has_ip bool. `has_ip` is reserved and always false: the kernel runs
/// no IP stack and cannot know (#770). Addresses are the net service's (`svc::net` INFO and ADDRS); a consumer that wants
/// "connected and addressed" asks it (Status does).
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
    Log {
        level: Level,
        text: &'a str,
    },
    SysInfo,
    Health,
    SettingGet {
        key: &'a str,
    },
    SettingSet {
        key: &'a str,
        value: &'a [u8],
    },
    Power {
        op: PowerOp,
    },
    UpdateStatus,
    Update {
        op: UpdateOp,
    },
    C6Status,
    NetStatus,
    RadioStatus,
    TimeGet,
    TimeSet {
        utc_us: u64,
        source: TimeSource,
        uncertainty_us: u64,
    },
    /// `report` is `SyncOutcome::None` for a plain read; anything else is a report and needs `cap::TIME_SET`.
    TimeSync {
        report: SyncOutcome,
    },
    WifiScan,
    WifiStatus,
    WifiAp {
        index: u8,
    },
    WifiJoin {
        ssid: &'a [u8],
        psk: Psk<'a>,
    },
    WifiLeave,
    WifiSaved {
        index: u8,
    },
    WifiForget {
        ssid: &'a [u8],
    },
    WifiJoinSaved {
        ssid: &'a [u8],
    },
    UpdaterStatus,
    UpdaterInstall(updater::Install<'a>),
    UpdaterAbort,
    PkgInstall {
        id: &'a str,
    },
    PkgStatus,
    Publishers {
        index: u8,
    },
    PublisherRevoke {
        id: [u8; pkginstall::ID_LEN],
    },
    NotifySet {
        count: u16,
    },
    NotifyGet {
        index: u8,
    },
    /// The history from byte `offset` since boot; an offset the ring no longer holds starts at its oldest byte.
    LogRead {
        offset: u32,
    },
    LockState,
    ScreenState,
    /// `pid`: whose name to answer (0: nobody's). `unread`: whether any kept notice is unread, for the status LED.
    AlertState {
        pid: u32,
        unread: bool,
    },
    AppRemove {
        id: &'a str,
    },
}

impl<'a> Request<'a> {
    #[inline(always)]
    fn op_of(&self) -> u16 {
        match self {
            Request::UpdaterStatus => op::UPDATER_STATUS,
            Request::UpdaterInstall(_) => op::UPDATER_INSTALL,
            Request::UpdaterAbort => op::UPDATER_ABORT,
            Request::PkgInstall { .. } => op::PKG_INSTALL,
            Request::PkgStatus => op::PKG_STATUS,
            Request::Publishers { .. } => op::PUBLISHERS,
            Request::PublisherRevoke { .. } => op::PUBLISHER_REVOKE,
            Request::NotifySet { .. } => op::NOTIFY_SET,
            Request::NotifyGet { .. } => op::NOTIFY_GET,
            Request::LogRead { .. } => op::LOG_READ,
            Request::LockState => op::LOCK_STATE,
            Request::ScreenState => op::SCREEN_STATE,
            Request::AlertState { .. } => op::ALERT_STATE,
            Request::AppRemove { .. } => op::APP_REMOVE,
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
            Request::TimeSync { .. } => op::TIME_SYNC,
            Request::WifiScan => op::WIFI_SCAN,
            Request::WifiStatus => op::WIFI_STATUS,
            Request::WifiAp { .. } => op::WIFI_AP,
            Request::WifiJoin { .. } => op::WIFI_JOIN,
            Request::WifiLeave => op::WIFI_LEAVE,
            Request::WifiSaved { .. } => op::WIFI_SAVED,
            Request::WifiForget { .. } => op::WIFI_FORGET,
            Request::WifiJoinSaved { .. } => op::WIFI_JOIN_SAVED,
        }
    }
    #[inline(always)]
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::UpdaterStatus | Request::UpdaterAbort | Request::PkgStatus => Ok(()),
            Request::LockState | Request::ScreenState => Ok(()),
            Request::AlertState { pid, unread } => {
                w.u32(pid)?;
                w.bool(unread)
            }
            Request::PkgInstall { id } | Request::AppRemove { id } => w.str(id, crate::svc::proc::NAME_MAX),
            Request::Publishers { index } => w.u8(index),
            Request::PublisherRevoke { id } => w.raw(&id),
            Request::NotifySet { count } => w.u16(count),
            Request::NotifyGet { index } => w.u8(index),
            Request::LogRead { offset } => w.u32(offset),
            Request::UpdaterInstall(i) => i.put(w),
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
            Request::WifiScan | Request::WifiStatus | Request::WifiLeave => Ok(()),
            Request::WifiAp { index } | Request::WifiSaved { index } => w.u8(index),
            Request::WifiForget { ssid } | Request::WifiJoinSaved { ssid } => w.bytes(ssid, WIFI_SSID_MAX),
            Request::WifiJoin { ssid, psk } => {
                w.bytes(ssid, WIFI_SSID_MAX)?;
                w.bytes(psk.0, WIFI_PSK_MAX)
            }
            Request::TimeSync { report } => report.put(w),
            Request::TimeSet { utc_us, source, uncertainty_us } => {
                w.u64(utc_us)?;
                source.put(w)?;
                w.u64(uncertainty_us)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::UPDATER_STATUS => Request::UpdaterStatus,
            op::UPDATER_INSTALL => Request::UpdaterInstall(updater::Install::get(r)?),
            op::UPDATER_ABORT => Request::UpdaterAbort,
            op::PKG_INSTALL => Request::PkgInstall { id: r.str(crate::svc::proc::NAME_MAX)? },
            op::PKG_STATUS => Request::PkgStatus,
            op::PUBLISHERS => Request::Publishers { index: r.u8()? },
            op::LOG_READ => Request::LogRead { offset: r.u32()? },
            op::LOCK_STATE => Request::LockState,
            op::SCREEN_STATE => Request::ScreenState,
            op::ALERT_STATE => Request::AlertState { pid: r.u32()?, unread: r.bool()? },
            op::APP_REMOVE => Request::AppRemove { id: r.str(crate::svc::proc::NAME_MAX)? },
            op::PUBLISHER_REVOKE => {
                let mut id = [0u8; pkginstall::ID_LEN];
                id.copy_from_slice(r.raw(pkginstall::ID_LEN)?);
                Request::PublisherRevoke { id }
            }
            op::NOTIFY_SET => Request::NotifySet { count: r.u16()? },
            op::NOTIFY_GET => Request::NotifyGet { index: r.u8()? },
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
            op::TIME_SYNC => Request::TimeSync { report: SyncOutcome::get(r)? },
            op::TIME_SET => {
                Request::TimeSet { utc_us: r.u64()?, source: TimeSource::get(r)?, uncertainty_us: r.u64()? }
            }
            op::WIFI_SCAN => Request::WifiScan,
            op::WIFI_STATUS => Request::WifiStatus,
            op::WIFI_AP => Request::WifiAp { index: r.u8()? },
            op::WIFI_JOIN => Request::WifiJoin { ssid: r.bytes(WIFI_SSID_MAX)?, psk: Psk(r.bytes(WIFI_PSK_MAX)?) },
            op::WIFI_LEAVE => Request::WifiLeave,
            op::WIFI_SAVED => Request::WifiSaved { index: r.u8()? },
            op::WIFI_FORGET => Request::WifiForget { ssid: r.bytes(WIFI_SSID_MAX)? },
            op::WIFI_JOIN_SAVED => Request::WifiJoinSaved { ssid: r.bytes(WIFI_SSID_MAX)? },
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
    TimeSync(SyncInfo),
    /// WIFI_SCAN was taken: the answer is `WifiStatus::scan` and WIFI_AP.
    WifiScanAsked,
    Wifi(WifiStatus),
    WifiAp(WifiAp<'a>),
    /// WIFI_JOIN was taken (the station reports through WIFI_STATUS) and WIFI_LEAVE was done.
    WifiJoined,
    WifiLeft,
    /// WIFI_SAVED: network `index` of the saved list.
    WifiSaved {
        ssid: &'a [u8],
        active: bool,
    },
    WifiForgotten,
    WifiJoinedSaved,
    UpdaterStatus(updater::Status<'a>),
    /// INSTALL was accepted: the progress is in STATUS.
    UpdaterAccepted,
    UpdaterAborted,
    PkgAccepted,
    PkgStatus(pkginstall::PkgStatus<'a>),
    Publisher(pkginstall::Publisher),
    PublisherRevoked,
    NotifySet,
    Notice(Notice),
    /// LOG_READ: `data` starts at byte index `at` of the history; `total` bytes were written since boot, so the
    /// reader is caught up when `at + data.len() == total`.
    LogChunk {
        at: u32,
        total: u32,
        data: &'a [u8],
    },
    /// LOCK_STATE: the pocket lock is on, and the unlocking hold's progress, 0 to 100.
    Lock {
        locked: bool,
        progress: u8,
    },
    /// SCREEN_STATE: the pocket lock as in `Lock`, and the clock screensaver is on.
    Screen {
        locked: bool,
        progress: u8,
        saver: bool,
    },
    /// ALERT_STATE. `clear`: a banner may show now (no lock cover, no clock, no open trust question, the screen is lit).
    /// `name`: the process asked about as the kernel knows it, empty when it knows none.
    Alert {
        clear: bool,
        name: &'a str,
    },
    /// APP_REMOVE: the app is gone.
    AppRemoved,
}

impl<'a> Reply<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::UpdaterStatus(_) => op::UPDATER_STATUS,
            Reply::UpdaterAccepted => op::UPDATER_INSTALL,
            Reply::UpdaterAborted => op::UPDATER_ABORT,
            Reply::PkgAccepted => op::PKG_INSTALL,
            Reply::PkgStatus(_) => op::PKG_STATUS,
            Reply::Publisher(_) => op::PUBLISHERS,
            Reply::PublisherRevoked => op::PUBLISHER_REVOKE,
            Reply::NotifySet => op::NOTIFY_SET,
            Reply::Notice(_) => op::NOTIFY_GET,
            Reply::LogChunk { .. } => op::LOG_READ,
            Reply::Lock { .. } => op::LOCK_STATE,
            Reply::Screen { .. } => op::SCREEN_STATE,
            Reply::Alert { .. } => op::ALERT_STATE,
            Reply::AppRemoved => op::APP_REMOVE,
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
            Reply::TimeSync(_) => op::TIME_SYNC,
            Reply::WifiScanAsked => op::WIFI_SCAN,
            Reply::Wifi(_) => op::WIFI_STATUS,
            Reply::WifiAp(_) => op::WIFI_AP,
            Reply::WifiJoined => op::WIFI_JOIN,
            Reply::WifiLeft => op::WIFI_LEAVE,
            Reply::WifiSaved { .. } => op::WIFI_SAVED,
            Reply::WifiForgotten => op::WIFI_FORGET,
            Reply::WifiJoinedSaved => op::WIFI_JOIN_SAVED,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::UpdaterAccepted | Reply::UpdaterAborted => Ok(()),
            Reply::PkgAccepted | Reply::PublisherRevoked | Reply::NotifySet | Reply::AppRemoved => Ok(()),
            Reply::Notice(n) => {
                w.u32(n.pid)?;
                w.u16(n.count)
            }
            Reply::PkgStatus(s) => s.put(w),
            Reply::Publisher(p) => p.put(w),
            Reply::Lock { locked, progress } => {
                w.bool(locked)?;
                w.u8(progress)
            }
            Reply::Screen { locked, progress, saver } => {
                w.bool(locked)?;
                w.u8(progress)?;
                w.bool(saver)
            }
            Reply::Alert { clear, name } => {
                w.bool(clear)?;
                w.str(name, crate::svc::proc::NAME_MAX)
            }
            Reply::LogChunk { at, total, data } => {
                w.u32(at)?;
                w.u32(total)?;
                w.bytes(data, LOG_CHUNK)
            }
            Reply::UpdaterStatus(s) => s.put(w),
            Reply::Logged | Reply::SettingSet | Reply::PowerAccepted | Reply::UpdateAccepted => Ok(()),
            Reply::WifiScanAsked | Reply::WifiJoined | Reply::WifiLeft => Ok(()),
            Reply::WifiForgotten | Reply::WifiJoinedSaved => Ok(()),
            Reply::WifiSaved { ssid, active } => {
                w.bytes(ssid, WIFI_SSID_MAX)?;
                w.bool(active)
            }
            Reply::Wifi(s) => {
                s.sta.put(w)?;
                s.fail.put(w)?;
                w.bool(s.halted)?;
                w.bool(s.wanted)?;
                w.i8(s.rssi)?;
                w.u8(s.channel)?;
                s.scan.put(w)?;
                w.u8(s.scan_count)
            }
            Reply::WifiAp(a) => {
                w.bytes(a.ssid, WIFI_SSID_MAX)?;
                w.i8(a.rssi)?;
                w.u8(a.channel)?;
                a.auth.put(w)
            }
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
            Reply::TimeSync(i) => {
                i.outcome.put(w)?;
                w.u32(i.age_s)
            }
            Reply::Time(t) | Reply::TimeSet(t) => {
                t.state.put(w)?;
                t.source.put(w)?;
                w.u64(t.utc_us)?;
                w.u64(t.uncertainty_us)
            }
        }
    }
    #[inline(always)]
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::UPDATER_STATUS => Reply::UpdaterStatus(updater::Status::get(r)?),
            op::UPDATER_INSTALL => Reply::UpdaterAccepted,
            op::UPDATER_ABORT => Reply::UpdaterAborted,
            op::PKG_INSTALL => Reply::PkgAccepted,
            op::PKG_STATUS => Reply::PkgStatus(pkginstall::PkgStatus::get(r)?),
            op::PUBLISHERS => Reply::Publisher(pkginstall::Publisher::get(r)?),
            op::PUBLISHER_REVOKE => Reply::PublisherRevoked,
            op::NOTIFY_SET => Reply::NotifySet,
            op::NOTIFY_GET => Reply::Notice(Notice { pid: r.u32()?, count: r.u16()? }),
            op::LOCK_STATE => Reply::Lock { locked: r.bool()?, progress: r.u8()? },
            op::SCREEN_STATE => Reply::Screen { locked: r.bool()?, progress: r.u8()?, saver: r.bool()? },
            op::APP_REMOVE => Reply::AppRemoved,
            op::ALERT_STATE => Reply::Alert { clear: r.bool()?, name: r.str(crate::svc::proc::NAME_MAX)? },
            op::LOG_READ => Reply::LogChunk { at: r.u32()?, total: r.u32()?, data: r.bytes(LOG_CHUNK)? },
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
            op::TIME_SYNC => Reply::TimeSync(SyncInfo { outcome: SyncOutcome::get(r)?, age_s: r.u32()? }),
            op::WIFI_SCAN => Reply::WifiScanAsked,
            op::WIFI_STATUS => Reply::Wifi(WifiStatus {
                sta: WifiSta::get(r)?,
                fail: WifiFail::get(r)?,
                halted: r.bool()?,
                wanted: r.bool()?,
                rssi: r.i8()?,
                channel: r.u8()?,
                scan: ScanState::get(r)?,
                scan_count: r.u8()?,
            }),
            op::WIFI_AP => Reply::WifiAp(WifiAp {
                ssid: r.bytes(WIFI_SSID_MAX)?,
                rssi: r.i8()?,
                channel: r.u8()?,
                auth: WifiAuth::get(r)?,
            }),
            op::WIFI_JOIN => Reply::WifiJoined,
            op::WIFI_LEAVE => Reply::WifiLeft,
            op::WIFI_SAVED => Reply::WifiSaved { ssid: r.bytes(WIFI_SSID_MAX)?, active: r.bool()? },
            op::WIFI_FORGET => Reply::WifiForgotten,
            op::WIFI_JOIN_SAVED => Reply::WifiJoinedSaved,
            _ => return Err(WireError::UnknownOp),
        })
    }
}

fn get_time(r: &mut Reader<'_>) -> WireResult<TimeInfo> {
    Ok(TimeInfo { state: ClockState::get(r)?, source: TimeSource::get(r)?, utc_us: r.u64()?, uncertainty_us: r.u64()? })
}
payload!(Reply<'a>, id::SYSTEM, VERSION_MIN, VERSION, Kind::Reply);

/// The reply to SETTING_GET (`Some(value)`) or SETTING_SET (`None`), or its error status. For a caller that only asks
/// about settings: `msg::decode::<Reply>` carries every reply's layout (3.9 KB of the kernel's cold code, #944). It
/// agrees with that on every setting reply and refuses any other one.
// inline: the code lands in the caller's section (the kernel's cold one), not in its resident text
#[inline(always)]
pub fn setting_reply(buf: &[u8]) -> WireResult<Result<Option<&[u8]>, i32>> {
    let h = Header::peek(buf)?;
    if h.service != id::SYSTEM || h.kind != Kind::Reply {
        return Err(WireError::Header);
    }
    if !(VERSION_MIN..=VERSION).contains(&h.version) {
        return Err(WireError::Version);
    }
    if h.status != 0 {
        return Ok(Err(h.status));
    }
    let mut r = Reader::new(&buf[HEADER_LEN..]);
    let value = match h.op {
        op::SETTING_GET => Some(r.bytes(VALUE_MAX)?),
        op::SETTING_SET => None,
        _ => return Err(WireError::UnknownOp),
    };
    r.finish()?;
    Ok(Ok(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{encode, MSG_MAX};
    use crate::testkit::check_payload;

    /// What the full decoder says of a setting reply, in `setting_reply`'s terms.
    fn by_decode(buf: &[u8]) -> Result<Option<&[u8]>, i32> {
        match crate::msg::decode::<Reply>(buf).unwrap().1 {
            Ok(Reply::Setting { value }) => Ok(Some(value)),
            Ok(Reply::SettingSet) => Ok(None),
            Ok(other) => panic!("not a setting reply: {other:?}"),
            Err(e) => Err(e),
        }
    }

    #[test]
    fn setting_reply_agrees_with_the_full_decode() {
        let mut buf = [0u8; MSG_MAX];
        let full = [7u8; VALUE_MAX];
        let replies = [
            Reply::Setting { value: b"" },
            Reply::Setting { value: b"80" },
            Reply::Setting { value: &full },
            Reply::SettingSet,
        ];
        for reply in replies {
            let n = encode(&reply, 1, &mut buf).unwrap();
            assert_eq!(setting_reply(&buf[..n]), Ok(by_decode(&buf[..n])), "{reply:?}");
        }
        let mut errors = 0;
        for op in [op::SETTING_GET, op::SETTING_SET] {
            let req =
                Header { service: id::SYSTEM, version: VERSION, kind: Kind::Request, op, len: 0, txn: 1, status: 0 };
            for code in (-4096isize..0).filter(|&c| crate::err::is_code(c)) {
                let n = crate::msg::encode_error(&req, code, &mut buf).unwrap();
                assert_eq!(setting_reply(&buf[..n]), Ok(by_decode(&buf[..n])), "op {op} code {code}");
                errors += 1;
            }
        }
        assert!(errors > 0);
    }

    #[test]
    fn setting_reply_refuses_short_and_wrong_replies() {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Reply::Setting { value: b"80" }, 1, &mut buf).unwrap();
        for cut in 0..n {
            assert!(setting_reply(&buf[..cut]).is_err(), "cut at {cut}");
        }
        assert!(setting_reply(&buf[..n + 1]).is_err(), "a trailing byte");
        let n = encode(&Reply::Logged, 1, &mut buf).unwrap();
        assert_eq!(setting_reply(&buf[..n]), Err(WireError::UnknownOp));
        let n = encode(&Request::SettingGet { key: "k" }, 1, &mut buf).unwrap();
        assert_eq!(setting_reply(&buf[..n]), Err(WireError::Header), "a request is no reply");
        let n = encode(&Reply::SettingSet, 1, &mut buf).unwrap();
        buf[0] ^= 1; // another service
        assert_eq!(setting_reply(&buf[..n]), Err(WireError::Header));
        buf[0] ^= 1;
        buf[2] = VERSION + 1;
        assert_eq!(setting_reply(&buf[..n]), Err(WireError::Version));
    }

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
                Request::TimeSync { report: SyncOutcome::None },
                Request::TimeSync { report: SyncOutcome::Failed },
                Request::WifiScan,
                Request::WifiStatus,
                Request::WifiAp { index: 7 },
                Request::WifiJoin { ssid: b"lab", psk: Psk(b"correct horse") },
                Request::WifiLeave,
                Request::WifiSaved { index: 3 },
                Request::WifiForget { ssid: b"lab" },
                Request::WifiJoinSaved { ssid: b"lab" },
            ]
        );
        assert!((op::LOG..=op::TIME_SYNC).all(|o| ops[o as usize]));
    }

    /// #640: the updater's ops (23..=25) round-trip and are told apart from the rest; the mutating two need `cap::UPDATE`.
    #[test]
    fn the_updater_ops_round_trip_and_need_the_update_cap() {
        let ins = updater::Install { manifest: "/u/m.sig", image: "/u/p4.bin", c6: "/u/c6.bin" };
        let ops =
            check_payload!(Request, &[Request::UpdaterStatus, Request::UpdaterInstall(ins), Request::UpdaterAbort]);
        assert!((op::UPDATER_STATUS..=op::UPDATER_ABORT).all(|o| ops[o as usize]));
        let st = updater::Status {
            phase: updater::Phase::Staged,
            slot: 0,
            version: 3,
            running: updater::SlotState::Good,
            other: updater::SlotState::Trial,
            preferred: 1,
            c6_fw: 0xAB,
            progress: 1000,
            reason: "",
        };
        let ops = check_payload!(Reply, &[Reply::UpdaterStatus(st), Reply::UpdaterAccepted, Reply::UpdaterAborted]);
        assert!((op::UPDATER_STATUS..=op::UPDATER_ABORT).all(|o| ops[o as usize]));
        use crate::manifest::{cap, op_needs};
        assert_eq!(op_needs(id::SYSTEM, op::UPDATER_STATUS), 0);
        assert_eq!(op_needs(id::SYSTEM, op::UPDATER_INSTALL), cap::UPDATE);
        assert_eq!(op_needs(id::SYSTEM, op::UPDATER_ABORT), cap::UPDATE);
        assert_eq!(cap::SD_CEILING & cap::UPDATE, 0, "an SD app can never hold it");
        assert_eq!(op::UPDATER_STATUS, op::WIFI_JOIN_SAVED + 2, "op 22 stays free");
    }

    #[test]
    fn the_notice_ops_round_trip_with_their_caps_and_sit_after_the_package_ops() {
        let ops = check_payload!(Request, &[Request::NotifySet { count: 7 }, Request::NotifyGet { index: 3 }]);
        assert!(ops[op::NOTIFY_SET as usize] && ops[op::NOTIFY_GET as usize]);
        let ops = check_payload!(Reply, &[Reply::NotifySet, Reply::Notice(Notice { pid: 0x0101_0007, count: 65535 })]);
        assert!(ops[op::NOTIFY_SET as usize] && ops[op::NOTIFY_GET as usize]);
        assert_eq!((op::NOTIFY_SET, op::NOTIFY_GET), (op::PUBLISHER_REVOKE + 1, op::PUBLISHER_REVOKE + 2));
        use crate::manifest::{cap, op_needs};
        assert_eq!(op_needs(id::SYSTEM, op::NOTIFY_SET), cap::BACKGROUND);
        assert_eq!(op_needs(id::SYSTEM, op::NOTIFY_GET), cap::SHELL);
        assert_eq!(cap::SD_CEILING & cap::SHELL, 0, "an SD app is never the one that reads them");
    }

    #[test]
    fn the_package_ops_round_trip_and_nothing_confirms() {
        let ops = check_payload!(
            Request,
            &[
                Request::PkgInstall { id: "tetris" },
                Request::PkgStatus,
                Request::Publishers { index: 1 },
                Request::PublisherRevoke { id: [7; 8] }
            ]
        );
        assert!((op::PKG_INSTALL..=op::PUBLISHER_REVOKE).all(|o| ops[o as usize]));
        let st = pkginstall::PkgStatus {
            phase: pkginstall::Phase::Asking,
            reason: "",
            publisher: [1; 8],
            title: "T",
            version: "1",
            caps: 4,
            question: pkginstall::Question::MoreRights,
            heap: 1,
            shm: 2,
            services: 3,
        };
        let ops = check_payload!(
            Reply,
            &[
                Reply::PkgAccepted,
                Reply::PkgStatus(st),
                Reply::Publisher(pkginstall::Publisher { count: 1, id: Some([1; 8]) }),
                Reply::PublisherRevoked
            ]
        );
        assert!((op::PKG_INSTALL..=op::PUBLISHER_REVOKE).all(|o| ops[o as usize]));
        use crate::manifest::{cap, op_needs};
        assert_eq!(op_needs(id::SYSTEM, op::PKG_INSTALL), cap::UPDATE);
        assert_eq!(op_needs(id::SYSTEM, op::PUBLISHER_REVOKE), cap::SETTINGS_WRITE);
        assert_eq!((op_needs(id::SYSTEM, op::PKG_STATUS), op_needs(id::SYSTEM, op::PUBLISHERS)), (0, 0));
        // the last op is the revoke: no op after it adds or confirms a publisher
        assert_eq!(op::PUBLISHER_REVOKE, op::PKG_INSTALL + 3);
    }

    #[test]
    fn the_app_remove_op_round_trips_and_needs_the_right_to_change_apps() {
        let ops = check_payload!(Request, &[Request::AppRemove { id: "tetris" }]);
        assert!(ops[op::APP_REMOVE as usize]);
        let ops = check_payload!(Reply, &[Reply::AppRemoved]);
        assert!(ops[op::APP_REMOVE as usize]);
        use crate::manifest::{cap, op_needs};
        assert_eq!(op_needs(id::SYSTEM, op::APP_REMOVE), cap::UPDATE);
        assert_eq!(op::APP_REMOVE, op::ALERT_STATE + 1);
    }

    #[test]
    fn the_lock_state_op_round_trips_and_needs_no_cap() {
        let ops = check_payload!(Request, &[Request::LockState]);
        assert!(ops[op::LOCK_STATE as usize]);
        let ops = check_payload!(
            Reply,
            &[Reply::Lock { locked: true, progress: 40 }, Reply::Lock { locked: false, progress: 0 }]
        );
        assert!(ops[op::LOCK_STATE as usize]);
        assert_eq!(crate::manifest::op_needs(id::SYSTEM, op::LOCK_STATE), 0);
    }

    #[test]
    fn the_screen_state_op_round_trips_and_needs_no_cap() {
        let ops = check_payload!(Request, &[Request::ScreenState]);
        assert!(ops[op::SCREEN_STATE as usize]);
        let ops = check_payload!(
            Reply,
            &[
                Reply::Screen { locked: true, progress: 40, saver: false },
                Reply::Screen { locked: false, progress: 0, saver: true }
            ]
        );
        assert!(ops[op::SCREEN_STATE as usize]);
        assert_eq!(crate::manifest::op_needs(id::SYSTEM, op::SCREEN_STATE), 0);
    }

    #[test]
    fn the_log_read_op_round_trips_and_needs_its_cap() {
        let ops = check_payload!(Request, &[Request::LogRead { offset: 0 }, Request::LogRead { offset: u32::MAX }]);
        assert!(ops[op::LOG_READ as usize]);
        let ops = check_payload!(
            Reply,
            &[Reply::LogChunk { at: 7, total: 9, data: b"hi" }, Reply::LogChunk { at: 0, total: 0, data: b"" }]
        );
        assert!(ops[op::LOG_READ as usize]);
        use crate::manifest::{cap, op_needs};
        assert_eq!(op_needs(id::SYSTEM, op::LOG_READ), cap::LOGS);
        assert_eq!(cap::SD_CEILING & cap::LOGS, 0, "an SD app never reads the kernel's log");
        // a chunk over the bound is refused on the wire
        let big = [0u8; LOG_CHUNK + 1];
        let mut buf = [0u8; 400];
        assert!(crate::msg::encode_at(&Reply::LogChunk { at: 0, total: 0, data: &big }, 1, 1, &mut buf).is_err());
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
                Reply::TimeSync(SyncInfo { outcome: SyncOutcome::Set, age_s: 90 }),
                Reply::TimeSync(SyncInfo { outcome: SyncOutcome::None, age_s: u32::MAX }),
                Reply::WifiScanAsked,
                Reply::Wifi(WifiStatus {
                    sta: WifiSta::Retry,
                    fail: WifiFail::Auth,
                    halted: true,
                    wanted: false,
                    rssi: -70,
                    channel: 6,
                    scan: ScanState::Done,
                    scan_count: 12,
                }),
                Reply::WifiAp(WifiAp { ssid: b"lab", rssi: -55, channel: 11, auth: WifiAuth::Wpa2Wpa3 }),
                Reply::WifiAp(WifiAp { ssid: b"", rssi: -90, channel: 1, auth: WifiAuth::Open }),
                Reply::WifiJoined,
                Reply::WifiLeft,
                Reply::WifiSaved { ssid: b"lab", active: true },
                Reply::WifiForgotten,
                Reply::WifiJoinedSaved,
            ]
        );
        assert!((op::LOG..=op::TIME_SYNC).all(|o| ops[o as usize]));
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

    #[test]
    fn wifi_creds_follow_the_802_11i_rules() {
        assert!(wifi_creds_ok(b"lab", b""));
        assert!(wifi_creds_ok(b"lab", b"12345678"));
        assert!(wifi_creds_ok(&[b'x'; 32], &[b'p'; 63]));
        assert!(wifi_creds_ok(b"lab", &[b'a'; 64]));
        assert!(!wifi_creds_ok(b"", b"12345678"));
        assert!(!wifi_creds_ok(&[b'x'; 33], b""));
        assert!(!wifi_creds_ok(b"lab", b"1234567"));
        assert!(!wifi_creds_ok(b"lab", &[b'g'; 64]));
        assert!(!wifi_creds_ok(b"lab", &[b'a'; 65]));
    }

    #[test]
    fn a_psk_never_prints() {
        let r = Request::WifiJoin { ssid: b"lab", psk: Psk(b"correct horse") };
        let text = std::format!("{r:?}");
        assert!(!text.contains("horse") && text.contains("13 B"), "{text}");
    }

    #[test]
    fn wifi_join_rejects_long_fields() {
        let mut buf = [0u8; MSG_MAX];
        let long = [b'a'; WIFI_PSK_MAX + 1];
        assert_eq!(encode(&Request::WifiJoin { ssid: b"lab", psk: Psk(&long) }, 1, &mut buf), Err(WireError::TooLong));
        assert_eq!(
            encode(&Request::WifiJoin { ssid: &long[..WIFI_SSID_MAX + 1], psk: Psk(b"") }, 1, &mut buf),
            Err(WireError::TooLong)
        );
    }

    #[test]
    fn the_alert_state_round_trips_and_is_for_the_keeper_of_the_notices() {
        use crate::manifest::{cap, op_needs};
        let ops = check_payload!(Request, &[Request::AlertState { pid: 0x0101_0007, unread: true }]);
        assert!(ops[op::ALERT_STATE as usize]);
        let ops = check_payload!(
            Reply,
            &[Reply::Alert { clear: true, name: "lichen-meshcore" }, Reply::Alert { clear: false, name: "" }]
        );
        assert!(ops[op::ALERT_STATE as usize]);
        assert_eq!(op::ALERT_STATE, op::SCREEN_STATE + 1);
        assert_eq!(cap::NOTICES, cap::LORA_CONFIG << 1);
        assert_eq!(op_needs(id::SYSTEM, op::ALERT_STATE), cap::NOTICES);
        assert_eq!((key_class("ui.alerts"), key_class("ui.alert_text")), (KeyClass::Public, KeyClass::Public));
    }
}
