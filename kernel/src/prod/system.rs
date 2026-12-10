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
use super::procmgr::APPS;
use super::BUILD_ID;
use crate::global::Global;
use crate::kprintln;
use crate::platform::{self, hw};
use boot_core::bootstate_write::FlashWrite;
use boot_core::flash::FlashRead;
use boot_core::layout;
use core::sync::atomic::{AtomicU32, Ordering};
use lichen_abi::svc::id;
use lichen_abi::svc::system::{Health, Level, LinkState, PowerOp, SysInfo, C6};
use lichen_abi::{err, Errno, ABI_VERSION};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_kcore::sched::End;
use lichen_kcore::settings::{self, Flash};
use lichen_kcore::sysdata::SETTINGS;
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
        }
    }
    fn health(&self) -> Health {
        // Internal free and battery have no reader on v3 yet: 0 (the protocol's "no reading"). The die temperature is
        // LP_TSENS (`temp`).
        Health {
            internal_free: 0,
            psram_free: crate::psram::stats().free as u32,
            procs: APPS.len() as u16,
            faults: FAULTS.load(Ordering::Relaxed),
            temp_mc: super::temp::millicelsius(),
            battery_mv: 0,
            storage_degraded: super::svc::storage_degraded(),
        }
    }
    fn c6(&self) -> C6<'static> {
        // The C6 manager (#734) is not wired into prod yet: the link is reported off.
        C6 { state: LinkState::Off, fw: "", resets: 0 }
    }
    fn now_ms(&self) -> u32 {
        now_ms()
    }
    fn log(&mut self, pid: u32, level: Level, text: &str) {
        kprintln!("app {pid} {level:?}: {text}");
    }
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
/// back into the router or the console.
pub(crate) fn with<T>(f: impl FnOnce(&mut SystemSvc<Badge>) -> T) -> T {
    // SAFETY: core 0's serve loop is the only caller (the router's entries and the dev console's commands both run
    // there, outside any trap), and each borrow ends with `f`, before the next entry.
    f(unsafe { SVC.get() })
}

/// The router's handle on the service (the prod hub's `Svc`, nested in `svcpair::Pair` beside the others).
pub struct SystemHub;

impl Services for SystemHub {
    fn exists(&self, service: u16) -> bool {
        service == id::SYSTEM
    }
    fn call(
        &mut self,
        svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        with(|s| s.call(svc, c, buf, len, moved, oneway))
    }
    fn cancel(&mut self, svc: u16, p: usize) -> Moved {
        with(|s| s.cancel(svc, p))
    }
    fn closed(&mut self, svc: u16, c: &ConnInfo) {
        with(|s| s.closed(svc, c))
    }
    fn rejected(&mut self, svc: u16, give: Moved) {
        with(|s| s.rejected(svc, give))
    }
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        with(|s| s.poll(each))
    }
}

/// Process manager: a process ended (for health's fault count).
pub(super) fn note_end(end: &End) {
    if matches!(end, End::Fault { .. }) {
        FAULTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// The serve pass: a booked op, once its reply had time to go out.
pub(super) fn poll() {
    let at = REBOOT_AT_MS.load(Ordering::Relaxed);
    if at == 0 || (now_ms().wrapping_sub(at) as i32) < 0 {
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
