//! The keyboard and the input service in the serve pass (#633): the service starts with its first client and stops with
//! its last, so a badge with no app asking for keys never polls the chip. Each pass: the driver (`input::poll`), then
//! its raw events and the compositor's focus owner into the service (`ipc::serve::input_pump`), which queues for the
//! focused client and has the router signal it. Hold-Esc asks the compositor to take focus back to the shell.
use crate::input;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use lichen_kcore::input::{backing_off, Raw};
use lichen_kcore::pocketlock::Goes;

/// Who owns focus now, as a pid: the process gfx last named with the display service's FOCUS (#790), cleared when gfx
/// goes. With no gfx there is no owner and no app gets a key.
fn focus_owner() -> Option<u32> {
    super::dispsvc::focus()
}

/// Taking focus back to the shell (hold-Esc): the OS raises Home through gfx, which owns the surfaces: the request
/// waits for gfx's next RECLAIM, so a hung app cannot trap the user (the compositor puts the shell's surface on top
/// and names it the focus owner, which the next pass routes keys to).
fn reclaim_focus() {
    crate::kprintln!("input: hold-Esc: system raise");
    super::dispsvc::request_reclaim();
}

/// A failed start is retried after this long, and logged once per run of failures.
const RETRY_MS: u32 = 1000;
static RETRY_AT: AtomicU32 = AtomicU32::new(0);
static BACKOFF: AtomicBool = AtomicBool::new(false);
static LOGGED: AtomicBool = AtomicBool::new(false);

fn start_or_stop(clients: usize, now_ms: u32) {
    if clients > 0 && !input::running() {
        if backing_off(BACKOFF.load(Ordering::Relaxed), RETRY_AT.load(Ordering::Relaxed), now_ms) {
            return;
        }
        // A stock badge has no ~INT wire, so the driver polls the chip (kcore::tca8418).
        match input::start(None) {
            Ok(()) => {
                LOGGED.store(false, Ordering::Relaxed);
                BACKOFF.store(false, Ordering::Relaxed);
            }
            Err(e) => {
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    crate::kprintln!("input: keyboard not started, retrying every {RETRY_MS} ms: {e:?}");
                }
                RETRY_AT.store(now_ms.wrapping_add(RETRY_MS), Ordering::Relaxed);
                BACKOFF.store(true, Ordering::Relaxed);
            }
        }
    } else if clients == 0 && input::running() {
        input::stop();
    }
}

pub(super) fn poll() {
    let now_ms = (crate::timebase::now_us() / 1000) as u32;
    start_or_stop(crate::ipc::serve::input_clients(), now_ms);
    if input::running() {
        input::poll();
    }
    // Every pass, running or not: the service's clock and focus owner are never older than one pass when a request
    // arrives, also right after the keyboard (re)started.
    let focus = focus_owner();
    let drain = || {
        let key = if input::running() { input::pop() } else { None };
        // The sys-dev console's injected keys (#844) go through the same service path as the matrix's, origin Injected.
        #[cfg(feature = "sys-dev")]
        let key = key.or_else(crate::sysdev::inject_pop);
        let Some(Raw::Key(edge)) = key else { return key.map(|k| (k, false)) };
        // Any key edge, injected ones too (#844), restarts the screen timeout (#825); the press that wakes a dark
        // screen goes no further.
        let used = match super::light::activity(now_ms, &edge) {
            // the install's trust question (#864): only this scan can answer it, and the press that refuses is no app's
            Goes::On => super::pkginstall::on_key(&edge, focus),
            Goes::ToService => false,
            Goes::Nowhere => return None,
        };
        Some((Raw::Key(edge), used))
    };
    let owner = focus_owner();
    #[cfg(feature = "sys-dev")]
    crate::sysdev::focus_ready(owner);
    if crate::ipc::serve::input_pump(now_ms, owner, drain) {
        reclaim_focus();
    }
}
