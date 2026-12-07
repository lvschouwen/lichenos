//! The keyboard and the input service in the serve pass (#633): the service starts with its first client and stops with
//! its last, so a badge with no app asking for keys never polls the chip. Each pass: the driver (`input::poll`), then
//! its raw events and the compositor's focus owner into the service (`ipc::serve::input_pump`), which queues for the
//! focused client and has the router signal it. Hold-Esc asks the compositor to take focus back to the shell.
use crate::input;

/// Who owns focus now, as a pid. Until the compositor (#632) is in prod there is no owner and no app gets a key.
/// With it: `compositor::api::focus()` (kernel/src/prod/compositor.rs, impl-632), which names the owner by the same pid
/// the gfx service passes as `owner`.
fn focus_owner() -> Option<u32> {
    None
}

/// Taking focus back to the shell (hold-Esc): `Compositor::raise` of the shell's surface once there is a shell (#632
/// follow-up `api::raise_owner`). Logged until then.
fn reclaim_focus() {
    crate::kprintln!("input: hold-Esc: the shell takes focus back (no compositor yet)");
}

pub(super) fn poll() {
    let clients = crate::ipc::serve::input_clients();
    if clients > 0 && !input::running() {
        // A stock badge has no ~INT wire, so the driver polls the chip (kcore::tca8418).
        if let Err(e) = input::start(None) {
            crate::kprintln!("input: keyboard not started: {e:?}");
        }
    } else if clients == 0 && input::running() {
        input::stop();
    }
    if !input::running() {
        return;
    }
    input::poll();
    let now_ms = (crate::timebase::now_us() / 1000) as u32;
    if crate::ipc::serve::input_pump(now_ms, focus_owner(), input::pop) {
        reclaim_focus();
    }
}
