//! The display service on the IPC router (#790, `svc::id::DISPLAY`, protocol `svc::display`): the kernel's side of
//! scan-out for the gfx system process. Pure logic behind a `Host` seam, so the flip protocol, the window order and the
//! fallback run on the host; `kernel/src/prod/dispsvc.rs` implements the seam over the DSI/DMA path.
//!
//! - **Who:** only the gfx process (`Host::is_gfx`, the supervisor's role for the connection's pid), whatever the
//!   manifest mask let through. Everyone else gets EPERM.
//! - **The window follows the flip, and gfx is blocked while it changes.** BACK opens the window onto the buffer that
//!   is not on the glass (`Host::window`); FLIP closes it *before* the hardware is asked to flip, and it stays closed
//!   until the flip landed and gfx asked BACK again. The window is applied by core 1 when gfx next runs
//!   (`kernel/src/prod/dispsvc.rs`), and gfx cannot run between a request and its answer, so it never holds a window
//!   onto a buffer the engine is reading or about to read.
//! - **No DMA from gfx's memory, no copy by gfx:** FLIP names the rows drawn (`gfxwin::span_bytes`); the host writes
//!   them back out of the cache and points the ring at the buffer.
//! - **Fallback (ADR-001 section 6):** until gfx first asks BACK the kernel owns the screen (its status screen). When
//!   gfx fails for good the kernel takes it back: the diagnostics frame is drawn into the back buffer and flipped
//!   (`Host::show_diag`), once the pending flip, if any, has landed. A gfx that is only restarting keeps its last frame.
use crate::gfxwin;
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use crate::view::View;
use core::sync::atomic::{AtomicU32, Ordering::*};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::display::{Reply, Request};
use lichen_abi::svc::id;
use lichen_abi::wire::WireError;

/// What the display service needs from the machine.
pub trait Host {
    /// Is process `pid` (the connection's, kernel-attested) the gfx system service?
    fn is_gfx(&self, pid: u32) -> bool;
    /// gfx's framebuffer window: onto `buffer`, or closed. Called before the hardware is asked to flip.
    fn window(&mut self, buffer: Option<usize>);
    /// Write back `span` (offset, bytes inside the frame) of `buffer`, point scan-out at it and queue the flip.
    fn flip(&mut self, buffer: usize, span: (usize, usize)) -> Result<(), FlipError>;
    /// Is the engine reading `buffer` now (a queued flip has landed)?
    fn scanning(&mut self, buffer: usize) -> bool;
    /// Point the ring wholly at `buffer` and write it back to PSRAM, so the engine reads `buffer` on every frame from the
    /// next one. False if the write-back failed (the ring may still hold a mix of old and new items).
    fn restore(&mut self, buffer: usize) -> bool;
    /// Frames the engine has completed (a counter that only moves forward, wrapping). It may undercount when polled
    /// slower than a frame, never overcount, which is the safe side for `UNSURE_FRAMES`.
    fn frames(&mut self) -> u32;
    /// The process input goes to (None: nobody), for the input service.
    fn focus(&mut self, pid: Option<u32>);
    /// Take the hold-Esc system-raise request, if the input service raised one since the last take.
    fn take_reclaim(&mut self) -> bool;
    /// Draw the diagnostics frame into `buffer` and flip to it (the same path as `flip`).
    fn show_diag(&mut self, buffer: usize) -> Result<(), FlipError>;
    /// The display sync is dead for good (`RESTORE_GIVE_UP` write-backs in a row failed): called once, so the host logs it.
    fn sync_dead(&mut self);
}

/// Why the host did not queue a flip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipError {
    /// Nothing changed: scan-out still reads the front buffer.
    Refused(isize),
    /// The ring was rewritten but could not be made certain (a write-back failed and the ring could not be put back): the
    /// engine may read `buffer` at any time, so the flip counts as pending and `scanning` decides (rev-790 L1).
    Unsure(isize),
}

/// Frames after a [`FlipError::Unsure`] with the engine still on the front buffer before the flip is given up. A flip the
/// engine did take lands at the end of the frame being scanned out, so the next frame or two shows it; 3 counted frames
/// (at least 3, about 50 ms at 60 Hz, since the count never overshoots) leave a frame of margin for the poll, while a flip
/// that never lands frees BACK within a tenth of a second instead of never (#795).
pub const UNSURE_FRAMES: u32 = 3;

/// Failed ring write-backs in a row after which the display sync counts as dead (#798, #799). Each is one serve round,
/// so a transient failure has many rounds to clear, while a dead one is given up within a fraction of a second.
pub const RESTORE_GIVE_UP: u32 = 64;

/// Where an uncertain flip stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsure {
    /// The frame count when it became uncertain.
    Waiting(u32),
    /// The ring was rewritten to point wholly at `target` (and written back) at frame count `since`: one more counted frame
    /// and every frame the engine scans is `target`'s.
    Settling { target: usize, since: u32 },
}

/// Who owns the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The kernel's status screen draws, into `front()`: before gfx first asks BACK, and again after gfx failed.
    Kernel,
    Gfx,
    /// gfx failed for good while it owned the screen: the status screen is being drawn whole into the back buffer and
    /// flipped; the kernel draws again (`Kernel`) once that flip has landed.
    Diag,
}

/// gfx's window as it crosses harts (#790): core 0 writes it while it handles a gfx call, core 1 applies it to gfx's view
/// when it next runs the process. `want` is 0 for closed, else the buffer + 1; `seq` counts changes, so core 1 re-applies
/// only when something changed. Core 0 stores `want` before `seq` (Release), core 1 loads `seq` before `want` (Acquire):
/// a core 1 that sees a sequence number sees the window that came with it, or a later one. gfx cannot run between a
/// change and its apply, because the change is made while gfx is blocked in the call that caused it.
pub struct WindowCell {
    want: AtomicU32,
    seq: AtomicU32,
}

impl WindowCell {
    pub const fn new() -> Self {
        WindowCell { want: AtomicU32::new(0), seq: AtomicU32::new(0) }
    }

    /// Core 0: open the window onto `buffer`, or close it.
    pub fn set(&self, buffer: Option<usize>) {
        self.want.store(buffer.map_or(0, |b| b as u32 + 1), Release);
        self.seq.fetch_add(1, Release);
    }

    /// `apply` for process `proc_pid` only when it is the gfx service (`gfx_pid`, 0: none running). Every other process
    /// is left alone, so the window can only ever reach gfx's own view (rev-790 M4: gated on the pid, not an index).
    pub fn apply_for(&self, gfx_pid: u32, proc_pid: u32, seen: &AtomicU32, view: &mut View) -> bool {
        gfx_pid != 0 && proc_pid == gfx_pid && self.apply(seen, view)
    }

    /// Core 1, about to run gfx: if the window changed since `seen` (the last sequence applied, plus one, so 0 means
    /// never), put it in `view`. A window the view cannot take is closed instead, so gfx faults on its first write
    /// rather than run with the wrong one. True when the view changed.
    pub fn apply(&self, seen: &AtomicU32, view: &mut View) -> bool {
        let seq = self.seq.load(Acquire).wrapping_add(1);
        if seen.load(Relaxed) == seq {
            return false;
        }
        let region = self.want.load(Acquire).checked_sub(1).and_then(|b| gfxwin::window_region(b as usize));
        if view.set_fb_window(region).is_err() {
            let _ = view.set_fb_window(None);
        }
        seen.store(seq, Relaxed);
        true
    }
}

impl Default for WindowCell {
    fn default() -> Self {
        Self::new()
    }
}

/// What the kernel glue asks of the display service, so an image without it (the compositor bench, which has its own
/// display owner and no room) can name `Absent` instead.
pub trait Control {
    /// May the kernel's status screen draw?
    fn kernel_draws(&self) -> bool;
    /// The buffer on the glass: where the status screen draws.
    fn front(&self) -> usize;
    fn gfx_up(&mut self);
    fn gfx_down(&mut self, for_good: bool);
    /// One serve round (`DispSvc::step`).
    fn step(&mut self);
}

/// No display service: every id is absent (as `ipc::NoServices`), the kernel draws.
#[derive(Clone, Copy, Debug, Default)]
pub struct Absent;
impl Services for Absent {
    fn exists(&self, _: u16) -> bool {
        false
    }
    fn call(&mut self, _: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], _: usize, _: Moved, _: bool) -> SvcOut {
        SvcOut::Fail(err::ENOENT)
    }
    fn cancel(&mut self, _: u16, _: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _: u16, _: &ConnInfo) {}
    fn rejected(&mut self, _: u16, _: Moved) {}
    fn poll(&mut self, _: &mut dyn FnMut(u16, SvcEvent)) {}
}
impl Control for Absent {
    fn kernel_draws(&self) -> bool {
        true
    }
    fn front(&self) -> usize {
        0
    }
    fn gfx_up(&mut self) {}
    fn gfx_down(&mut self, _: bool) {}
    fn step(&mut self) {}
}

impl<H: Host> Control for DispSvc<H> {
    fn kernel_draws(&self) -> bool {
        DispSvc::kernel_draws(self)
    }
    fn front(&self) -> usize {
        DispSvc::front(self)
    }
    fn gfx_up(&mut self) {
        DispSvc::gfx_up(self)
    }
    fn gfx_down(&mut self, for_good: bool) {
        DispSvc::gfx_down(self, for_good)
    }
    fn step(&mut self) {
        DispSvc::step(self)
    }
}

pub struct DispSvc<H: Host> {
    pub host: H,
    front: usize,
    pending: Option<usize>,
    /// The pending flip is uncertain (`FlipError::Unsure`): the ring in PSRAM may hold a mix of old and new items, so the
    /// engine shows either buffer from frame to frame until the ring is made whole (#795, rev-790 L8).
    unsure: Option<Unsure>,
    /// Failed restores in a row for the current uncertain flip.
    restore_fails: u32,
    /// The buffer gfx's window is open onto.
    window: Option<usize>,
    owner: Owner,
    /// The diagnostics frame still has to be drawn.
    diag_due: bool,
    /// gfx is out of restarts: BACK is refused for good.
    failed: bool,
}

impl<H: Host> DispSvc<H> {
    pub fn new(host: H) -> Self {
        DispSvc {
            host,
            front: 0,
            pending: None,
            unsure: None,
            restore_fails: 0,
            window: None,
            owner: Owner::Kernel,
            diag_due: false,
            failed: false,
        }
    }

    pub fn owner(&self) -> Owner {
        self.owner
    }

    /// May the kernel's status screen draw (into `front()`)? Before gfx owns the display, and again after it failed.
    pub fn kernel_draws(&self) -> bool {
        self.owner == Owner::Kernel
    }

    /// The buffer on the glass (the one scan-out reads, or is being left).
    pub fn front(&self) -> usize {
        self.front
    }

    /// The gfx process (re)started: its view is fresh, so no window is open; the screen stays as it was.
    pub fn gfx_up(&mut self) {
        self.window = None;
        self.host.window(None);
    }

    /// The gfx process ended. `for_good`: out of restarts, the kernel takes the screen back with the diagnostics frame.
    /// A restart keeps the last frame (nothing is drawn), but the window and the focus go.
    pub fn gfx_down(&mut self, for_good: bool) {
        self.window = None;
        self.host.window(None);
        self.host.focus(None);
        if for_good {
            self.failed = true;
            // gfx never took the screen: the live status screen is already on it, nothing to flip (rev-790 M3)
            if self.owner == Owner::Gfx {
                self.owner = Owner::Diag;
                self.diag_due = true;
            }
        }
    }

    /// One serve round: a queued flip lands when the host sees the engine on its buffer, and the diagnostics frame is
    /// drawn into the back buffer once no flip is in flight (a refusal is tried again).
    pub fn step(&mut self) {
        if let Some(b) = self.pending {
            match self.unsure {
                None => {
                    if self.host.scanning(b) {
                        self.landed(b);
                    }
                }
                Some(u) => self.step_unsure(b, u),
            }
        }
        // the diagnostics frame goes into the back buffer once no flip is in flight; a refusal is tried again
        if self.diag_due && self.pending.is_none() {
            let b = self.front ^ 1;
            match self.host.show_diag(b) {
                Ok(()) => {
                    self.diag_due = false;
                    self.pending = Some(b);
                }
                Err(FlipError::Unsure(_)) => {
                    self.diag_due = false;
                    self.pending = Some(b);
                    self.unsure = Some(Unsure::Waiting(self.host.frames()));
                }
                Err(FlipError::Refused(_)) => {}
            }
        }
    }

    /// The pending flip to `b` has landed: it is the front now.
    fn landed(&mut self, b: usize) {
        self.front = b;
        self.pending = None;
        self.unsure = None;
        // the diagnostics frame is on the glass: the kernel's status screen goes on from it
        if self.owner == Owner::Diag && !self.diag_due {
            self.owner = Owner::Kernel;
        }
    }

    /// One write-back attempt. After `RESTORE_GIVE_UP` failures in a row the sync is dead: the flip is dropped and the
    /// screen goes back to the kernel's status screen in `front` (#798, #799), with one log line from the host.
    fn restore(&mut self, target: usize) -> bool {
        if self.host.restore(target) {
            self.restore_fails = 0;
            return true;
        }
        self.restore_fails += 1;
        if self.restore_fails >= RESTORE_GIVE_UP {
            self.restore_fails = 0;
            self.pending = None;
            self.unsure = None;
            self.diag_due = false;
            self.failed = true;
            self.owner = Owner::Kernel;
            self.window = None;
            self.host.window(None);
            self.host.sync_dead();
        }
        false
    }

    /// An uncertain flip. The ring may mix old and new items, so the engine can show `b` one frame in several: neither a
    /// sighting of `b` nor the passing of frames settles it. Either way the ring is rewritten wholly (at `b` if the engine
    /// was seen on it, else back at the front) and written back, and only a counted frame after that write-back is trusted.
    /// A failed write-back changes nothing and is tried again next round.
    fn step_unsure(&mut self, b: usize, u: Unsure) {
        let frames = self.host.frames();
        let seen = self.host.scanning(b);
        match u {
            Unsure::Waiting(at) => {
                let expired = frames.wrapping_sub(at) >= UNSURE_FRAMES;
                if seen || expired {
                    let target = if seen { b } else { self.front };
                    if self.restore(target) {
                        self.unsure = Some(Unsure::Settling { target, since: self.host.frames() });
                    }
                }
            }
            Unsure::Settling { target, since } => {
                if seen && target != b {
                    // the engine took the new buffer after all: make that whole instead
                    if self.restore(b) {
                        self.unsure = Some(Unsure::Settling { target: b, since: self.host.frames() });
                    }
                } else if frames.wrapping_sub(since) >= 1 {
                    if target == b {
                        self.landed(b);
                    } else {
                        // the engine stayed on the front buffer: the flip is over, BACK is free again; a diagnostics
                        // flip that never showed is drawn again
                        self.pending = None;
                        self.unsure = None;
                        if self.owner == Owner::Diag {
                            self.diag_due = true;
                        }
                    }
                }
            }
        }
    }

    fn back(&mut self) -> Result<Reply, isize> {
        if self.failed {
            return Err(err::EBUSY);
        }
        // the buffer follows the flip state and nothing else (rev-632a L2)
        let b = gfxwin::back_buffer(self.front, self.pending.is_some()).ok_or(err::EBUSY)?;
        self.owner = Owner::Gfx;
        self.window = Some(b);
        self.host.window(self.window);
        Ok(Reply::Back { buffer: b as u8 })
    }

    fn flip(&mut self, first: u16, rows: u16) -> Result<Reply, isize> {
        let (Some(b), None) = (self.window, self.pending) else { return Err(err::EBUSY) };
        let span = gfxwin::span_bytes(first as u32, rows as u32).ok_or(err::EINVAL)?;
        // closed before the hardware hears of it: from here gfx has no window until it asks again
        self.window = None;
        self.host.window(None);
        match self.host.flip(b, span) {
            Ok(()) => {}
            Err(FlipError::Refused(e)) => return Err(e),
            Err(FlipError::Unsure(e)) => {
                self.pending = Some(b);
                self.unsure = Some(Unsure::Waiting(self.host.frames()));
                return Err(e);
            }
        }
        self.pending = Some(b);
        Ok(Reply::Flipped)
    }
}

impl<H: Host> Services for DispSvc<H> {
    fn exists(&self, service: u16) -> bool {
        service == id::DISPLAY
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let (h, req) = match decode::<Request>(&buf[..len]) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // the manifest mask got the caller to the service; only the gfx process may use it
        if !self.host.is_gfx(c.pid) {
            return SvcOut::Fail(err::EPERM);
        }
        let r = match req {
            Request::Back => self.back(),
            Request::Flip { first, rows } => self.flip(first, rows),
            Request::Focus { pid } => {
                self.host.focus((pid != 0).then_some(pid));
                Ok(Reply::Focused)
            }
            Request::Reclaim => Ok(Reply::Reclaim { due: self.host.take_reclaim() }),
        };
        match r {
            Ok(rep) => match encode_at(&rep, h.version, h.txn, buf) {
                Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
                Err(_) => SvcOut::Fail(err::EINVAL),
            },
            Err(e) => SvcOut::Fail(e),
        }
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, _c: &ConnInfo) {}

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {
        self.step();
    }
}

#[cfg(test)]
mod tests;
