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
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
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

/// The images without the cold blob are bench images (never a product): no watch.
#[cfg(not(feature = "kcold"))]
pub(super) fn watch() {}
#[cfg(not(feature = "kcold"))]
pub(crate) fn seen() -> [lichen_kcore::power::Seen; 2] {
    Default::default()
}

#[cfg(feature = "kcold")]
pub(crate) use thermal::seen;
#[cfg(feature = "kcold")]
pub(super) use thermal::watch;

/// The thermal watch (#631): the die and the BME690 beside the cells, each with its own limits. Either one alone
/// powers the badge off; a sensor that stops answering is reported and the other goes on.
#[cfg(feature = "kcold")]
mod thermal {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use lichen_kcore::bme690::{Bme690, Bus};
    use lichen_kcore::i2c::Txn;
    use lichen_kcore::power::{watch_due, Event, Seen, Thermal, BOARD, DIE, THERMAL_POLL_MS};

    /// The uptime in ms (wrapping) of the thermal watch's next reading.
    static NEXT_MS: AtomicU32 = AtomicU32::new(THERMAL_POLL_MS);

    struct Watch {
        die: Thermal,
        board: Thermal,
        sensor: Bme690,
        /// When the measurement that the next poll reads was started.
        started_us: u64,
        /// The board sensor's first reading was logged (the bench reads it).
        seen: bool,
    }
    static WATCH: Global<Watch> = Global::new(Watch {
        die: Thermal::new(),
        board: Thermal::new(),
        sensor: Bme690::new(),
        started_us: 0,
        seen: false,
    });

    struct I2c0;
    impl Bus for I2c0 {
        #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
        fn transfer(&mut self, t: &Txn, rx: &mut [u8]) -> bool {
            crate::input::shared_transact(t, rx).is_ok()
        }
    }

    /// Every serve pass: a timestamp compare, and every `THERMAL_POLL_MS` the cold body. The die is read on time; the
    /// board sensor shares the keyboard's bus (`watch_due`). It needs no display, shell or app (v2 #281).
    pub(in crate::prod) fn watch() {
        let now = (crate::timebase::now_us() / 1000) as u32;
        let next = NEXT_MS.load(Ordering::Relaxed);
        if (now.wrapping_sub(next) as i32) < 0 {
            return;
        }
        let Some((board, next)) = watch_due(now, next, crate::input::share_bus()) else {
            return;
        };
        NEXT_MS.store(next, Ordering::Relaxed);
        let _ = watch_cold(board);
    }

    /// The die's and the board's readings since the start (the console's `clk`).
    #[unsafe(link_section = ".kcold.text")]
    pub(crate) fn seen() -> [Seen; 2] {
        // SAFETY: the console's reply is core 0's serve pass too, never inside `watch_cold`; the borrow ends here.
        let w = unsafe { WATCH.get() };
        [w.die.seen(), w.board.seen()]
    }

    crate::kcold_fn!(11, __kcold_entry_11, watch_cold(board: bool) -> () {
        // SAFETY: core 0's serve pass is the only caller; the borrow ends with this call.
        let w = unsafe { WATCH.get() };
        let mc = millicelsius();
        act("die", mc, w.die.update(&DIE, mc));
        let started_us = w.started_us;
        if board {
            w.started_us = crate::timebase::now_us();
        }
        // no bus is "no reading": the board monitor reports itself blind after a minute
        let mc = if board { w.sensor.poll(&mut I2c0) } else { 0 };
        if mc != 0 && !w.seen {
            w.seen = true;
            kprintln!("kernel: thermal: board sensor {mc} mC");
        }
        act("board", mc, w.board.update(&BOARD, mc));
        // Last: pressure and humidity for the apps (#771), once the protection has what it needs. A bus that was not
        // free leaves this measurement for the next poll, and the service counts a poll without a reading.
        if board {
            crate::prod::sensors::polled(started_us, mc, &mut w.sensor, &mut I2c0);
        } else {
            crate::prod::sensors::missed(started_us);
        }
    });

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn act(sensor: &str, mc: i32, event: Event) {
        let what = match event {
            Event::None => return,
            Event::Warn => "hot",
            Event::WarnCleared => "cooled",
            Event::PowerOff => "SHUTDOWN",
            Event::Lost => "no reading, this protection is blind",
            Event::Found => "reading again",
        };
        kprintln!("kernel: thermal: {sensor} {what}, {mc} mC");
        if event == Event::PowerOff {
            crate::prod::system::thermal_off();
        }
    }
}
