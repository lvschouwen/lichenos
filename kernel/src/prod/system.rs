//! The system service's kernel side (#757): `kcore::systemsvc` behind the IPC router, with the badge as its `Host`.
//! The settings store gets a window over sysdata's `SETTINGS` place only (`sysdata::SETTINGS`), and takes the flash
//! handle per operation, so the boot's GOOD confirm (`bootstate`) still finds it free between two requests. A store
//! operation runs on core 0 inside the serve pass: an append is a page program (milliseconds), a compaction one
//! sector erase plus the live records (datasheet bound 400 ms, typical 45 ms).
//!
//! POWER: a booked op is carried out by `poll` `REBOOT_AFTER_MS` later, so the reply reaches its caller first. A reboot
//! is an RWDT system reset; a power-off runs `poweroff::drive` (the sequencer of `kcore::power`). The stronger op wins:
//! power-off replaces a booked reboot, and a reboot asked after a power-off is EBUSY (v2 #292). Sleep is ENOTSUP.
use super::poweroff;
use super::BUILD_ID;
use crate::global::Global;
use crate::kprintln;
use crate::platform::{self, hw};
use boot_core::bootstate_write::FlashWrite;
use boot_core::flash::FlashRead;
use boot_core::layout;
use core::sync::atomic::{AtomicU32, Ordering};
use lichen_abi::svc::id;
use lichen_abi::svc::system::{Health, Level, PowerOp, SysInfo, C6, NO_SLOT};
use lichen_abi::{err, Errno, ABI_VERSION};
#[cfg(feature = "blk")]
use lichen_kcore::backlight;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut, MSG_MAX};
use lichen_kcore::power::card_holds;
use lichen_kcore::sched::End;
use lichen_kcore::settings::{self, Flash};
use lichen_kcore::sysdata::SETTINGS;
use lichen_kcore::systemsvc::hub::{Entry, Shell};
use lichen_kcore::systemsvc::{Host, SystemSvc};

/// The production clock (prod::boot).
const CPU_MHZ: u16 = 360;
/// Time for a POWER reply to reach its caller before the reset.
const REBOOT_AFTER_MS: u32 = 300;

/// The settings place of sysdata, partition-relative offsets turned absolute, nothing outside it.
pub struct SettingsFlash;

impl SettingsFlash {
    fn at(offset: u32, len: usize) -> Result<u32, settings::Error> {
        let end = offset.checked_add(len as u32).ok_or(settings::Error::Flash)?;
        if end > SETTINGS.bytes() {
            return Err(settings::Error::Flash);
        }
        Ok(layout::SYSDATA.offset + SETTINGS.offset() + offset)
    }

    fn with<T>(
        f: impl FnOnce(&mut hw::flash::SpiFlash) -> Result<T, boot_core::flash::FlashError>,
    ) -> Result<T, settings::Error> {
        let mut spi = hw::flash::SpiFlash::take().ok_or(settings::Error::Flash)?;
        f(&mut spi).map_err(|_| settings::Error::Flash)
    }
}

impl Flash for SettingsFlash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), settings::Error> {
        let at = Self::at(offset, buf.len())?;
        Self::with(|f| f.read(at, buf))
    }
    fn erase(&mut self, offset: u32) -> Result<(), settings::Error> {
        let at = Self::at(offset, settings::SECTOR as usize)?;
        Self::with(|f| f.erase_sector(at))
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), settings::Error> {
        let at = Self::at(offset, data.len())?;
        Self::with(|f| f.program(at, data))
    }
}

/// The uptime in ms (wrapping, never 0) at which a booked reboot happens; 0: none booked (no 64-bit atomics here).
static REBOOT_AT_MS: AtomicU32 = AtomicU32::new(0);

fn now_ms() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
}
/// Processes ended by a fault since boot.
static FAULTS: AtomicU32 = AtomicU32::new(0);

pub struct Badge {
    flash: SettingsFlash,
}

impl Host for Badge {
    type Flash = SettingsFlash;
    fn flash(&mut self) -> &mut SettingsFlash {
        &mut self.flash
    }
    fn sysinfo(&self) -> SysInfo<'static> {
        SysInfo {
            build: BUILD_ID,
            abi: ABI_VERSION,
            uptime_us: crate::timebase::now_us(),
            cpu_mhz: CPU_MHZ,
            psram_bytes: crate::psram::stats().detected as u32,
            flash_bytes: layout::FLASH_SIZE,
            slot: crate::bootstate::booted_slot().unwrap_or(NO_SLOT),
        }
    }
    fn health(&self) -> Health {
        // Internal free and battery have no reader on v3 yet: 0 (the protocol's "no reading"). The die temperature is
        // LP_TSENS (`temp`).
        Health {
            internal_free: 0,
            psram_free: crate::psram::stats().free as u32,
            procs: crate::reaper::running() as u16,
            faults: FAULTS.load(Ordering::Relaxed),
            temp_mc: super::temp::millicelsius(),
            battery_mv: 0,
            storage_degraded: super::svc::storage_degraded(),
        }
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn lock_state(&mut self) -> Option<(bool, u8)> {
        Some(super::light::lock_state())
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn notices_changed(&mut self, any: bool) {
        super::light::unread(any);
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn saving(&mut self, shell: bool) -> bool {
        super::light::saving(shell)
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn alert_clear(&mut self) -> bool {
        !super::pkginstall::asking() && super::light::uncovered()
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn name_of(&mut self, pid: u32, out: &mut [u8; lichen_abi::svc::proc::NAME_MAX]) -> Result<usize, isize> {
        super::plaunch::app_name(pid, out)
    }
    fn log_read(&mut self, from: u32, out: &mut [u8]) -> Option<(u32, usize, u32)> {
        platform::log_history(from, out)
    }
    fn c6(&self) -> C6<'static> {
        #[cfg(feature = "c6-link")]
        return crate::c6::status();
        #[cfg(not(feature = "c6-link"))]
        C6 { state: lichen_abi::svc::system::LinkState::Off, fw: "", resets: 0 }
    }
    // Cold with the rest of the service: only the cold entry reaches it (#770).
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn net(&self) -> Option<lichen_abi::svc::system::Net> {
        Some(crate::c6::cold::wifi::net())
    }
    #[cfg(feature = "c6-mgr")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn radio(&self) -> Option<lichen_abi::svc::system::Radio> {
        Some(crate::c6::cold::lora::status())
    }
    // The Wi-Fi ops (#863), cold with the rest of the service: only the cold entry reaches them.
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_scan(&mut self) -> Result<(), Errno> {
        crate::c6::cold::wifi::scan()
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_status(&self) -> Option<lichen_abi::svc::system::WifiStatus> {
        Some(crate::c6::cold::wifi::report())
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_ap(
        &self,
        index: u8,
        ssid: &mut [u8; lichen_abi::svc::system::WIFI_SSID_MAX],
    ) -> Result<Option<lichen_kcore::systemsvc::ApRow>, Errno> {
        crate::c6::cold::wifi::ap(index, ssid)
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_join(&mut self, ssid: &[u8], psk: &[u8]) -> Result<(), Errno> {
        crate::c6::cold::wifi::join(ssid, psk)
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_leave(&mut self) -> Result<(), Errno> {
        crate::c6::cold::wifi::leave()
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_saved(
        &mut self,
        index: u8,
        ssid: &mut [u8; lichen_abi::svc::system::WIFI_SSID_MAX],
    ) -> Result<Option<(u8, bool)>, Errno> {
        crate::c6::cold::wifi::saved_name(index, ssid)
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_forget(&mut self, ssid: &[u8]) -> Result<(), Errno> {
        crate::c6::cold::wifi::forget(ssid)
    }
    #[cfg(feature = "c6-link")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn wifi_join_saved(&mut self, ssid: &[u8]) -> Result<(), Errno> {
        crate::c6::cold::wifi::join_saved(ssid)
    }
    fn now_ms(&self) -> u32 {
        now_ms()
    }
    fn mono_us(&self) -> u64 {
        crate::timebase::now_us()
    }
    fn log(&mut self, pid: u32, level: Level, text: &str) {
        kprintln!("app {pid} {level:?}: {text}");
    }
    fn setting_changed(&mut self, key: &str, value: &[u8]) {
        super::light::changed(key, value);
        #[cfg(feature = "c6-link")]
        crate::c6::cold::radios::changed(key, value);
        // the splash and the status screen follow the palette too (#926); a deleted key is the default, dark
        if key == lichen_gfx::SETTING_KEY {
            lichen_gfx::set_from_setting(Some(value));
        }
    }
    // The updater's ops (#640): the P4 slot update's state and its start from the card. Cold like the update itself.
    #[cfg(feature = "c6-mgr")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn updater_status(&self) -> Option<lichen_abi::svc::updater::Status<'static>> {
        Some(crate::p4up::status())
    }
    #[cfg(feature = "c6-mgr")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn updater_install(&mut self, i: &lichen_abi::svc::updater::Install<'_>) -> Result<(), Errno> {
        crate::p4up::start_sd(i.manifest, i.image, i.c6)
    }
    #[cfg(feature = "c6-mgr")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn updater_abort(&mut self) -> Result<(), Errno> {
        crate::p4up::abort_install()
    }
    // The app package install and its trusted publishers (#863, #864): only an image with the card has them.
    #[cfg(feature = "blk")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn pkg_install(&mut self, pid: u32, id: &str) -> Result<(), Errno> {
        super::pkginstall::begin(pid, id)
    }
    #[cfg(feature = "blk")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn app_remove(&mut self, pid: u32, id: &str) -> Result<(), Errno> {
        super::appremove::ask(pid, id)
    }
    #[cfg(feature = "blk")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn pkg_status<'v>(
        &mut self,
        pid: u32,
        val: &'v mut [u8; lichen_abi::svc::system::VALUE_MAX],
    ) -> Option<lichen_abi::svc::pkginstall::PkgStatus<'v>> {
        Some(super::pkginstall::status(pid, val))
    }
    #[cfg(feature = "blk")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn publishers(&self) -> Option<lichen_kcore::apppkg::TrustStore> {
        Some(super::pkginstall::publishers())
    }
    #[cfg(feature = "blk")]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn set_publishers(&mut self, store: lichen_kcore::apppkg::TrustStore) {
        super::pkginstall::set_publishers(store);
    }
    // Cold with the rest of the service (#842): only the cold entry reaches it.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn power(&mut self, op: PowerOp) -> Result<(), Errno> {
        if op == PowerOp::Sleep {
            return Err(err::ENOTSUP);
        }
        poweroff::book().request(op)?;
        // A reboot booked earlier keeps its time when a power-off replaces it: both wait for the reply only.
        let at = now_ms().wrapping_add(REBOOT_AFTER_MS).max(1);
        let _ = REBOOT_AT_MS.compare_exchange(0, at, Ordering::Relaxed, Ordering::Relaxed);
        Ok(())
    }
}

/// The one system service: the router reaches it through `SystemHub`, the sys-dev console through `with`, so both see
/// the same open store (two instances would each keep an index the other's writes make stale).
static SVC: Global<SystemSvc<Badge>> = Global::new(SystemSvc::new(Badge { flash: SettingsFlash }));

/// Run `f` on the service. Core 0 only (the router's hart and the console's), never re-entered: no service entry calls
/// back into the router or the console. Only the cold entry uses it (in an image without `kcold` the same body is
/// resident).
fn with<T>(f: impl FnOnce(&mut SystemSvc<Badge>) -> T) -> T {
    // SAFETY: core 0's serve loop is the only caller (the router's entries and the dev console's commands both run
    // there, outside any trap), and each borrow ends with `f`, before the next entry.
    f(unsafe { SVC.get() })
}

// The service's request handling (decode, the settings store, the clock, the log, power) is cold code (#842): one
// request per app call, far from any trap or fast path, so it lives in KCOLD and costs the resident image only this
// trampoline. NotReady (an image without the blob, a refused install) answers ENODEV, like the block service.
crate::kcold_fn!(3, __kcold_entry_3, cold_call(c: *const ConnInfo, buf: *mut [u8; MSG_MAX], len: usize, out: *mut SvcOut) -> () {
    #[cfg(feature = "blk")]
    if c.is_null() {
        return with(load_backlight);
    }
    if buf.is_null() {
        // SAFETY: `ColdEntry::closed` passes its own live `c`, valid for this call.
        return with(|s| s.closed(id::SYSTEM, unsafe { &*c }));
    }
    // SAFETY: `call` passes its own live arguments, valid for this call; core 0 alone (see `with`).
    unsafe { *out = with(|s| s.call(id::SYSTEM, &*c, &mut *buf, len, Moved::NONE, false)) }
});

/// The stored backlight settings into their consumer, once at boot.
#[cfg(feature = "blk")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn load_backlight(s: &mut SystemSvc<Badge>) {
    let mut v = [0u8; lichen_abi::svc::system::VALUE_MAX];
    for key in backlight::KEYS.into_iter().chain([lichen_kcore::led::KEY]) {
        if let Some(n) = s.stored(key, &mut v) {
            super::light::changed(key, &v[..n]);
        }
    }
    // the stored theme, for what the kernel draws (#926); none stored is dark
    if let Some(n) = s.stored(lichen_gfx::SETTING_KEY, &mut v) {
        lichen_gfx::set_from_setting(Some(&v[..n]));
    }
    // the owner's correction of the air temperature (#771)
    super::sensors::restore(|key, v| s.stored(key, v));
    // the publishers the owner confirmed on this badge, if any (#864)
    super::pkginstall::restore(s.load_publishers());
}

/// Save the trusted publishers in the settings log (the key scan's confirm, #864). False when the log refused.
#[cfg(feature = "blk")]
pub(super) fn save_publishers(
    old: &lichen_kcore::apppkg::TrustStore,
    store: &lichen_kcore::apppkg::TrustStore,
) -> bool {
    with(|s| s.save_publishers(old, store).is_ok())
}

/// A kernel-owned value from the settings log (`kernel.` keys), for the kernel's own use: None when unset or unreadable.
#[cfg(any(feature = "c6-mgr", feature = "blk"))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn stored_kernel(key: &str, out: &mut [u8; lichen_abi::svc::system::VALUE_MAX]) -> Option<usize> {
    with(|s| s.stored(key, out))
}

/// Saves a kernel-owned value in the settings log (empty deletes it). False when the log refused.
#[cfg(any(feature = "c6-mgr", feature = "blk"))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn save_kernel(key: &str, value: &[u8]) -> bool {
    with(|s| s.save_kernel(key, value).is_ok())
}

/// The saved radio switches (#952), for the link pass.
#[cfg(feature = "c6-link")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn radio_switches() -> (lichen_kcore::radios::Switches, lichen_kcore::systemsvc::RadioRead) {
    with(|s| s.radio_switches())
}

/// `load_backlight` through the cold entry (null connection: not a request). False when the cold code is not there.
#[cfg(feature = "blk")]
pub(super) fn apply_stored() -> bool {
    cold_call(core::ptr::null(), core::ptr::null_mut(), 0, core::ptr::null_mut()).is_ok()
}

/// One request on the system service (the router's and the dev console's entry), with no handle moved.
pub(crate) fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    let mut out = SvcOut::Fail(err::ENODEV);
    let _ = cold_call(c, buf, len, &mut out);
    out
}

/// The router's handle on the service (the prod hub's `Svc`, nested in `svcpair::Pair` beside the others): the
/// resident shell (`kcore::systemsvc::hub`) over the cold entry.
pub type SystemHub = Shell<ColdEntry>;
pub const SYSTEM_HUB: SystemHub = Shell(ColdEntry);

pub struct ColdEntry;

impl Entry for ColdEntry {
    fn call(&mut self, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
        call(c, buf, len)
    }
    fn closed(&mut self, c: &ConnInfo) {
        // a null buffer: the connection ended. Not ready (no blob): the service never ran, so it holds nothing.
        let _ = cold_call(c, core::ptr::null_mut(), 0, core::ptr::null_mut());
    }
}

/// Process manager: a process ended (for health's fault count).
pub(super) fn note_end(end: &End) {
    if matches!(end, End::Fault { .. }) {
        FAULTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// The thermal watch's power-off: booked by the kernel itself, due at once (there is no reply to wait for) and with
/// the sequencer's thermal backstop.
#[cfg(feature = "kcold")]
#[unsafe(link_section = ".kcold.text")]
pub(super) fn thermal_off() {
    // EBUSY: a power-off is booked already.
    let _ = poweroff::book().request(PowerOp::PowerOff);
    poweroff::set_thermal();
    REBOOT_AT_MS.store(now_ms().max(1), Ordering::Relaxed);
}

/// The serve pass: a booked op, once its reply had time to go out and the card is not programming.
pub(super) fn poll() {
    let at = REBOOT_AT_MS.load(Ordering::Relaxed);
    let late = now_ms().wrapping_sub(at);
    if at == 0 || (late as i32) < 0 || card_holds(super::blk::programming(), late) {
        return;
    }
    match poweroff::book().booked() {
        Some(PowerOp::PowerOff) => poweroff::drive(now_ms()),
        _ => {
            kprintln!("kernel: reboot asked through the system service");
            platform::flush();
            hw::rwdt::system_reset();
        }
    }
}
