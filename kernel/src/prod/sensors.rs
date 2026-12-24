//! The sensor service's kernel side (#771, `id::SENSOR`): `kcore::sensorsvc` between the thermal watch and the apps.
//!
//! The watch (`temp`) owns the BME690 and its schedule. Once it has judged a reading, `polled` takes the air values of
//! that same measurement over here; a request only ever copies them out, so no app makes the bus move and nothing waits.
//! All of it is cold code on core 0's serve pass: `polled` rides the watch's cold entry, `call` and `closed` the block
//! service's (`prod::blk`), `restore` the system service's.
use crate::global::Global;
use crate::kprintln;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use lichen_abi::svc::sensor::State;
use lichen_kcore::bme690::{Bme690, Bus};
use lichen_kcore::ipc::{ConnInfo, SvcOut, MSG_MAX};
use lichen_kcore::sensorsvc::{RawEnv, SensorSvc};

/// The settings key of the owner's temperature offset (milli-degrees C, 4 bytes, little endian), the kernel's own.
const OFFSET_KEY: &str = "kernel.sensor.offset";

static SVC: Global<SensorSvc> = Global::new(SensorSvc::new());
/// Set once the service was told that the board has the sensor (a service at rest is all zeros: `Absent`).
static BEGUN: AtomicBool = AtomicBool::new(false);
/// The first air values were logged (the bench reads them).
static SEEN: AtomicBool = AtomicBool::new(false);

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn with<T>(f: impl FnOnce(&mut SensorSvc) -> T) -> T {
    // SAFETY: core 0's serve pass is the only caller (the watch, the router and the boot's settings load all run there,
    // outside any trap), and no `f` calls back into this module.
    let s = unsafe { SVC.get() };
    if !BEGUN.swap(true, Relaxed) {
        s.set_state(false, State::Starting, 0);
    }
    f(s)
}

/// The watch polled the board sensor: `mc` is its temperature (0: no reading) of the measurement started at `at_us`.
/// It is called after the watch acted on it, never before.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn polled(at_us: u64, mc: i32, sensor: &mut Bme690, bus: &mut impl Bus) {
    let raw = sensor.air(bus).map(|a| RawEnv {
        temp_mc: Some(mc),
        pressure_pa: a.pressure_pa,
        humidity_pm: a.humidity_pm,
        gas_ohm: None,
    });
    if let Some(RawEnv { pressure_pa: Some(pa), humidity_pm: Some(pm), .. }) = raw
        && !SEEN.swap(true, Relaxed)
    {
        kprintln!("kernel: air: {pa} Pa, humidity {pm} per mille");
    }
    with(|s| s.env_polled(at_us, raw));
}

/// One request (`ColdBlk::call` for id `SENSOR`). Never inlined: its buffers would sit in the frame of the cold entry it
/// shares with the block service, whose calls go deepest.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    let save = |offset: i32| {
        let b = offset.to_le_bytes();
        super::system::save_kernel(OFFSET_KEY, if offset == 0 { &[] } else { &b })
    };
    with(|s| s.call(c, buf, len, crate::timebase::now_us(), save))
}

/// A connection to the service ended.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn closed(c: &ConnInfo) {
    with(|s| s.release(c.pid));
}

/// The saved offset into the service, once at boot. `stored` reads a kernel-owned key.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn restore(stored: impl FnOnce(&str, &mut [u8; lichen_abi::svc::system::VALUE_MAX]) -> Option<usize>) {
    let mut v = [0u8; lichen_abi::svc::system::VALUE_MAX];
    if stored(OFFSET_KEY, &mut v) == Some(4) {
        with(|s| s.restore_offset(i32::from_le_bytes([v[0], v[1], v[2], v[3]])));
    }
}
