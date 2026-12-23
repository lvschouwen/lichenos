//! The owner's radio switches in the kernel (#952): the copy of `lichen_kcore::radios` every radio path asks. Until the
//! store has been read it allows nothing, and the link pass reads it before the session is polled, so no join and no
//! receive precedes it. Wi-Fi obeys through its policy (`cold::wifi`), LoRa through its service (`cold::lora`).
use crate::kprintln;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
use lichen_kcore::radios::{self, Switches};
use lichen_kcore::systemsvc::RadioRead;

static BITS: AtomicU8 = AtomicU8::new(Switches::UNKNOWN.bits());
/// A switch was written: the store is read again.
static STALE: AtomicBool = AtomicBool::new(false);
/// What the last log line said.
static SAID: AtomicU8 = AtomicU8::new(Switches::UNKNOWN.bits());

pub fn get() -> Switches {
    Switches::from_bits(BITS.load(Relaxed))
}

/// Once per link pass, first. Never from inside the system service: it reads through it.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn refresh() {
    if STALE.swap(false, Relaxed) || get() == Switches::UNKNOWN {
        let (sw, how) = crate::prod::system::radio_switches();
        BITS.store(sw.bits(), Relaxed);
        match how {
            RadioRead::Repaired => kprintln!("radio: settings damaged, airplane mode saved"),
            RadioRead::Unsaved => kprintln!("radio: settings damaged, airplane mode not saved"),
            RadioRead::Saved | RadioRead::Failed => {}
        }
    }
    let now = get();
    if SAID.swap(now.bits(), Relaxed) != now.bits() {
        let on = |b: bool| if b { "on" } else { "off" };
        kprintln!("radio: airplane={} wifi={} lora={}", on(now.airplane()), on(now.wifi()), on(now.lora()));
    }
}

/// A setting was written (the system service's `setting_changed`): it holds at once.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn changed(key: &str, value: &[u8]) {
    if radios::is_switch(key) {
        BITS.store(get().saved(key, Ok(Some(value))).bits(), Relaxed);
        STALE.store(true, Relaxed);
    }
}
