//! The kernel side of the display service (#790): the machine under `lichen_kcore::dispsvc`. Core 0 runs the service
//! (the router's call and the serve loop's `poll`), over the scan-out ring in `display`; core 1 applies gfx's
//! framebuffer window when it next runs the gfx process (`sync_view`, from `sched::schedule`).
//!
//! The window state crosses harts as two atomics: `WANT` (0 closed, else buffer + 1) and `SEQ` (bumped on every
//! change). Core 0 writes them while handling a gfx call, so gfx is blocked and cannot run until core 1 has loaded the
//! view that `sync_view` just updated: gfx never runs with a window the service has closed (kcore::dispsvc, tests).
//! Everything else is one-hart state: the flip and the landing detection are core 0's.
use super::display;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use lichen_kcore::dispsvc::{Control, Host, WindowCell};
use lichen_kcore::view::View;

/// gfx's process index (the supervisor's role for service `GFX`), and the pid of its running life; 0 pid: none.
static GFX_INDEX: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
static GFX_PID: AtomicU32 = AtomicU32::new(0);
/// The window gfx's view should hold, and core 1's last applied change (`WindowCell`).
static WINDOW: WindowCell = WindowCell::new();
static SEEN: AtomicU32 = AtomicU32::new(0);
/// The process input goes to (a pid), 0 for none.
static FOCUS: AtomicU32 = AtomicU32::new(0);

/// The display service of this image: the compositor and graphics benches have their own display owner and no room
/// for it (they sit at the load-ram limit).
#[cfg(not(any(feature = "compositor-bench", feature = "gfx-bench")))]
pub type Display = lichen_kcore::dispsvc::DispSvc<Board>;
#[cfg(any(feature = "compositor-bench", feature = "gfx-bench"))]
pub type Display = lichen_kcore::dispsvc::Absent;
#[cfg(not(any(feature = "compositor-bench", feature = "gfx-bench")))]
pub fn new_display() -> Display {
    Display::new(Board)
}
#[cfg(any(feature = "compositor-bench", feature = "gfx-bench"))]
pub fn new_display() -> Display {
    lichen_kcore::dispsvc::Absent
}

/// The machine behind the service (a zero-sized handle: the state is the atomics and `display`'s statics).
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
pub struct Board;

impl Host for Board {
    fn is_gfx(&self, pid: u32) -> bool {
        pid != 0 && pid == GFX_PID.load(Acquire)
    }
    fn window(&mut self, buffer: Option<usize>) {
        WINDOW.set(buffer);
    }
    fn flip(&mut self, buffer: usize, span: (usize, usize)) -> Result<(), isize> {
        display::flip(buffer, span)
    }
    fn scanning(&mut self, buffer: usize) -> bool {
        display::scanning(buffer)
    }
    fn focus(&mut self, pid: Option<u32>) {
        FOCUS.store(pid.unwrap_or(0), Release);
    }
    fn show_diag(&mut self, buffer: usize) -> Result<(), isize> {
        display::show_diag(buffer)
    }
}

/// Who input goes to (the pid gfx named), for the input service.
pub(super) fn focus() -> Option<u32> {
    Some(FOCUS.load(Acquire)).filter(|&p| p != 0)
}

/// The gfx service's process `index` (pid `pid`) is bound and running: a fresh view, no window.
// the test-apps images and c6-dev start no services (`prod::svc` is a stand-in there): nothing calls these
#[cfg_attr(any(feature = "test-apps", feature = "c6-dev", feature = "compositor-bench"), allow(dead_code))]
pub(super) fn gfx_started(index: usize, pid: u32) {
    GFX_INDEX.store(index, Release);
    GFX_PID.store(pid, Release);
    crate::ipc::serve::display(Control::gfx_up);
}

#[cfg_attr(any(feature = "test-apps", feature = "c6-dev", feature = "compositor-bench"), allow(dead_code))]
/// gfx ended: restarting, or `for_good` (out of restarts, or never started: the diagnostics frame).
pub(super) fn gfx_ended(for_good: bool) {
    GFX_PID.store(0, Release);
    crate::ipc::serve::display(|d| Control::gfx_down(d, for_good));
}

/// From the serve loop: land a flip, draw the diagnostics frame when it is due.
pub(super) fn poll() {
    crate::ipc::serve::display_poll();
}

/// Core 1, when it is about to run process `i`: if it is gfx, apply the window the service set (`WindowCell::apply`;
/// `pmp::holds` then fails against the loaded entries and the reload follows).
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
pub fn sync_view(i: usize, v: &mut View) {
    if i == GFX_INDEX.load(Acquire) {
        WINDOW.apply(&SEEN, v);
    }
}
