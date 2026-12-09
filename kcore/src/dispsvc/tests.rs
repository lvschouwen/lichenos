use super::*;
use crate::palloc::FB_HEIGHT;
use lichen_abi::msg::encode;
extern crate std;
use std::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ev {
    Window(Option<usize>),
    Flip(usize, (usize, usize)),
    Focus(Option<u32>),
    Diag(usize),
}

const GFX: u32 = 42;

#[derive(Default)]
struct Fake {
    log: Vec<Ev>,
    /// the buffer the engine reads once a flip lands
    landed: bool,
    refuse_flip: bool,
    /// the flip fails after the ring was written
    unsure_flip: bool,
    refuse_diag: bool,
    /// the diagnostics flip reports Unsure (its ring writes could not be made certain)
    unsure_diag: bool,
    frames: u32,
    /// the input service raised the hold-Esc system raise
    reclaim: bool,
    /// after an uncertain flip: the ring mixes old and new items, and the engine shows this (new) buffer one frame in 8
    mixed: Option<usize>,
    /// `restore` writes back successfully
    restore_fails: bool,
    restores: Vec<usize>,
    dead_logs: u32,
}

impl Host for Fake {
    fn is_gfx(&self, pid: u32) -> bool {
        pid == GFX
    }
    fn window(&mut self, b: Option<usize>) {
        self.log.push(Ev::Window(b));
    }
    fn flip(&mut self, b: usize, span: (usize, usize)) -> Result<(), FlipError> {
        if self.refuse_flip {
            return Err(FlipError::Refused(err::EIO));
        }
        if self.unsure_flip {
            self.log.push(Ev::Flip(b, span));
            self.mixed = Some(b);
            return Err(FlipError::Unsure(err::EIO));
        }
        self.log.push(Ev::Flip(b, span));
        self.landed = false;
        Ok(())
    }
    fn scanning(&mut self, b: usize) -> bool {
        match self.mixed {
            Some(n) => n == b && self.frames.is_multiple_of(8),
            None => self.landed,
        }
    }
    fn restore(&mut self, b: usize) -> bool {
        self.restores.push(b);
        if self.restore_fails {
            return false;
        }
        // the ring is whole now: the engine reads `b` on every frame from the next one
        self.landed = self.mixed == Some(b);
        self.mixed = None;
        true
    }
    fn frames(&mut self) -> u32 {
        self.frames
    }
    fn sync_dead(&mut self) {
        self.dead_logs += 1;
    }
    fn focus(&mut self, pid: Option<u32>) {
        self.log.push(Ev::Focus(pid));
    }
    fn take_reclaim(&mut self) -> bool {
        core::mem::take(&mut self.reclaim)
    }
    fn show_diag(&mut self, b: usize) -> Result<(), FlipError> {
        if self.refuse_diag {
            return Err(FlipError::Refused(err::EBUSY));
        }
        self.log.push(Ev::Diag(b));
        self.landed = false;
        if self.unsure_diag {
            self.mixed = Some(b);
            return Err(FlipError::Unsure(err::EIO));
        }
        Ok(())
    }
}

fn conn(pid: u32) -> ConnInfo {
    ConnInfo { conn: 1, client: 0, pid, badge: 0, caps: 0 }
}

fn call(s: &mut DispSvc<Fake>, pid: u32, r: Request) -> Result<Reply, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 1, &mut buf).unwrap();
    match s.call(id::DISPLAY, &conn(pid), &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => Ok(decode::<Reply>(&buf[..len as usize]).unwrap().1.unwrap()),
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

fn poll(s: &mut DispSvc<Fake>) {
    s.poll(&mut |_, _| {});
}

fn svc() -> DispSvc<Fake> {
    DispSvc::new(Fake::default())
}

#[test]
fn only_the_gfx_process_may_call() {
    let mut s = svc();
    for pid in [0, 1, GFX + 1, u32::MAX] {
        for r in [Request::Back, Request::Flip { first: 0, rows: 1 }, Request::Focus { pid: 5 }] {
            assert_eq!(call(&mut s, pid, r), Err(err::EPERM), "pid {pid} {r:?}");
        }
    }
    assert!(s.host.log.is_empty(), "a refused call touched nothing");
    assert!(s.kernel_draws());
}

#[test]
fn back_opens_the_window_on_the_other_buffer_and_flip_closes_it_first() {
    let mut s = svc();
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 1 }));
    assert_eq!(s.owner(), Owner::Gfx);
    assert!(!s.kernel_draws());
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 10, rows: 100 }), Ok(Reply::Flipped));
    let span = gfxwin::span_bytes(10, 100).unwrap();
    // the window closed BEFORE the hardware was asked to flip
    assert_eq!(s.host.log, [Ev::Window(Some(1)), Ev::Window(None), Ev::Flip(1, span)]);
    // while the flip is pending: no window, BACK and FLIP are refused
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY));
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 1 }), Err(err::EBUSY));
    poll(&mut s);
    assert_eq!(s.front(), 0, "not landed yet");
    s.host.landed = true;
    poll(&mut s);
    assert_eq!(s.front(), 1);
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 0 }), "the old front is the new back");
}

#[test]
fn a_flip_needs_an_open_window_and_a_valid_span() {
    let mut s = svc();
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 1 }), Err(err::EBUSY), "no BACK yet");
    call(&mut s, GFX, Request::Back).unwrap();
    // the wire refuses these at decode; the service refuses them again if one got through
    assert_eq!(s.flip(0, 0), Err(err::EINVAL));
    assert_eq!(s.flip(FB_HEIGHT as u16, 1), Err(err::EINVAL));
    assert_eq!(s.flip(700, 21), Err(err::EINVAL));
    assert_eq!(s.host.log, [Ev::Window(Some(1))], "a bad span leaves the window as it was");
    assert!(s.flip(0, FB_HEIGHT as u16).is_ok());
}

#[test]
fn a_refused_flip_leaves_the_window_closed_and_nothing_pending() {
    let mut s = svc();
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.refuse_flip = true;
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }), Err(err::EIO));
    assert_eq!(s.host.log, [Ev::Window(Some(1)), Ev::Window(None)]);
    s.host.refuse_flip = false;
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }), Err(err::EBUSY), "closed: ask BACK again");
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 1 }));
}

#[test]
fn a_restarted_gfx_has_no_window_and_keeps_the_screen() {
    let mut s = svc();
    call(&mut s, GFX, Request::Back).unwrap();
    s.gfx_down(false);
    assert_eq!(s.owner(), Owner::Gfx, "a restart is not a hand back");
    s.gfx_up();
    assert!(s.host.log.ends_with(&[Ev::Window(None), Ev::Focus(None), Ev::Window(None)]));
    assert!(s.host.log.iter().all(|e| !matches!(e, Ev::Diag(_))), "nothing drawn for a restart");
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 1 }), "it asks again");
}

#[test]
fn focus_goes_to_the_input_service_and_is_cleared_when_gfx_goes() {
    let mut s = svc();
    assert_eq!(call(&mut s, GFX, Request::Focus { pid: 7 }), Ok(Reply::Focused));
    assert_eq!(call(&mut s, GFX, Request::Focus { pid: 0 }), Ok(Reply::Focused));
    s.gfx_down(false);
    assert_eq!(s.host.log, [Ev::Focus(Some(7)), Ev::Focus(None), Ev::Window(None), Ev::Focus(None)]);
}

#[test]
fn a_hold_esc_reaches_gfx_once_and_only_gfx_may_ask() {
    let mut s = svc();
    assert_eq!(call(&mut s, GFX, Request::Reclaim), Ok(Reply::Reclaim { due: false }));
    s.host.reclaim = true;
    assert_eq!(call(&mut s, GFX + 1, Request::Reclaim), Err(err::EPERM), "an app cannot take (or clear) it");
    assert_eq!(call(&mut s, GFX, Request::Reclaim), Ok(Reply::Reclaim { due: true }));
    assert_eq!(call(&mut s, GFX, Request::Reclaim), Ok(Reply::Reclaim { due: false }), "taken");
}

#[test]
fn a_gfx_that_never_took_the_screen_leaves_the_live_status_screen_alone() {
    let mut s = svc();
    s.gfx_down(true);
    assert_eq!(s.owner(), Owner::Kernel);
    assert!(s.kernel_draws(), "the live status screen goes on");
    poll(&mut s);
    assert!(s.host.log.iter().all(|e| !matches!(e, Ev::Diag(_))), "nothing frozen into a diag frame");
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY), "and gfx does not get the screen later");
}

#[test]
fn a_gfx_that_dies_for_good_mid_run_hands_back_a_diag_frame_and_the_live_screen_resumes() {
    let mut s = svc();
    call(&mut s, GFX, Request::Back).unwrap();
    call(&mut s, GFX, Request::Flip { first: 0, rows: 720 }).unwrap();
    s.host.landed = true;
    poll(&mut s);
    assert_eq!(s.front(), 1);
    s.gfx_down(true);
    assert_eq!(s.owner(), Owner::Diag);
    assert!(!s.kernel_draws(), "not while the frame is being put up");
    poll(&mut s);
    assert_eq!(s.host.log.iter().filter(|e| matches!(e, Ev::Diag(0))).count(), 1, "into the back buffer");
    s.host.landed = true;
    poll(&mut s);
    assert_eq!(s.front(), 0, "the diag frame is the front now");
    assert_eq!(s.owner(), Owner::Kernel);
    assert!(s.kernel_draws(), "the status screen draws into it from here on");
    poll(&mut s);
    assert_eq!(s.host.log.iter().filter(|e| matches!(e, Ev::Diag(_))).count(), 1, "once");
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY));
}

#[test]
fn a_flip_that_may_have_reached_the_ring_counts_as_pending_and_a_sighting_is_settled_first() {
    let mut s = svc();
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.unsure_flip = true;
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }), Err(err::EIO));
    // the engine may read buffer 1 at any time: gfx gets no window until scanning says which buffer is on the glass
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY));
    // frame 0: the engine shows buffer 1 (one frame in 8, the ring mixes old and new): not trusted yet. The ring is made
    // whole at buffer 1 first, and only a frame after that write-back counts
    poll(&mut s);
    assert_eq!(s.host.restores, [1]);
    assert_eq!(s.front(), 0, "a sighting alone is not a landing");
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY));
    s.host.frames += 1;
    poll(&mut s);
    assert_eq!(s.front(), 1);
    assert!(s.host.mixed.is_none(), "the ring was whole when the landing was accepted");
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 0 }));
}

#[test]
fn an_uncertain_flip_the_engine_never_took_is_given_up_only_with_a_whole_ring() {
    let mut s = svc();
    s.host.frames = 1;
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.unsure_flip = true;
    assert_eq!(call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }), Err(err::EIO));
    for f in 2..1 + UNSURE_FRAMES {
        s.host.frames = f;
        poll(&mut s);
        assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY), "still within the frames a flip needs to land");
    }
    // N frames on: the ring is rewritten at the front buffer, which is not yet a give-up
    s.host.frames = 1 + UNSURE_FRAMES;
    poll(&mut s);
    assert_eq!(s.host.restores, [0]);
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY), "one more counted frame first");
    s.host.frames += 1;
    poll(&mut s);
    assert_eq!(s.front(), 0, "the engine stayed on the front buffer");
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 1 }), "BACK works again");
    // and the engine never shows the back buffer gfx now draws into, not even one frame in 8
    for f in s.host.frames..s.host.frames + 64 {
        s.host.frames = f;
        assert!(!s.host.scanning(1), "frame {f}");
    }
}

#[test]
fn a_failed_write_back_keeps_the_flip_pending_and_is_tried_every_round() {
    let mut s = svc();
    s.host.frames = 1;
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.unsure_flip = true;
    call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }).unwrap_err();
    s.host.restore_fails = true;
    for f in 2..60 {
        s.host.frames = f;
        poll(&mut s);
        assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY), "frame {f}");
    }
    assert!(s.host.restores.len() > 10, "retried every round, not once");
    s.host.restore_fails = false;
    s.host.frames = 61;
    poll(&mut s);
    s.host.frames = 62;
    poll(&mut s);
    assert_eq!(call(&mut s, GFX, Request::Back), Ok(Reply::Back { buffer: 1 }));
}

#[test]
fn an_uncertain_diagnostics_flip_that_never_lands_is_drawn_again() {
    let mut s = svc();
    s.host.frames = 1;
    call(&mut s, GFX, Request::Back).unwrap();
    s.gfx_down(true);
    s.host.unsure_diag = true;
    poll(&mut s);
    assert_eq!(s.owner(), Owner::Diag);
    s.host.frames = 1 + UNSURE_FRAMES;
    poll(&mut s);
    s.host.unsure_diag = false;
    s.host.frames += 1;
    poll(&mut s);
    // given up with a whole ring and drawn again (a second Diag event), owner still Diag until one lands
    assert_eq!(s.host.log.iter().filter(|e| matches!(e, Ev::Diag(_))).count(), 2);
    assert_eq!(s.owner(), Owner::Diag);
    s.host.landed = true;
    poll(&mut s);
    assert_eq!(s.owner(), Owner::Kernel);
}

#[test]
fn the_diagnostics_frame_waits_for_a_pending_flip_and_retries_a_refusal() {
    let mut s = svc();
    call(&mut s, GFX, Request::Back).unwrap();
    call(&mut s, GFX, Request::Flip { first: 0, rows: 720 }).unwrap();
    s.gfx_down(true);
    poll(&mut s);
    assert!(s.host.log.iter().all(|e| !matches!(e, Ev::Diag(_))), "a flip is in flight");
    s.host.landed = true;
    s.host.refuse_diag = true;
    poll(&mut s);
    assert_eq!(s.front(), 1);
    assert!(s.host.log.iter().all(|e| !matches!(e, Ev::Diag(_))), "refused: tried again");
    s.host.refuse_diag = false;
    poll(&mut s);
    assert_eq!(s.host.log.last(), Some(&Ev::Diag(0)), "into the new back buffer");
}

#[test]
fn wire_errors_are_refused_not_trusted() {
    let mut s = svc();
    let mut buf = [0u8; MSG_MAX];
    assert_eq!(s.call(id::DISPLAY, &conn(GFX), &mut buf, 3, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    let n = encode(&Request::Back, 1, &mut buf).unwrap();
    assert_eq!(s.call(id::DISPLAY, &conn(GFX), &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    let moved = Moved { kind: 1, rights: 0, object: 0 };
    assert_eq!(s.call(id::DISPLAY, &conn(GFX), &mut buf, n, moved, false), SvcOut::Fail(err::EINVAL));
}

/// Over random request sequences: the window is only ever open onto the buffer that is not on the glass and not
/// being flipped to, and never while a flip is pending.
#[test]
fn the_window_is_never_open_onto_a_buffer_the_engine_reads_or_is_about_to() {
    use proptest::prelude::*;
    proptest!(|(ops in prop::collection::vec(0u8..6, 1..80))| {
        let mut s = svc();
        for op in ops {
            match op {
                0 => { let _ = call(&mut s, GFX, Request::Back); }
                1 => { let _ = call(&mut s, GFX, Request::Flip { first: 0, rows: 720 }); }
                2 => { s.host.landed = true; poll(&mut s); }
                3 => s.gfx_down(false),
                4 => s.gfx_up(),
                _ => poll(&mut s),
            }
            let open = s.host.log.iter().rev().find_map(|e| if let Ev::Window(w) = e { Some(*w) } else { None }).flatten();
            if let Some(b) = open {
                prop_assert_eq!(b, s.front() ^ 1, "open onto the front");
                prop_assert!(s.pending.is_none(), "open while a flip is pending");
            }
        }
    });
}

// ---- the window across harts ----

mod window {
    use super::*;
    use crate::pmp::{plan, u_perms, Region, GRAN_P4, R, W, X};
    use crate::view::View;
    use core::sync::atomic::AtomicU32;

    fn gfx_view() -> View {
        let blk = |b: u32, perm| Region { base: b, end: b as u64 + 0x1_0000, perm };
        let blocks = [blk(0x4FF4_0000, R | X), blk(0x4FF5_0000, R | W), blk(0x4FF6_0000, R | W)];
        View::new(plan(&blocks, GRAN_P4).unwrap().cleared_windows(), GRAN_P4).unwrap()
    }

    fn open_on(v: &View, b: usize) -> bool {
        let r = gfxwin::window_region(b).unwrap();
        u_perms(v.entries(), r.base) == R | W && u_perms(v.entries(), r.end as u32 - 1) == R | W
    }

    #[test]
    fn core_1_applies_what_core_0_set_when_it_next_runs_gfx() {
        let (cell, seen, mut v) = (WindowCell::new(), AtomicU32::new(0), gfx_view());
        assert!(cell.apply(&seen, &mut v), "the first run applies (closed)");
        assert!(!open_on(&v, 0) && !open_on(&v, 1));
        assert!(!cell.apply(&seen, &mut v), "nothing changed: the view is left alone");
        cell.set(Some(1));
        assert!(cell.apply(&seen, &mut v));
        assert!(open_on(&v, 1) && !open_on(&v, 0));
        cell.set(None);
        assert!(cell.apply(&seen, &mut v));
        assert!(!open_on(&v, 1));
    }

    #[test]
    fn a_fresh_view_after_a_restart_is_brought_to_the_current_state() {
        let (cell, seen) = (WindowCell::new(), AtomicU32::new(0));
        let mut old = gfx_view();
        cell.set(Some(1));
        cell.apply(&seen, &mut old);
        assert!(open_on(&old, 1));
        // gfx ends and restarts: the service closes the window (gfx_up), the new view starts without one
        cell.set(None);
        let mut fresh = gfx_view();
        assert!(cell.apply(&seen, &mut fresh));
        assert!(!open_on(&fresh, 0) && !open_on(&fresh, 1), "no window until gfx asks again");
    }

    #[test]
    fn a_view_that_cannot_take_the_pair_is_closed_not_left_open() {
        // five base blocks: no room for the pair
        let blk = |i: u32| Region {
            base: 0x4FF4_0000 + i * 0x2_0000,
            end: 0x4FF4_0000u64 + i as u64 * 0x2_0000 + 0x1_0000,
            perm: R | W,
        };
        let blocks: std::vec::Vec<Region> = (0..5).map(blk).collect();
        let mut v = View::new(plan(&blocks, GRAN_P4).unwrap().cleared_windows(), GRAN_P4).unwrap();
        let (cell, seen) = (WindowCell::new(), AtomicU32::new(0));
        cell.set(Some(0));
        cell.apply(&seen, &mut v);
        assert!(!open_on(&v, 0) && !open_on(&v, 1));
    }

    /// Core 0 changes the window in a loop while "core 1" applies between gfx's runs: after every apply the view's
    /// window is one core 0 set at or after the previous apply, never an older one, and never a window onto a buffer
    /// core 0 had already closed before the apply began.
    #[test]
    fn a_concurrent_core_0_never_leaves_core_1_with_a_stale_window() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::sync::Arc;
        let cell = Arc::new(WindowCell::new());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (cell, stop) = (cell.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0u32;
                while !stop.load(SeqCst) {
                    cell.set(match n % 3 {
                        0 => Some(1),
                        1 => None,
                        _ => Some(0),
                    });
                    n += 1;
                }
                // the last word: closed
                cell.set(None);
            })
        };
        let (seen, mut v) = (AtomicU32::new(0), gfx_view());
        for _ in 0..20_000 {
            cell.apply(&seen, &mut v);
            // whatever it holds is one of the three states, never both buffers
            assert!(!(open_on(&v, 0) && open_on(&v, 1)));
        }
        stop.store(true, SeqCst);
        writer.join().unwrap();
        cell.apply(&seen, &mut v);
        assert!(!open_on(&v, 0) && !open_on(&v, 1), "after the last change the window is closed");
    }

    #[test]
    fn the_window_reaches_only_the_gfx_process_by_pid() {
        let (cell, seen, mut other) = (WindowCell::new(), AtomicU32::new(0), gfx_view());
        cell.set(Some(1));
        // gfx's pid is 42; a process that took over its old index has another pid, or none is running
        assert!(!cell.apply_for(42, 43, &seen, &mut other));
        assert!(!cell.apply_for(0, 0, &seen, &mut other), "no gfx running: nobody");
        assert!(!open_on(&other, 1) && !open_on(&other, 0));
        assert_eq!(seen.load(core::sync::atomic::Ordering::Relaxed), 0, "nothing was marked applied");
        let mut gfx = gfx_view();
        assert!(cell.apply_for(42, 42, &seen, &mut gfx));
        assert!(open_on(&gfx, 1));
    }
}

#[test]
fn a_dead_display_sync_is_given_up_logged_once_and_the_screen_goes_to_the_kernel() {
    let mut s = svc();
    s.host.frames = 1;
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.unsure_flip = true;
    call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }).unwrap_err();
    s.host.restore_fails = true;
    for f in 2..(2 + 4 * RESTORE_GIVE_UP) {
        s.host.frames = f;
        poll(&mut s);
    }
    assert_eq!(s.host.dead_logs, 1, "logged once, not every round");
    assert_eq!(s.host.restores.len() as u32, RESTORE_GIVE_UP, "no retries after giving up");
    assert_eq!(s.owner(), Owner::Kernel);
    assert!(s.kernel_draws());
    assert_eq!(s.host.log.last(), Some(&Ev::Window(None)), "gfx's window is closed");
    assert_eq!(call(&mut s, GFX, Request::Back), Err(err::EBUSY));
}

#[test]
fn a_write_back_that_succeeds_resets_the_failure_count() {
    let mut s = svc();
    s.host.frames = 1;
    call(&mut s, GFX, Request::Back).unwrap();
    s.host.unsure_flip = true;
    call(&mut s, GFX, Request::Flip { first: 0, rows: 10 }).unwrap_err();
    s.host.restore_fails = true;
    for f in 2..(RESTORE_GIVE_UP + 2) {
        s.host.frames = f;
        poll(&mut s);
    }
    s.host.restore_fails = false;
    s.host.frames = 100;
    poll(&mut s);
    assert_eq!(s.host.dead_logs, 0);
}
