//! The die temperature for `Health::temp_mc` (#631): LP_TSENS read on demand, core 0 only. The first call powers the
//! sensor and waits for it to settle (about 0.4 ms); later calls read one byte, and retune the analog range at most
//! twice when the die has moved out of the range in force (`kcore::tsens`).
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw;
use lichen_kcore::tsens::{self, Reading, Sensor};

/// Retunes one reading may need: default to hottest or coldest is four steps, a steady die needs one or two.
const RETUNES_MAX: u8 = 5;

struct State {
    sensor: Option<Sensor>,
    /// Logged once: the first measurement (raw byte, range, result) is what the bench reads.
    logged: bool,
}
static STATE: Global<State> = Global::new(State { sensor: None, logged: false });

/// The die temperature in milli-degrees C, or 0 (the protocol's "no reading") when the sensor cannot say.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(super) fn millicelsius() -> i32 {
    // SAFETY: core 0's serve pass is the only caller (the system service's health and the watch); no borrow outlives
    // the call.
    let st = unsafe { STATE.get() };
    let sensor = st.sensor.get_or_insert_with(|| {
        let s = Sensor::new(tsens::calibration_tenths(hw::tsens::calibration_word()));
        hw::tsens::init(s.reg());
        hw::tsens::settle();
        s
    });
    for _ in 0..RETUNES_MAX {
        let raw = hw::tsens::raw();
        match sensor.feed(raw) {
            Reading::Temp(mc) => {
                if !st.logged {
                    st.logged = true;
                    kprintln!("kernel: tsens: raw={raw} range={} temp={mc} mC", sensor.range());
                }
                return mc;
            }
            Reading::Retune { reg } => {
                hw::tsens::set_range(reg);
                hw::tsens::settle();
            }
            Reading::OutOfRange => {
                if !st.logged {
                    st.logged = true;
                    kprintln!("kernel: tsens: raw={raw} range={} out of range", sensor.range());
                }
                return 0;
            }
        }
    }
    0
}

/// The images without the cold blob are bench images (no services, never a product): no thermal watch.
#[cfg(not(feature = "kcold"))]
pub(super) fn watch() {}

#[cfg(feature = "kcold")]
pub(super) use thermal::watch;

/// The thermal watch (#631).
#[cfg(feature = "kcold")]
mod thermal {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use lichen_kcore::power::{Event, Thermal, THERMAL_POLL_MS};

    /// The uptime in ms (wrapping) of the thermal watch's next reading.
    static NEXT_MS: AtomicU32 = AtomicU32::new(THERMAL_POLL_MS);
    static WATCH: Global<Thermal> = Global::new(Thermal::new());

    /// Every serve pass: a timestamp compare, and every `THERMAL_POLL_MS` the cold body. It needs
    /// no display, shell or app (v2 #281).
    pub(in crate::prod) fn watch() {
        let now = (crate::timebase::now_us() / 1000) as u32;
        if (now.wrapping_sub(NEXT_MS.load(Ordering::Relaxed)) as i32) < 0 {
            return;
        }
        NEXT_MS.store(now.wrapping_add(THERMAL_POLL_MS), Ordering::Relaxed);
        let _ = watch_cold(0);
    }

    crate::kcold_fn!(9, __kcold_entry_9, watch_cold(_unused: u32) -> () {
        let mc = millicelsius();
        // SAFETY: core 0's serve pass is the only caller; the borrow ends with `update`.
        match unsafe { WATCH.get() }.update(mc) {
            Event::None => {}
            Event::Warn => kprintln!("kernel: thermal: hot, die {mc} mC"),
            Event::WarnCleared => kprintln!("kernel: thermal: cooled, die {mc} mC"),
            Event::PowerOff => {
                kprintln!("kernel: thermal: SHUTDOWN, die {mc} mC");
                crate::prod::system::thermal_off();
            }
        }
    });
}
