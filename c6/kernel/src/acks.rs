//! What became of the frames that the Wi-Fi driver sent (#770). The driver tells its one callback for each frame, after the
//! radio's own repeats; esp-radio sets that callback (`esp_wifi_set_tx_done_cb`) to give back its place in the queue and does not
//! look at the result. The linker puts [`__wrap_esp_wifi_set_tx_done_cb`] in between (build.rs, `--wrap`): this callback counts,
//! then calls esp-radio's. Should esp-radio stop setting one, nothing is counted and nothing climbs.
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering::Relaxed};
use esp_wifi_sys_esp32c6::include::wifi_tx_done_cb_t;
use lichen_c6_sdio::txpower::Unheard;

/// esp-radio's callback, null before the first start.
static NEXT: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static COUNT: AtomicU8 = AtomicU8::new(0);
static LOST: AtomicU32 = AtomicU32::new(0);
static MORE: AtomicBool = AtomicBool::new(false);

type Done = unsafe extern "C" fn(u8, *mut u8, *mut u16, bool);

unsafe extern "C" {
    fn __real_esp_wifi_set_tx_done_cb(cb: wifi_tx_done_cb_t) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn __wrap_esp_wifi_set_tx_done_cb(cb: wifi_tx_done_cb_t) -> i32 {
    NEXT.store(cb.map_or(core::ptr::null_mut(), |f| f as *mut ()), Relaxed);
    // SAFETY: the driver's own function with a callback of the type it asks for; the caller's conditions pass through.
    unsafe { __real_esp_wifi_set_tx_done_cb(cb.map(|_| done as Done)) }
}

/// In the driver's task, one frame at a time.
unsafe extern "C" fn done(ifidx: u8, data: *mut u8, len: *mut u16, acked: bool) {
    let (count, more) = Unheard::from_raw(COUNT.load(Relaxed)).frame(acked);
    COUNT.store(count.raw(), Relaxed);
    if !acked {
        LOST.store(LOST.load(Relaxed).wrapping_add(1), Relaxed);
    }
    if more {
        MORE.store(true, Relaxed);
    }
    let next = NEXT.load(Relaxed);
    if !next.is_null() {
        // SAFETY: only `__wrap_esp_wifi_set_tx_done_cb` writes NEXT, a `Done`; the driver's arguments pass through.
        unsafe { core::mem::transmute::<*mut (), Done>(next)(ifidx, data, len, acked) }
    }
}

/// True once after the frames asked for more power.
pub fn more_power() -> bool {
    MORE.load(Relaxed) && MORE.swap(false, Relaxed)
}
/// A new association starts with a clean count.
pub fn forget() {
    COUNT.store(0, Relaxed);
    MORE.store(false, Relaxed);
}
/// Frames given up since the start.
pub fn lost() -> u32 {
    LOST.load(Relaxed)
}
