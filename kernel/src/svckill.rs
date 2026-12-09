//! The service-kill dev command (#797, feature `svc-kill`: the system bench images, never the prod image; check.sh
//! keeps its symbols and texts out of every other image). The UART0 line `svckill <service id>` (`lichen_kcore::svckill`)
//! ends the process behind that service id: the bench's restart rows (1, 4 and 16 s backoff, then EPIPE) and the
//! kill-the-gfx-service rows need a way to do that, and `kill` reaches apps only. Every other line goes to the #660
//! console (`diag::line`).
//!
//! Core 0 only. The console poll parses and posts; the process manager's round (`drive`, which holds the link to core 1)
//! sends the kill. Replies, one line each: `svckill service=<id> state=requested`, or
//! `svckill service=<id> err=<reason>` (`lichen_kcore::svckill::Refusal`: `busy`, `no_services`, `no_service`, `not_running`, `kill_failed`).
#![cfg(feature = "svc-kill")]

use crate::global::Global;
use crate::kreplyln;
use crate::platform::hw;
use crate::smp::Link;
use lichen_kcore::console::{Feed, LineAssembler};
use lichen_kcore::svckill::{self, Desk, Refusal};

#[cfg(any(feature = "c6-dev", feature = "sys-dev", feature = "c6-link-bench"))]
compile_error!("svc-kill, c6-dev, c6-link-bench and sys-dev all read UART0: build them as separate images");

const RX_BURST: usize = 64;

static RX: Global<LineAssembler> = Global::new(LineAssembler::new());
/// The one request waiting for the next process-manager round.
static DESK: Global<Desk> = Global::new(Desk::new());

/// UART0 for this pass: `svckill` lines here, the rest to the #660 console. Core 0's serve loop only.
pub fn console_poll() {
    // SAFETY: core 0's serve loop is the only caller and the reference ends with this call.
    let rx = unsafe { RX.get() };
    for _ in 0..RX_BURST {
        let Some(c) = hw::uart::get_byte() else { return };
        match rx.feed(c) {
            Feed::Pending => {}
            Feed::Error(e) => crate::diag::line(Err(e.reason())),
            // `post` touches only the desk and the reply path, so the line is read in place
            Feed::Line(l) if svckill::is_svckill(l) => post(l),
            Feed::Line(l) => crate::diag::line(Ok(l)),
        }
    }
}

fn post(line: &str) {
    // SAFETY: core 0's serve loop only; the reference ends with this call.
    if let Err((id, why)) = unsafe { DESK.get() }.post(line) {
        reply(id, Err(why));
    }
}

/// The process manager's round (`procmgr::poll`, which holds the link to core 1): send a posted kill.
pub fn drive(l: &mut Link) {
    // SAFETY: core 0's serve loop only; the reference ends with this call.
    let Some(id) = (unsafe { DESK.get() }).take() else { return };
    reply(Some(id), crate::prod::svc_kill(l, id));
}

/// One reply line: `svckill service=<id> state=requested`, or `svckill service=<id> err=<reason>` (`-1` for a line that
/// had no id). One format, one literal: this image sits at the load-ram limit.
fn reply(id: Option<u16>, r: Result<(), Refusal>) {
    let (key, val) = match r {
        Ok(()) => ("state", "requested"),
        Err(w) => ("err", w.reason()),
    };
    kreplyln!("svckill service={} {key}={val}", id.map_or(-1i32, i32::from));
}
