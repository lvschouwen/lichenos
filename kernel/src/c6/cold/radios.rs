//! The owner's radio switches in the kernel (#952): the copy of `lichen_kcore::radios` every radio path asks. Until the
//! store has been read it allows nothing, and the link pass reads it before the session is polled, so no join and no
//! receive precedes it. Wi-Fi obeys through its policy (`cold::wifi`), LoRa through its service (`cold::lora`).
use crate::kprintln;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::Relaxed};
use lichen_kcore::radios::{self, Switches};
use lichen_kcore::systemsvc::RadioRead;

static BITS: AtomicU8 = AtomicU8::new(Switches::UNKNOWN.bits());
/// A switch was written: the store is read again.
static STALE: AtomicBool = AtomicBool::new(false);
/// When a store that did not read is read again (ms, odd); 0: it read.
static RETRY_AT: AtomicU32 = AtomicU32::new(0);
const RETRY_MS: u32 = 1000;
/// What the last log line said.
static SAID: AtomicU8 = AtomicU8::new(Switches::UNKNOWN.bits());

pub fn get() -> Switches {
    Switches::from_bits(BITS.load(Relaxed))
}

/// Once per link pass, first. Never from inside the system service: it reads through it.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn refresh(now_ms: u32) {
    let at = RETRY_AT.load(Relaxed);
    let again = at != 0 && now_ms.wrapping_sub(at) < (1 << 31);
    if STALE.swap(false, Relaxed) || get() == Switches::UNKNOWN || again {
        let (sw, how) = crate::prod::system::radio_switches();
        BITS.store(sw.bits(), Relaxed);
        let next = if how == RadioRead::Failed { now_ms.wrapping_add(RETRY_MS) | 1 } else { 0 };
        let before = RETRY_AT.swap(next, Relaxed);
        match how {
            RadioRead::Repaired => kprintln!("radio: settings damaged, airplane mode saved"),
            RadioRead::Unsaved => kprintln!("radio: settings damaged, airplane mode not saved"),
            RadioRead::Failed if before == 0 => kprintln!("radio: settings unreadable, off until they read"),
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
