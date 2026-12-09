//! The service-kill dev command (#797, feature `svc-kill`: the system bench images, never the prod image; check.sh
//! keeps its symbols and texts out of every other image). The UART0 line `svckill <service id>` (`lichen_kcore::svckill`)
//! ends the process behind that service id: the bench's restart rows (1, 4 and 16 s backoff, then EPIPE) and the
//! kill-the-gfx-service rows need a way to do that, and `kill` reaches apps only. Every other line goes to the #660
//! console (`diag::line`).
//!
//! Core 0 only. The console poll parses and posts; the process manager's round (`drive`, which holds the link to core 1)
//! sends the kill. Replies, one line each: `svckill service=<id> state=requested`, or
//! `svckill service=<id> err=<reason>` (`no_services`, `no_service`, `not_running`, `kill_failed`).
#![cfg(feature = "svc-kill")]

use crate::global::Global;
use crate::kreplyln;
use crate::platform::hw;
use crate::smp::Link;
use lichen_kcore::console::{Feed, LineAssembler, LINE_MAX};
use lichen_kcore::svckill;

#[cfg(any(feature = "c6-dev", feature = "sys-dev"))]
compile_error!("svc-kill, c6-dev and sys-dev all read UART0: build them as separate images");

const RX_BURST: usize = 64;

static RX: Global<LineAssembler> = Global::new(LineAssembler::new());
/// The service id waiting for the next process-manager round (one request at a time).
static PENDING: Global<Option<u16>> = Global::new(None);

/// UART0 for this pass: `svckill` lines here, the rest to the #660 console. Core 0's serve loop only.
pub fn console_poll() {
    // SAFETY: core 0's serve loop is the only caller and the reference ends with this call.
    let rx = unsafe { RX.get() };
    for _ in 0..RX_BURST {
        let Some(c) = hw::uart::get_byte() else { return };
        let mut line = [0u8; LINE_MAX];
        let n = match rx.feed(c) {
            Feed::Pending => continue,
            Feed::Error(e) => {
                crate::diag::line(Err(e.reason()));
                continue;
            }
            Feed::Line(l) if svckill::is_svckill(l) => {
                line[..l.len()].copy_from_slice(l.as_bytes());
                l.len()
            }
            Feed::Line(l) => {
                crate::diag::line(Ok(l));
                continue;
            }
        };
        post(core::str::from_utf8(&line[..n]).unwrap_or(""));
    }
}

#[inline(never)]
fn post(line: &str) {
    // SAFETY: core 0's serve loop only; the reference ends with this call.
    let pending = unsafe { PENDING.get() };
    match svckill::parse(line) {
        Err(reason) => kreplyln!("svckill err reason={reason}"),
        Ok(id) if pending.is_some() => kreplyln!("svckill service={id} err=busy"),
        Ok(id) => *pending = Some(id),
    }
}

/// The process manager's round (`procmgr::poll`, which holds the link to core 1): send a posted kill.
pub fn drive(l: &mut Link) {
    // SAFETY: core 0's serve loop only; the reference ends with this call.
    let Some(id) = (unsafe { PENDING.get() }).take() else { return };
    match crate::prod::svc_kill(l, id) {
        Ok(()) => kreplyln!("svckill service={id} state=requested"),
        Err(why) => kreplyln!("svckill service={id} err={why}"),
    }
}
