//! The persistent kernel (#659, the prod profile): the same scheduler, loader, syscalls and trap vector as a check
//! build, without a single bring-up row. The boot sequence on core 0:
//! 1. boot info: kmain has validated it (#615) and done the bootstate writes, the trial bit first (#665); this logs
//!    what they did (a load-ram boot is the dev path: no BootInfo, nothing written). GOOD (`bootstate::confirm_good`)
//!    comes with #659 phase 2, after 10 s of stable services;
//! 2. memory: core 0's PMA (the kernel's entries over the ROM table);
//! 3. platform: the mtime rate, the CPU to 360 MHz (#645, #655), the L2 at 128 B lines and PSRAM at 120 MHz (#701);
//! 4. the scheduler: core 1 starts, core 0 loads the apps into core 1's table and hands it over (OP_PROCS); core 1 runs
//!    them under its 1 ms tick for good, core 0 serves their forwarded syscalls and sleeps in `wfi` between requests.
//!
//! One trap vector (task_trap_entry, trap.S) on both harts from their first instruction: with mscratch 0 a trap in
//! kernel code is `kernel_fault`. Each app's end is printed by core 0 (OP_END from core 1) and its place reaped
//! (`procmgr`, #659 W2 A); with no app left core 1 idles in `wfi` with its tick (and heartbeat) running. Nothing here writes flash. A fault or a kernel stop logs what it can and parks with the
//! tick off; a crash record and a bounded reset come with #615's boot contract.
//!
//! Split by role (#659 phase 2), so the phase 2 slices each own one file:
//! - `boot`: kmain's prod path on core 0, from the banner to `kernel ready` (PMA, clock, PSRAM, APM, core 1 up);
//! - `serve`: core 0 for good, the services core 1 forwards to it and the end lines;
//! - `procmgr`: the apps, their load into core 1's table and core 1's supervisor (`ProdSup`);
//! - `display`: the panel (#684 stages 1-5); `status`: the status screen on it (stage 6); `gfxbench`: the #689
//!   graphics bench, `gfxhammer` its PSRAM hammer on core 1 (#701; feature `gfx-bench`, never release).
use crate::kprintln;
use crate::platform::{self, hw};

#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod appsecrets;
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod blk;
/// The images without the card start no apps that could keep a secret: no service (SVC_CONNECT answers as for any absent one).
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
pub(crate) mod appsecrets {
    use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
    pub struct SecretHub;
    impl Services for SecretHub {
        fn exists(&self, _: u16) -> bool {
            false
        }
        fn call(&mut self, _: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], _: usize, _: Moved, _: bool) -> SvcOut {
            SvcOut::Fail(lichen_abi::err::ENODEV)
        }
        fn cancel(&mut self, _: u16, _: usize) -> Moved {
            Moved::NONE
        }
        fn closed(&mut self, _: u16, _: &ConnInfo) {}
        fn rejected(&mut self, _: u16, _: Moved) {}
        fn poll(&mut self, _: &mut dyn FnMut(u16, SvcEvent)) {}
    }
}
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod sensors;
/// The images without the block service's cold entry serve no sensors (SVC_CONNECT answers as for any absent service);
/// their thermal watch, where they have one, is the same.
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
mod sensors {
    #[cfg(feature = "kcold")]
    pub(super) fn polled(_: u64, _: i32, _: &mut lichen_kcore::bme690::Bme690, _: &mut impl lichen_kcore::bme690::Bus) {
    }
    #[cfg(feature = "kcold")]
    pub(super) fn missed(_: u64) {}
    #[cfg(feature = "blk")]
    pub(super) fn restore(_: impl FnOnce(&str, &mut [u8; lichen_abi::svc::system::VALUE_MAX]) -> Option<usize>) {}
}
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod blkdrv;
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod entropydrv;
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) use entropydrv::key_material;
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod snddrv;
/// An image without the noise source cannot make a key (the saved Wi-Fi networks are then not kept).
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
#[allow(dead_code, reason = "only the images that carry the Wi-Fi store call it; the others build this stub unused")]
pub(crate) fn key_material(_: &mut [u8; 32]) -> bool {
    false
}
/// Only prod (the `blk` feature, which brings `kcold`) has the card driver and the block service, as cold code. The images that start no services (the load-ram ones, ADR-001 Q6) and c6-dev, which gives the
/// SDMMC host to the C6 link, carry neither: their router answers SVC_CONNECT(BLK) as for any absent service.
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
pub(crate) mod blk {
    pub type ColdBlk = lichen_kcore::ipc::NoServices;
    pub fn new() -> ColdBlk {
        lichen_kcore::ipc::NoServices
    }
    pub(in crate::prod) fn poll() {}
    /// No card in this image: nothing programs.
    pub(in crate::prod) fn programming() -> bool {
        false
    }
    /// No fs in this image: nothing to flush.
    #[allow(dead_code)] // only the images with the cold power-off sequence ask
    pub(in crate::prod) fn sync_ask() -> bool {
        false
    }
    #[allow(dead_code)] // only the images with the cold power-off sequence ask
    pub(in crate::prod) fn synced() -> bool {
        false
    }
    #[allow(dead_code)] // the images that start no services never bind fs
    pub(in crate::prod) fn fs_started(_: usize, _: u32) {}
    #[allow(dead_code)]
    pub(in crate::prod) fn fs_ended() {}
    #[allow(dead_code)]
    pub(in crate::prod) fn rng_started(_: u32) {}
    #[allow(dead_code)]
    pub(in crate::prod) fn rng_ended() {}
    /// No sound output in this image (#874).
    #[allow(dead_code)]
    pub(in crate::prod) fn audio_started(_: usize, _: u32) {}
    #[allow(dead_code)]
    pub(in crate::prod) fn process_ended(_: usize) {}
    #[allow(dead_code)]
    pub(in crate::prod) fn fs_touched() -> bool {
        false
    }
}
mod boot;
#[cfg(feature = "compositor-bench")]
mod compositor;
mod display;
pub(crate) mod dispsvc;
#[cfg(feature = "gfx-bench")]
mod gfxbench;
#[cfg(feature = "gfx-bench")]
mod gfxhammer;
mod input;
/// The backlight settings' consumer (#825) is in the images with the card driver (prod and its variants). The others
/// sit at the loaded-image window's edge and drive no light.
#[cfg(feature = "blk")]
mod light;
#[cfg(not(feature = "blk"))]
mod light {
    pub(super) fn changed(_: &str, _: &[u8]) {}
    use lichen_kcore::pocketlock::Goes;
    pub(super) fn activity(_: u32, _: &lichen_kcore::input::KeyEvent) -> Goes {
        Goes::On
    }
    pub(super) fn poll() {}
    pub(super) fn lock_state() -> (bool, u8) {
        (false, 0)
    }
    pub(super) fn saving(_: bool) -> bool {
        false
    }
    pub(super) fn unread(_: bool) {}
    pub(super) fn uncovered() -> bool {
        false
    }
    #[cfg(feature = "kcold")]
    pub(super) fn led_off() {}
}
/// Removing an installed app (#892).
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod appremove;
/// The dev console's storage words (#836): dev images with the card, but for the Bluetooth one, which needs their KCOLD (#873).
#[cfg(all(
    feature = "sys-dev",
    feature = "blk",
    not(feature = "dev-bt"),
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod jobcmd;
/// The storage jobs' kernel side (#836, #634): what fs asks the block service for, and the staging memory of both
/// directions.
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod jobs;
/// The dev console's app words (#640), for a build that has the room for them (#944).
#[cfg(all(
    feature = "dev-pkgapp",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod pkgapp;
/// The production install of an app package from the card (#863, #864), with the publisher trust question.
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod pkginstall;
/// Without the card there is no install: the key scan's hook is empty.
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
pub(crate) mod pkginstall {
    pub(super) fn on_key(_: &lichen_kcore::input::KeyEvent, _: Option<u32>) -> bool {
        false
    }
    pub(super) fn process_ended(_: usize) {}
    pub(super) fn asking() -> bool {
        false
    }
}
/// Apps from the card (#634); the images without the card have none.
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
mod sdapps;
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
mod sdapps {
    #[allow(dead_code)] // the images that start no services call neither
    pub(super) fn poll(_: &mut crate::smp::Link) {}
}
mod poweroff;
mod procmgr;
mod serve;
#[cfg(feature = "dev-screen")]
pub(crate) mod shot;
mod splash;
mod status;
#[cfg(not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench")))]
mod svc;
pub(crate) mod temp;
/// The test-apps images (health-bench, gfx-bench), c6-dev, c6-link-bench and compositor-bench start no services: they sit at the loaded-image window's
/// edge, and the ELF reader and SHA-256 behind `svc` would not fit (#782); the table is empty in them anyway. Their
/// stand-in is this no-op.
#[cfg(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))]
mod svc {
    use crate::sched::Kernel;
    use crate::smp::Link;
    pub(super) fn boot(_: &mut Kernel) {}
    pub(super) fn poll(_: &mut Link) {}
    pub(super) fn on_service(_: &mut Link, _: usize, _: u32, _: u32) {}
    pub(super) fn on_end(_: usize) {}
    pub(super) fn on_started(_: usize) {}
    #[allow(dead_code)] // the svc-kill hook; these images start no services
    pub(super) fn kill(_: &mut Link, _: u16) -> Result<(), lichen_kcore::svckill::Refusal> {
        Err(lichen_kcore::svckill::Refusal::NoServices)
    }
    pub(super) fn storage_degraded() -> bool {
        false
    }
    #[cfg_attr(feature = "health-bench", allow(dead_code))]
    pub(super) fn may_confirm_good() -> bool {
        true
    }
    #[cfg_attr(feature = "health-bench", allow(dead_code))]
    pub(super) fn good_written() {}
}
#[cfg(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
))]
pub(crate) mod plaunch;
pub(crate) mod system;
/// The images that start no services have no launch-only apps: no proc service (SVC_CONNECT answers as for any absent one).
#[cfg(not(all(
    feature = "blk",
    not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
)))]
#[allow(dead_code)]
pub(crate) mod plaunch {
    // No launch-only apps and no proc service in these images: every query answers "none".
    use lichen_kcore::launch::Launch;
    use lichen_kcore::sched::End;
    use lichen_kcore::sysimg::SysTable;
    pub(in crate::prod) fn init(_: &SysTable<'static>) {}
    pub(in crate::prod) fn owns(_: usize) -> bool {
        false
    }
    pub(in crate::prod) fn name(_: usize) -> &'static str {
        "?"
    }
    pub(crate) fn app_name(_: u32, _: &mut [u8; lichen_abi::svc::blk::APP_MAX]) -> Result<usize, isize> {
        Ok(0)
    }
    pub(in crate::prod) fn next_start(_: u32) -> Option<Launch<'static>> {
        None
    }
    pub(in crate::prod) fn deferred(_: usize, _: u32) {}
    pub(in crate::prod) fn parent_ended(_: usize) {}
    pub(in crate::prod) fn refused(_: usize, _: lichen_abi::Errno) {}
    pub(in crate::prod) fn take_kill() -> Option<usize> {
        None
    }
    pub(in crate::prod) fn started(_: usize, _: u32) {}
    pub(in crate::prod) fn ended(_: usize, _: End) {}
    pub(in crate::prod) fn reaped(_: u32, _: usize, _: usize) {}
}

/// `health`: whether the boot's GOOD may be written now (the service health window, #783).
#[cfg_attr(feature = "health-bench", allow(dead_code))] // its bench confirms against a RAM copy, no service gate
pub fn may_confirm_good() -> bool {
    svc::may_confirm_good()
}

/// `health`: the boot's GOOD is written (or this boot is not a trial): a core app that ends from now on comes back (#863).
#[cfg_attr(feature = "health-bench", allow(dead_code))]
pub fn good_written() {
    svc::good_written()
}

/// `svckill` (#797, `svc-kill` images only): end the process behind service id `service`.
#[cfg(feature = "svc-kill")]
pub fn svc_kill(l: &mut crate::smp::Link, service: u16) -> Result<(), lichen_kcore::svckill::Refusal> {
    svc::kill(l, service)
}

pub use boot::run;
#[cfg(feature = "gfx-bench")]
pub use gfxhammer::core1 as hammer_core1;
pub use procmgr::{core1_run, ProdSup};
pub use status::note_boot;

/// The banner's build id (v3/build.sh: the git sha, "-dirty" for an unclean tree).
pub const BUILD_ID: &str = env!("LICHEN_BUILD_ID");

/// The mtime value `ms` milliseconds from now.
fn after_ms(ms: u64) -> u64 {
    hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000)
}

/// Log why the kernel cannot go on and park (`platform::exit`).
fn stop(why: &str, code: u32) -> ! {
    kprintln!("kernel: {why}");
    platform::exit(code)
}
