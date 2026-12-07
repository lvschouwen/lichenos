//! The system service's kernel side (#757): `kcore::systemsvc` behind the IPC router, with the badge as its `Host`.
//! The settings store gets a window over sysdata's `SETTINGS` place only (`sysdata::SETTINGS`), and takes the flash
//! handle per operation, so the boot's GOOD confirm (`bootstate`) still finds it free between two requests. A store
//! operation runs on core 0 inside the serve pass: an append is a page program (milliseconds), a compaction one
//! sector erase plus the live records (datasheet bound 400 ms, typical 45 ms).
//!
//! POWER: a booked reboot is carried out by `poll` `REBOOT_AFTER_MS` later, so the reply reaches its caller first.
//! Power-off and sleep have no hardware path on v3 yet: ENOTSUP.
use super::procmgr::APPS;
use super::BUILD_ID;
use crate::kprintln;
use crate::platform::{self, hw};
use boot_core::bootstate_write::FlashWrite;
use boot_core::flash::FlashRead;
use boot_core::layout;
use core::sync::atomic::{AtomicU32, Ordering};
use lichen_abi::svc::system::{Health, Level, LinkState, PowerOp, SysInfo, C6};
use lichen_abi::{err, Errno, ABI_VERSION};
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
        // Internal free, temperature and battery have no reader on v3 yet: 0 (the protocol's "no reading").
        Health {
            internal_free: 0,
            psram_free: crate::psram::stats().free as u32,
            procs: APPS.len() as u16,
            faults: FAULTS.load(Ordering::Relaxed),
            temp_mc: 0,
            battery_mv: 0,
        }
    }
    fn c6(&self) -> C6<'static> {
        // The C6 manager (#734) is not wired into prod yet: the link is reported off.
        C6 { state: LinkState::Off, fw: "", resets: 0 }
    }
    fn log(&mut self, pid: u32, level: Level, text: &str) {
        kprintln!("app {pid} {level:?}: {text}");
    }
    fn power(&mut self, op: PowerOp) -> Result<(), Errno> {
        if op != PowerOp::Reboot {
            return Err(err::ENOTSUP);
        }
        let at = now_ms().wrapping_add(REBOOT_AFTER_MS).max(1);
        REBOOT_AT_MS.compare_exchange(0, at, Ordering::Relaxed, Ordering::Relaxed).map(|_| ()).map_err(|_| err::EBUSY)
    }
}

pub type Svc = SystemSvc<Badge>;

pub const fn new_svc() -> Svc {
    SystemSvc::new(Badge { flash: SettingsFlash })
}

/// Process manager: a process ended (for health's fault count).
pub(super) fn note_end(end: &End) {
    if matches!(end, End::Fault { .. }) {
        FAULTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// The serve pass: a booked reboot, once its reply had time to go out.
pub(super) fn poll() {
    let at = REBOOT_AT_MS.load(Ordering::Relaxed);
    if at != 0 && now_ms().wrapping_sub(at) as i32 >= 0 {
        kprintln!("kernel: reboot asked through the system service");
        platform::flush();
        hw::rwdt::system_reset();
    }
}
