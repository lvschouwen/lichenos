//! The sensor service's kernel side (#771, `id::SENSOR`): `kcore::sensorsvc` between the thermal watch and the apps.
//!
//! The watch (`temp`) owns the BME690 and its schedule. Once it has judged a reading, `polled` takes the air values of
//! that same measurement over here; a request only ever copies them out, so no app makes the bus move and nothing waits.
//! All of it is cold code on core 0's serve pass: `polled` rides the watch's cold entry, `call` and `closed` the block
//! service's (`prod::blk`), `restore` the system service's.
use crate::kprintln;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::Relaxed};
use lichen_abi::err;
use lichen_abi::svc::sensor::State;
use lichen_kcore::bme690::{Bme690, Bus};
use lichen_kcore::ipc::{ConnInfo, SvcOut, MSG_MAX};
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::sensorsvc::{RawEnv, SensorSvc};

/// The settings key of the owner's temperature offset (milli-degrees C, 4 bytes, little endian), the kernel's own.
const OFFSET_KEY: &str = "kernel.sensor.offset";

/// The service's PSRAM block (cached address), 0 until it is taken.
static PTR: AtomicUsize = AtomicUsize::new(0);
/// The saved offset, for the service when it has its block.
static OFFSET: AtomicI32 = AtomicI32::new(0);
/// The first air values were logged (the bench reads them).
static SEEN: AtomicBool = AtomicBool::new(false);

/// The service, taking its block on the first call: three hours of samples have no place in fast memory. None while there
/// is no PSRAM (the thermal watch goes on without it).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn with<T>(f: impl FnOnce(&mut SensorSvc) -> T) -> Option<T> {
    let mut p = PTR.load(Relaxed);
    let fresh = p == 0;
    if fresh {
        let size = core::mem::size_of::<SensorSvc>();
        let (_, b) = crate::psram::alloc_kernel(Kind::Data, size, Purpose::KernelData, Life::Service).ok()?;
        p = CACHED_BASE + b.off;
        PTR.store(p, Relaxed);
    }
    // SAFETY: the block holds at least a `SensorSvc`, page-aligned, zeroed by the allocator and held by nothing else; an
    // all-zero one is a fresh service (kcore sensorsvc test `an_all_zero_service_is_a_fresh_one`). Core 0's serve pass is
    // the only caller (the watch and the router, outside any trap), and no `f` calls back into this module.
    let s = unsafe { &mut *(p as *mut SensorSvc) };
    if fresh {
        s.set_state(false, State::Starting, 0);
        s.restore_offset(OFFSET.load(Relaxed));
    }
    Some(f(s))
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
    let _ = with(|s| s.env_polled(at_us, raw));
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
    with(|s| s.call(c, buf, len, crate::timebase::now_us(), save)).unwrap_or(SvcOut::Fail(err::EAGAIN))
}

/// A connection to the service ended.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn closed(c: &ConnInfo) {
    let _ = with(|s| s.release(c.pid));
}

/// The watch's poll was due and the bus was not free: no reading, as one that failed.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn missed(at_us: u64) {
    let _ = with(|s| s.env_polled(at_us, None));
}

/// The saved offset, once at boot: for the block when it is taken, and for the one the watch's first poll may have taken
/// already. `stored` reads a kernel-owned key.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn restore(stored: impl FnOnce(&str, &mut [u8; lichen_abi::svc::system::VALUE_MAX]) -> Option<usize>) {
    let mut v = [0u8; lichen_abi::svc::system::VALUE_MAX];
    if stored(OFFSET_KEY, &mut v) == Some(4) {
        let offset = i32::from_le_bytes([v[0], v[1], v[2], v[3]]);
        OFFSET.store(offset, Relaxed);
        if PTR.load(Relaxed) != 0 {
            let _ = with(|s| s.restore_offset(offset));
        }
    }
}
