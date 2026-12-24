//! The system service on the IPC router (#757, `svc::id::SYSTEM`, protocol `svc::system`): settings, system
//! information, health, the C6's state, the log and power. Hardware-free: the kernel's `Host` supplies the numbers, the
//! flash window over sysdata's `SETTINGS` place and the actions; the tests a RAM model.
//!
//! Every request passes `manifest::permits` against the caller's kernel-attested caps (`ConnInfo.caps`, from the
//! origin's grant) before anything else, so a core app and an SD app reach this through the same ABI and differ only
//! in what their origin allows: SETTING_SET needs SETTINGS_WRITE and a secret key's GET SETTINGS_READ_SECRET, both
//! outside the SD ceiling; POWER needs POWER. Radio keys (`radio.*`) are read-only for every caller, except the owner's
//! three switches (#952, `radios`), which take `0` or `1` and nothing else.
//!
//! TIME_GET (any caller) and TIME_SET (needs TIME_SET) are the wall clock (#764, `clock`); the clock is unknown until
//! a set and its monotonic input is `Host::mono_us`.
//!
//! POWER answers before the badge acts (`Reply::PowerAccepted`): `Host::power` only books the op, and the kernel acts
//! on it in a later serve pass, once the reply is out. NET_STATUS answers what `Host::net` knows (#770: the C6
//! station's state; ENOTSUP in a kernel without the C6 link), RADIO_STATUS what `Host::radio` knows. Ops without a server yet (update,
//! sleep) are ENOTSUP. The settings store opens at its first use; a failed open is retried at the next.
use crate::clock::{Clock, ClockError};
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use crate::logsafe::{self, Limiter, Verdict};
use crate::notices::Notices;
use crate::radios::{self, Switches};
use crate::settings::{self, Settings};
use lichen_abi::manifest;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::id;
use lichen_abi::svc::proc::NAME_MAX;
use lichen_abi::svc::system::{
    wifi_creds_ok, Health, Level, Net, PowerOp, Radio, Reply, Request, SyncInfo, SyncOutcome, SysInfo, TimeInfo,
    TimeSource, WifiAp, WifiAuth, WifiStatus, C6, RADIO_AIRPLANE, RADIO_SWITCHES, VALUE_MAX, WIFI_SSID_MAX,
};
use lichen_abi::wipe;
use lichen_abi::wire::WireError;
use lichen_abi::{err, Errno};

pub mod hub;

/// SETTING_SETs one pid may make per `SET_WINDOW_MS` (rev-757 M1): every changed value is a flash write and sooner or
/// later a sector erase that stalls core 0, so a looping app must run into EAGAIN. 8 per 10 s covers a settings form
/// saving its keys; sustained that is under one erase per second per pid.
pub const SET_BUDGET: u16 = 8;
pub const SET_WINDOW_MS: u32 = 10_000;

/// One network of the last scan, as `Host::wifi_ap` reports it (its SSID went into the caller's buffer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApRow {
    pub ssid_len: u8,
    pub rssi: i8,
    pub channel: u8,
    pub auth: WifiAuth,
}

/// What the kernel gives the service.
pub trait Host {
    type Flash: settings::Flash;
    /// The `SETTINGS` place of sysdata, offsets relative to it.
    fn flash(&mut self) -> &mut Self::Flash;
    fn sysinfo(&self) -> SysInfo<'static>;
    fn health(&self) -> Health;
    fn c6(&self) -> C6<'static>;
    /// The kernel log's history from byte `from` into `out`: the index of the first byte given, how many, and the
    /// total written since boot. `None` where the kernel keeps none (the answer is ENOTSUP).
    fn log_read(&mut self, _from: u32, _out: &mut [u8]) -> Option<(u32, usize, u32)> {
        None
    }
    /// The pocket lock: whether it is on and the unlocking hold's progress (0 to 100). `None` where the kernel has none.
    fn lock_state(&mut self) -> Option<(bool, u8)> {
        None
    }
    /// Whether the clock screensaver is on (#948). Only asked where there is a `lock_state`. `shell`: the caller holds
    /// `cap::SHELL`, so the answer reaches the one that draws the clock.
    fn saving(&mut self, _shell: bool) -> bool {
        false
    }
    /// Whether any process holds a notice now (#880): told after every change, for the status LED (#949).
    fn notices_changed(&mut self, _any: bool) {}
    /// Whether a banner may show over the screen now (ALERT_STATE, #953): nothing covers it, no trust question is open and
    /// it is lit.
    fn alert_clear(&mut self) -> bool {
        false
    }
    /// The name of process `pid` as the kernel knows it, into `out`: its length, 0 for none (a service, a process gone).
    /// EAGAIN while an app is starting where that process is or was.
    fn name_of(&mut self, _pid: u32, _out: &mut [u8; NAME_MAX]) -> Result<usize, isize> {
        Ok(0)
    }
    /// The network as NET_STATUS reports it (#770), `None` where this kernel has no Wi-Fi (the answer is ENOTSUP).
    fn net(&self) -> Option<Net> {
        None
    }
    /// The radios as RADIO_STATUS reports them (#952), `None` where this kernel has no LoRa (the answer is ENOTSUP).
    fn radio(&self) -> Option<Radio> {
        None
    }
    /// Ask the C6 for a scan (#863). EBUSY while one is asked and not answered, ENODEV without the link, ENOTSUP in a
    /// kernel without Wi-Fi.
    fn wifi_scan(&mut self) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// The station's and the scan's state; `None` where this kernel has no Wi-Fi (ENOTSUP).
    fn wifi_status(&self) -> Option<WifiStatus> {
        None
    }
    /// Network `index` of the last scan, its SSID written into `ssid`; `None` past the end.
    fn wifi_ap(&self, _index: u8, _ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<ApRow>, Errno> {
        Err(err::ENOTSUP)
    }
    /// Want this network from now on (`wifi_creds_ok` has passed): the kernel keeps the credentials in RAM for the
    /// session, joins, and sends them again at every link-up. They are wiped by `wifi_leave`.
    fn wifi_join(&mut self, _ssid: &[u8], _psk: &[u8]) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// Saved network `index` (#863), its SSID written into `ssid`: `(length, joined at link-up)`; `None` past the end. EIO
    /// when the sealed store cannot be opened.
    fn wifi_saved(&mut self, _index: u8, _ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<(u8, bool)>, Errno> {
        Err(err::ENOTSUP)
    }
    /// Delete the saved network `ssid` and leave it when it is the one joined; ENOENT when none is saved by that name.
    fn wifi_forget(&mut self, _ssid: &[u8]) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// Join the saved network `ssid` with its stored passphrase and make it the one joined at link-up; ENOENT when none.
    fn wifi_join_saved(&mut self, _ssid: &[u8]) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// Leave the network, drop the wish and wipe the credentials.
    fn wifi_leave(&mut self) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// The uptime in ms (wrapping), the rate limit's clock.
    fn now_ms(&self) -> u32;
    /// The monotonic clock in µs since boot (TIME_MONO's, 64-bit), the wall clock's input. Required: a 32-bit ms
    /// counter scaled up wraps at 49 days and would turn wall time backwards.
    fn mono_us(&self) -> u64;
    /// One line of process `pid`'s log; the service has escaped it (printable ASCII only) and rate-limited the pid.
    fn log(&mut self, pid: u32, level: Level, text: &str);
    /// Book `op` to be carried out after this reply has gone: ENOTSUP for an op the badge cannot do, EBUSY while one
    /// is booked already.
    fn power(&mut self, op: PowerOp) -> Result<(), Errno>;
    /// The P4 slot update's state and the boot record's slots (#640, UPDATER_STATUS); `None` in a kernel without the
    /// update path (ENOTSUP).
    fn updater_status(&self) -> Option<lichen_abi::svc::updater::Status<'static>> {
        None
    }
    /// Start installing the three card files (UPDATER_INSTALL). The answer is only whether it started (EBUSY while an
    /// update runs, ENODEV without the card service, EINVAL for a path the storage jobs cannot take); the manifest's
    /// verdict and everything after it arrive as the status's phase and reason.
    fn updater_install(&mut self, _i: &lichen_abi::svc::updater::Install<'_>) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// End the running install (UPDATER_ABORT); ENOENT when none runs.
    fn updater_abort(&mut self) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// Start installing app `id`'s package from the card (PKG_INSTALL): EBUSY while one runs, ENOTSUP without the
    /// card. `pid` is the caller: only it may hold the focus the answer needs. There is no host method that confirms a publisher: the kernel takes that from its own key scan.
    fn pkg_install(&mut self, _pid: u32, _id: &str) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// Remove the installed app `id` for the process `pid` (APP_REMOVE, `rmjob::RemoveJob::ask`): EINPROGRESS until it is
    /// done, ENOTSUP without the card.
    fn app_remove(&mut self, _pid: u32, _id: &str) -> Result<(), Errno> {
        Err(err::ENOTSUP)
    }
    /// The install's state, and the question while it asks (PKG_STATUS).
    fn pkg_status<'v>(
        &mut self,
        _pid: u32,
        _val: &'v mut [u8; VALUE_MAX],
    ) -> Option<lichen_abi::svc::pkginstall::PkgStatus<'v>> {
        None
    }
    /// The trusted publishers (the kernel's install job owns them); None without the install path.
    fn publishers(&self) -> Option<crate::apppkg::TrustStore> {
        None
    }
    /// Take `store` as the trusted publishers once `SystemSvc` has saved it (PUBLISHER_REVOKE).
    fn set_publishers(&mut self, _store: crate::apppkg::TrustStore) {}
    /// `key` now holds `value` in the store (empty: deleted), so its consumer can apply it at once (#825).
    fn setting_changed(&mut self, _key: &str, _value: &[u8]) {}
}

/// The keys no caller may write.
pub fn read_only(key: &str) -> bool {
    (key.starts_with("radio.") && !radios::is_switch(key)) || kernel_key(key)
}

/// The kernel's own keys (the trusted publishers, #864): no caller reads or writes them through SETTING_GET/SET, whatever
/// it holds. `SystemSvc::save_publishers` and `stored` are the only ways in.
pub fn kernel_key(key: &str) -> bool {
    key.starts_with("kernel.")
}

/// The settings key of publisher slot `i` (`i` < 8): one 32-byte key per entry (an entry holds at most `VALUE_MAX`).
const fn publisher_key(i: usize) -> [u8; 12] {
    let mut b = *b"kernel.pub.0";
    b[11] = b'0' + (i % 10) as u8;
    b
}

fn key_str(b: &[u8; 12]) -> &str {
    core::str::from_utf8(b).unwrap_or("")
}

fn store_errno(e: settings::Error) -> Errno {
    match e {
        settings::Error::BadKey => err::EINVAL,
        settings::Error::TooLong => err::E2BIG,
        settings::Error::NoSpace => err::ENOSPC,
        settings::Error::Flash | settings::Error::Verify => err::EIO,
    }
}

/// How often [`SystemSvc::radio_switches`] reads the store at most: two reads in a row must say the same.
const RADIO_READS: usize = 4;
/// The longest wait before a repair that could not be saved is tried again.
const REPAIR_RETRY_MAX_MS: u32 = 60_000;

/// How the kernel's read of the radio switches went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioRead {
    /// These are the saved switches.
    Saved,
    /// The flash did not read the same twice: the radios are off, nothing was written, read again later.
    Failed,
    /// The store is damaged: airplane mode was saved over it.
    Repaired,
    /// The store is damaged and airplane mode could not be saved: it is tried again, and before any SET.
    Unsaved,
}

impl RadioRead {
    /// When the store is read again (ms, 0: never), `last` being the delay before this read.
    #[inline]
    pub fn retry_ms(self, last: u32) -> u32 {
        match self {
            RadioRead::Failed => 1000,
            RadioRead::Unsaved => (last * 2).clamp(1000, REPAIR_RETRY_MAX_MS),
            RadioRead::Saved | RadioRead::Repaired => 0,
        }
    }
}

pub struct SystemSvc<H: Host> {
    host: H,
    store: Option<Settings>,
    limit: Limiter,
    sets: Limiter,
    /// The wall clock (#764): unknown until a TIME_SET.
    clock: Clock,
    /// How the sync process says its last attempt ended (#872), and when (monotonic µs).
    sync: Option<(SyncOutcome, u64)>,
    /// The counts background apps leave for the shell (#880).
    notices: Notices,
    /// The store is damaged and airplane mode is not saved over it yet: no other write may clean the damage away first.
    repair: bool,
    /// The keeper of the notices (#953) says one is unread.
    unread: bool,
}

impl<H: Host> SystemSvc<H> {
    pub const fn new(host: H) -> Self {
        Self {
            host,
            store: None,
            limit: Limiter::new(logsafe::BUDGET, logsafe::WINDOW_MS),
            sets: Limiter::new(SET_BUDGET, SET_WINDOW_MS),
            clock: Clock::new(),
            sync: None,
            notices: Notices::new(),
            repair: false,
            unread: false,
        }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// The wall clock, for the kernel's own users (retained evidence at boot, the sync process's source hook).
    pub fn clock(&mut self) -> &mut Clock {
        &mut self.clock
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn time_set(&mut self, utc_us: u64, source: TimeSource, uncertainty_us: u64) -> Result<TimeInfo, Errno> {
        let now = self.host.mono_us();
        self.clock.set(now, utc_us, source, uncertainty_us).map_err(|e| match e {
            ClockError::BadTime | ClockError::BadSource => err::EINVAL,
            ClockError::Outranked => err::EBUSY,
        })?;
        Ok(self.clock.read(now))
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn store(&mut self) -> Result<&mut Settings, Errno> {
        if self.store.is_none() {
            self.store = Some(Settings::open(self.host.flash()).map_err(store_errno)?);
        }
        self.store.as_mut().ok_or(err::EIO)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn setting_get(&mut self, key: &str, out: &mut [u8; VALUE_MAX]) -> Result<usize, Errno> {
        self.store()?;
        let (Some(s), h) = (self.store.as_ref(), &mut self.host) else { return Err(err::EIO) };
        s.get(h.flash(), key, out).map_err(store_errno)?.ok_or(err::ENOENT)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn setting_set(&mut self, pid: u32, key: &str, value: &[u8]) -> Result<(), Errno> {
        if read_only(key) {
            return Err(err::EROFS);
        }
        if radios::is_switch(key) && !radios::valid(value) {
            return Err(err::EINVAL);
        }
        if self.sets.check(pid, self.host.now_ms()) == Verdict::Drop {
            return Err(err::EAGAIN);
        }
        self.put(key, value)?;
        self.host.setting_changed(key, value);
        Ok(())
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn put(&mut self, key: &str, value: &[u8]) -> Result<(), Errno> {
        if self.repair {
            self.write(RADIO_AIRPLANE, b"1")?;
            self.repair = false;
        }
        self.write(key, value)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn write(&mut self, key: &str, value: &[u8]) -> Result<(), Errno> {
        self.store()?;
        let (Some(s), h) = (self.store.as_mut(), &mut self.host) else { return Err(err::EIO) };
        let r = s.set(h.flash(), key, value);
        // A flash error can leave the in-RAM index behind what the flash holds (a compaction whose header landed but
        // did not read back): reopen from the flash at the next request (rev-757 L1).
        if matches!(r, Err(settings::Error::Flash | settings::Error::Verify)) {
            self.store = None;
        }
        r.map_err(store_errno)
    }

    /// Save the trusted publishers `new` over `old`, the set the entries hold now: entry `i` holds the key in slot `i` of the
    /// store (an empty slot is a deleted entry), and only the entries whose slot changed are written. An add or a remove
    /// changes one slot, so a flash that gives out part way leaves the saved set either as it was or as it will be, never
    /// a mixture of the two. Err when the log refused.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn save_publishers(
        &mut self,
        old: &crate::apppkg::TrustStore,
        new: &crate::apppkg::TrustStore,
    ) -> Result<(), Errno> {
        for i in (0..crate::apppkg::MAX_PUBLISHERS).filter(|&i| old.slot(i) != new.slot(i)) {
            let k = new.slot(i);
            let name = publisher_key(i);
            self.put(key_str(&name), k.map_or(&[][..], |k| &k.0[..]))?;
        }
        Ok(())
    }

    /// The saved trusted publishers at boot; an unreadable or invalid entry is no publisher.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn load_publishers(&mut self) -> crate::apppkg::TrustStore {
        let mut st = crate::apppkg::TrustStore::new();
        for i in 0..crate::apppkg::MAX_PUBLISHERS {
            let mut v = [0u8; VALUE_MAX];
            let name = publisher_key(i);
            if let Some(32) = self.stored(key_str(&name), &mut v) {
                let mut k = [0u8; 32];
                k.copy_from_slice(&v[..32]);
                let _ = st.set_slot(i, crate::sigdomain::PublisherKey(k));
            }
        }
        st
    }

    /// Saves a kernel-owned value (a `kernel.` key, empty `value` deletes it): the radio preset the C6 took (#936). No caller
    /// can read or write these keys through the service; this and `stored` are the only ways in.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn save_kernel(&mut self, key: &str, value: &[u8]) -> Result<(), Errno> {
        if !kernel_key(key) {
            return Err(err::EINVAL);
        }
        self.put(key, value)
    }

    /// A stored value for the kernel's own use at boot (no caller, no caps): None when unset or unreadable.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn stored(&mut self, key: &str, out: &mut [u8; VALUE_MAX]) -> Option<usize> {
        self.setting_get(key, out).ok()
    }

    /// The saved radio switches, for the kernel (never from inside a request: it may write). A key that was never set
    /// is its fresh default. The store is read afresh until two reads in a row say the same, at most [`RADIO_READS`]
    /// times: a key compare is under no CRC, so one bad read can lose a record unnoticed. Damage that both show saves
    /// airplane mode, so that what the badge shows is what it does and no later write turns a radio on by cleaning
    /// the damage away.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn radio_switches(&mut self) -> (Switches, RadioRead) {
        let mut last = None;
        for _ in 0..RADIO_READS {
            self.store = None;
            let Ok(read) = self.read_switches() else { continue };
            if last.replace(read) != Some(read) {
                continue;
            }
            let (sw, damaged) = read;
            if !damaged {
                self.repair = false;
                return (sw, RadioRead::Saved);
            }
            self.repair = self.write(RADIO_AIRPLANE, b"1").is_err();
            let how = if self.repair { RadioRead::Unsaved } else { RadioRead::Repaired };
            return (sw.saved(RADIO_AIRPLANE, Ok(Some(b"1"))), how);
        }
        (Switches::UNREADABLE, RadioRead::Failed)
    }

    /// One read of the three switches, and whether the store is damaged.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn read_switches(&mut self) -> Result<(Switches, bool), Errno> {
        let damaged = self.store()?.damaged();
        let mut sw = Switches::FRESH;
        for key in RADIO_SWITCHES {
            let mut v = [0u8; VALUE_MAX];
            let saved = match self.setting_get(key, &mut v) {
                Ok(n) => v.get(..n),
                Err(err::ENOENT) => None,
                Err(e) => return Err(e),
            };
            sw = sw.saved(key, Ok(saved));
        }
        Ok((sw, damaged))
    }

    /// An app's line to the console: escaped, within the pid's budget (`logsafe`). A dropped line still gets
    /// `Logged`: the app has no use for the refusal and the notice reports the count.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn log(&mut self, pid: u32, level: Level, text: &str) {
        let drops = match self.limit.check(pid, self.host.now_ms()) {
            Verdict::Drop => return,
            Verdict::Pass => 0,
            Verdict::PassAfterDrops(n) => n,
        };
        if drops > 0 {
            let mut note = logsafe::Line::<32>::new();
            let _ = core::fmt::Write::write_fmt(&mut note, format_args!("{drops} lines dropped"));
            self.host.log(pid, Level::Warn, note.as_str());
        }
        self.host.log(pid, level, logsafe::escape(text).as_str());
    }

    /// One decoded request, already permitted, into its reply (`val` holds a setting's value).
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn serve<'v>(&mut self, pid: u32, req: Request<'_>, val: &'v mut [u8; VALUE_MAX]) -> Result<Reply<'v>, Errno> {
        Ok(match req {
            Request::Log { level, text } => {
                self.log(pid, level, text);
                Reply::Logged
            }
            Request::SysInfo => Reply::SysInfo(self.host.sysinfo()),
            Request::Health => Reply::Health(self.host.health()),
            Request::C6Status => Reply::C6(self.host.c6()),
            Request::LockState => {
                let (locked, progress) = self.host.lock_state().ok_or(err::ENOTSUP)?;
                Reply::Lock { locked, progress }
            }
            Request::AlertState { pid, unread } => {
                self.unread = unread;
                self.tell_unread();
                let mut name = [0u8; NAME_MAX];
                let n = if pid == 0 { 0 } else { self.host.name_of(pid, &mut name)?.min(NAME_MAX) };
                let dst = val.get_mut(..n).ok_or(err::EINVAL)?;
                dst.copy_from_slice(&name[..n]);
                Reply::Alert { clear: self.host.alert_clear(), name: core::str::from_utf8(&val[..n]).unwrap_or("") }
            }
            Request::LogRead { offset } => {
                let (at, n, total) = self.host.log_read(offset, val).ok_or(err::ENOTSUP)?;
                Reply::LogChunk { at, total, data: &val[..n] }
            }
            Request::SettingGet { key } => {
                if kernel_key(key) {
                    return Err(err::ENOENT);
                }
                let n = self.setting_get(key, val)?;
                Reply::Setting { value: &val[..n] }
            }
            Request::SettingSet { key, value } => {
                self.setting_set(pid, key, value)?;
                Reply::SettingSet
            }
            Request::Power { op } => {
                self.host.power(op)?;
                Reply::PowerAccepted
            }
            // answered in `call_inner`, which has the connection they are keyed by
            Request::NotifySet { .. } | Request::NotifyGet { .. } | Request::ScreenState => return Err(err::EINVAL),
            Request::TimeGet => Reply::Time(self.clock.read(self.host.mono_us())),
            Request::TimeSync { report } => {
                let now = self.host.mono_us();
                if report != SyncOutcome::None {
                    self.sync = Some((report, now));
                }
                Reply::TimeSync(match self.sync {
                    None => SyncInfo { outcome: SyncOutcome::None, age_s: u32::MAX },
                    Some((outcome, at)) => SyncInfo {
                        outcome,
                        age_s: (now.saturating_sub(at) / 1_000_000).min(u64::from(u32::MAX - 1)) as u32,
                    },
                })
            }
            Request::TimeSet { utc_us, source, uncertainty_us } => {
                Reply::TimeSet(self.time_set(utc_us, source, uncertainty_us)?)
            }
            Request::UpdateStatus | Request::Update { .. } => return Err(err::ENOTSUP),
            Request::NetStatus => Reply::Net(self.host.net().ok_or(err::ENOTSUP)?),
            Request::WifiScan => {
                self.host.wifi_scan()?;
                Reply::WifiScanAsked
            }
            Request::WifiStatus => Reply::Wifi(self.host.wifi_status().ok_or(err::ENOTSUP)?),
            Request::WifiAp { index } => {
                let mut ssid = [0u8; WIFI_SSID_MAX];
                let row = self.host.wifi_ap(index, &mut ssid)?.ok_or(err::ENOENT)?;
                let n = usize::from(row.ssid_len).min(WIFI_SSID_MAX);
                // `val` outlives the reply; `ssid` does not
                let dst = val.get_mut(..n).ok_or(err::EINVAL)?;
                dst.copy_from_slice(&ssid[..n]);
                Reply::WifiAp(WifiAp { ssid: &val[..n], rssi: row.rssi, channel: row.channel, auth: row.auth })
            }
            Request::WifiJoin { ssid, psk } => {
                if !wifi_creds_ok(ssid, psk.0) {
                    return Err(err::EINVAL);
                }
                self.host.wifi_join(ssid, psk.0)?;
                Reply::WifiJoined
            }
            Request::WifiLeave => {
                self.host.wifi_leave()?;
                Reply::WifiLeft
            }
            Request::WifiSaved { index } => {
                let mut ssid = [0u8; WIFI_SSID_MAX];
                let (n, active) = self.host.wifi_saved(index, &mut ssid)?.ok_or(err::ENOENT)?;
                let n = usize::from(n).min(WIFI_SSID_MAX);
                let dst = val.get_mut(..n).ok_or(err::EINVAL)?;
                dst.copy_from_slice(&ssid[..n]);
                Reply::WifiSaved { ssid: &val[..n], active }
            }
            Request::WifiForget { ssid } => {
                self.host.wifi_forget(ssid)?;
                Reply::WifiForgotten
            }
            Request::WifiJoinSaved { ssid } => {
                self.host.wifi_join_saved(ssid)?;
                Reply::WifiJoinedSaved
            }
            Request::RadioStatus => Reply::Radio(self.host.radio().ok_or(err::ENOTSUP)?),
            Request::UpdaterStatus => Reply::UpdaterStatus(self.host.updater_status().ok_or(err::ENOTSUP)?),
            Request::UpdaterInstall(i) => {
                // refuse a path no job can carry here, before the host sees it
                if [i.manifest, i.image, i.c6].iter().any(|p| crate::jobpath::path_ok(p).is_err()) {
                    return Err(err::EINVAL);
                }
                self.host.updater_install(&i)?;
                Reply::UpdaterAccepted
            }
            Request::UpdaterAbort => {
                self.host.updater_abort()?;
                Reply::UpdaterAborted
            }
            Request::PkgInstall { id } => {
                self.host.pkg_install(pid, id)?;
                Reply::PkgAccepted
            }
            Request::AppRemove { id } => {
                self.host.app_remove(pid, id)?;
                Reply::AppRemoved
            }
            Request::PkgStatus => Reply::PkgStatus(self.host.pkg_status(pid, val).ok_or(err::ENOTSUP)?),
            Request::Publishers { index } => {
                let st = self.host.publishers().ok_or(err::ENOTSUP)?;
                let id = st.keys().nth(usize::from(index)).map(crate::apppkg::publisher_id);
                Reply::Publisher(lichen_abi::svc::pkginstall::Publisher { count: st.count() as u8, id })
            }
            Request::PublisherRevoke { id } => {
                let old = self.host.publishers().ok_or(err::ENOTSUP)?;
                let mut st = old;
                if !st.remove(&id) {
                    return Err(err::ENOENT);
                }
                // saved first: a failed save leaves the publisher trusted, as the next boot would find it
                self.save_publishers(&old, &st).map_err(|_| err::EIO)?;
                self.host.set_publishers(st);
                Reply::PublisherRevoked
            }
        })
    }

    /// The status LED's word (#949): a count is held or a notice is unread.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn tell_unread(&mut self) {
        self.host.notices_changed(self.unread || !self.notices.is_empty());
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn screen_state(&mut self, shell: bool) -> Result<Reply<'static>, Errno> {
        let (locked, progress) = self.host.lock_state().ok_or(err::ENOTSUP)?;
        Ok(Reply::Screen { locked, progress, saver: self.host.saving(shell) })
    }
}

impl<H: Host> Services for SystemSvc<H> {
    fn exists(&self, service: u16) -> bool {
        service == id::SYSTEM
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        let mut join = false;
        let out = self.call_inner(c, buf, len, moved, oneway, &mut join);
        if join {
            // a passphrase came in this buffer: what the reply does not overwrite is wiped, on every path
            let keep = match out {
                SvcOut::Reply { len, .. } => (len as usize).min(MSG_MAX),
                _ => 0,
            };
            wipe(&mut buf[keep..]);
        }
        out
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        self.notices.conn_closed(c.conn);
        self.tell_unread();
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

impl<H: Host> SystemSvc<H> {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn call_inner(
        &mut self,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
        join: &mut bool,
    ) -> SvcOut {
        // Every request has a reply and the service never takes a handle: a failure hands it back to the caller.
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let mut val = [0u8; VALUE_MAX];
        let (h, reply) = {
            let (h, req) = match decode::<Request>(&buf[..len]) {
                Ok((h, Ok(r))) => (h, r),
                Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
                _ => return SvcOut::Fail(err::EINVAL),
            };
            *join = h.op == lichen_abi::svc::system::op::WIFI_JOIN;
            let key = match req {
                Request::SettingGet { key } | Request::SettingSet { key, .. } => Some(key),
                _ => None,
            };
            // a report needs TIME_SET (the sync process); reading the outcome needs nothing
            if matches!(req, Request::TimeSync { report } if report != SyncOutcome::None)
                && c.caps & lichen_abi::manifest::cap::TIME_SET == 0
            {
                return SvcOut::Fail(err::EPERM);
            }
            if let Err(e) = manifest::permits(c.caps, id::SYSTEM, h.op, key) {
                return SvcOut::Fail(e);
            }
            // the notices are keyed by the caller's kernel-attested pid and connection, which `serve` does not take
            let served = match req {
                Request::NotifySet { count } => self.notices.set(c.pid, c.conn, count).map(|()| {
                    self.tell_unread();
                    Reply::NotifySet
                }),
                Request::NotifyGet { index } => self.notices.get(index).map(Reply::Notice).ok_or(err::ENOENT),
                Request::ScreenState => self.screen_state(c.caps & manifest::cap::SHELL != 0),
                _ => self.serve(c.pid, req, &mut val),
            };
            match served {
                Ok(r) => (h, r),
                Err(e) => return SvcOut::Fail(e),
            }
        };
        match encode_at(&reply, h.version, h.txn, buf) {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(_) => SvcOut::Fail(err::EINVAL),
        }
    }
}

#[cfg(test)]
mod tests;
