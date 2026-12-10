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
pub(super) fn millicelsius() -> i32 {
    // SAFETY: core 0's service pass is the only caller (the system service's health); no borrow outlives the call.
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
