//! The kernel side of the display service (#790): the machine under `lichen_kcore::dispsvc`. Core 0 runs the service
//! (the router's call and the serve loop's `poll`), over the scan-out ring in `display`; core 1 applies gfx's
//! framebuffer window when it next runs the gfx process (`sync_view`, from `sched::schedule`).
//!
//! The window state crosses harts as two atomics: `WANT` (0 closed, else buffer + 1) and `SEQ` (bumped on every
//! change). Core 0 writes them while handling a gfx call, so gfx is blocked and cannot run until core 1 has loaded the
//! view that `sync_view` just updated: gfx never runs with a window the service has closed (kcore::dispsvc, tests).
//! Everything else is one-hart state: the flip and the landing detection are core 0's.
use super::display;
use crate::kprintln;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use lichen_kcore::dispsvc::{Control, FlipError, Host, WindowCell};
use lichen_kcore::view::View;

/// The pid of gfx's running life (the supervisor's role for service `GFX`); 0: none. The window is given by this pid,
/// never by a process index, which a later process could take over (rev-790 M4).
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
static GFX_PID: AtomicU32 = AtomicU32::new(0);
/// The window gfx's view should hold, and core 1's last applied change (`WindowCell`).
static WINDOW: WindowCell = WindowCell::new();
static SEEN: AtomicU32 = AtomicU32::new(0);
/// The process input goes to (a pid), 0 for none.
static FOCUS: AtomicU32 = AtomicU32::new(0);
/// Hold-Esc was seen by the input service: gfx takes it with RECLAIM and raises the shell (core 0 only, one writer).
static RECLAIM: AtomicBool = AtomicBool::new(false);
/// The clock screensaver's own raise (#948), apart from `RECLAIM` so that taking it back cannot swallow a hold-Esc or
/// the pocket lock's. `SAVER_UNSEEN`: gfx took it and nobody has asked about the screensaver since.
static SAVER_RAISE: AtomicBool = AtomicBool::new(false);
static SAVER_UNSEEN: AtomicBool = AtomicBool::new(false);
/// Flips taken since boot (wrapping): how busy the screen is, for the clock screensaver (#948). Core 0 only.
#[cfg_attr(not(feature = "blk"), allow(dead_code))]
static FLIPPED: AtomicU32 = AtomicU32::new(0);

// read by `light`, which only the images with the card driver have
#[cfg(feature = "blk")]
pub(super) fn frames_shown() -> u32 {
    FLIPPED.load(Relaxed)
}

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
    fn flip(&mut self, buffer: usize, span: (usize, usize)) -> Result<(), FlipError> {
        display::flip(buffer, span).inspect(|_| {
            FLIPPED.fetch_add(1, Relaxed);
        })
    }
    fn scanning(&mut self, buffer: usize) -> bool {
        display::scanning(buffer)
    }
    fn restore(&mut self, buffer: usize) -> bool {
        display::restore(buffer)
    }
    fn frames(&mut self) -> u32 {
        display::frames()
    }
    fn focus(&mut self, pid: Option<u32>) {
        FOCUS.store(pid.unwrap_or(0), Release);
    }
    fn take_reclaim(&mut self) -> bool {
        let saver = SAVER_RAISE.swap(false, AcqRel);
        if saver {
            SAVER_UNSEEN.store(true, Release);
        }
        RECLAIM.swap(false, AcqRel) || saver
    }
    fn show_diag(&mut self, buffer: usize) -> Result<(), FlipError> {
        display::show_diag(buffer)
    }
    fn sync_dead(&mut self) {
        kprintln!("kernel: display sync dead, gfx released the screen to the kernel");
    }
}

/// Who input goes to (the pid gfx named), for the input service.
pub(crate) fn focus() -> Option<u32> {
    Some(FOCUS.load(Acquire)).filter(|&p| p != 0)
}

/// The user held Esc for 2 s: ask gfx for the system raise (it takes the request with RECLAIM).
pub(super) fn request_reclaim() {
    RECLAIM.store(true, Release);
}

// The three below are `light`'s, which only the images with the card driver have.
#[cfg(feature = "blk")]
pub(super) fn request_saver_raise() {
    SAVER_RAISE.store(true, Release);
}

/// Takes back a screensaver raise gfx has not asked for yet.
#[cfg(feature = "blk")]
pub(super) fn cancel_saver_raise() {
    SAVER_RAISE.store(false, Release);
}

#[cfg(feature = "blk")]
pub(super) fn take_unseen_saver_raise() -> bool {
    SAVER_UNSEEN.swap(false, AcqRel)
}

/// The gfx service's process (pid `pid`) is bound and running: a fresh view, no window.
// the test-apps images and c6-dev start no services (`prod::svc` is a stand-in there): nothing calls these
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub(super) fn gfx_started(pid: u32) {
    GFX_PID.store(pid, Release);
    crate::ipc::serve::display(Control::gfx_up);
}

#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
/// gfx ended: restarting, or `for_good` (out of restarts, or never started: the diagnostics frame).
pub(super) fn gfx_ended(for_good: bool) {
    GFX_PID.store(0, Release);
    // a hold-Esc seen before gfx went must not raise a later gfx life's surface
    RECLAIM.store(false, Release);
    SAVER_RAISE.store(false, Release);
    SAVER_UNSEEN.store(false, Release);
    crate::ipc::serve::display(|d| Control::gfx_down(d, for_good));
}

/// From the serve loop: land a flip, draw the diagnostics frame when it is due.
pub(super) fn poll() {
    crate::ipc::serve::display_poll();
}

/// Core 1, when it is about to run the process with pid `proc_pid`: if it is gfx, apply the window the service set
/// (`WindowCell::apply_for`;
/// `pmp::holds` then fails against the loaded entries and the reload follows).
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
pub fn sync_view(proc_pid: u32, v: &mut View) {
    WINDOW.apply_for(GFX_PID.load(Acquire), proc_pid, &SEEN, v);
}
