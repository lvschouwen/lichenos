//! The compositor service (#632; feature `compositor-bench` until apps can reach it, never release): surfaces of
//! their owners composited into the back framebuffer and flipped to the glass. The logic is lichen-gfx's `Compositor`
//! and `Flip` (host-tested); this file owns the surfaces' memory, the two framebuffers and the flip.
//!
//! Double-buffered over a scan-out ring: the DW-GDMA runs in list mode over `RING` items in FB0's slack (set up by
//! `display::ring`). A running channel's registers cannot be written (M-4), but the items are memory the engine
//! fetches at each frame's end, so a flip is "rewrite every item's source and write them back": the frame after the
//! next item fetch comes from the new buffer. The flip has landed when the engine's live source address (SAR, read
//! only) lies in the new buffer; only then is the old front drawn into. The engine leaves the items valid (ring probe
//! ac783b6a), so nothing re-arms them between flips.
//!
//! One serve round (`poll`, core 0, from the serve loop in place of the status screen):
//! 1. a pending flip lands when SAR is in its buffer;
//! 2. the test clients draw and present (`clients`);
//! 3. with no flip pending and damage on the back buffer: compose it through `FrameMut` (rows written back), point the
//!    ring at it and queue the flip. Never a wait for a frame boundary.
//!
//! Tearing is checked without eyes (`comp.tear`): SAR is read before and after every compose; inside the buffer being
//! drawn it is a tear (the glass showed a half-drawn frame).
//!
//! The app-facing path is `create`, `release`, `damage`, `present`, `focus`, `owner_ended`: the gfx protocol's
//! operations (lichen-abi `svc::gfx`) with the caller's owner. The owner is the client's process id (`ConnInfo.pid`
//! of #625's in-kernel service calls; team-lead 2026-12-07, shared with the input service #633): one process with two
//! connections is one owner, `focus` answers a pid, and `owner_ended` takes the pid of a process that ended. The test
//! clients use pids 101 and 102, which no process has. A surface's pixels are a `SurfaceMem`, which today
//! only the kernel's test clients make (a kernel PSRAM block each); #626's shared-memory grant becomes one: resolved
//! to a base and length, pinned while the surface lives, revoked from the client on release or its end.
use super::display;
use crate::global::Global;
use crate::platform::hw;
use crate::{kcheck, kprintln};
use hw::dma::ScanoutBuf;
use hw::dsi::video;
use lichen_gfx::{Canvas, Compositor, Error, Flip, Layout, Rect, SURFACES};
use lichen_kcore::check::Verdict::{Fail, Pass};
use lichen_kcore::palloc::{Handle, Kind, Life, Purpose, CACHED_BASE};

/// A surface's pixels: RGB565, rows of the surface's width, at a cached kernel address, `len` pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct SurfaceMem {
    addr: usize,
    len: usize,
    /// The PSRAM block behind it, given back on release (a #626 grant: the pin, dropped on release).
    handle: Handle,
}

impl SurfaceMem {
    /// A kernel PSRAM block of at least `px` pixels (zeroed by palloc): the bench clients' stand-in for a #626 grant.
    /// `Bench`, not `Shm`: palloc books `Shm` to apps only (BadPurpose for the kernel, bench fb55d3a3).
    fn alloc(px: usize) -> Result<SurfaceMem, lichen_kcore::palloc::Error> {
        let (handle, b) = crate::psram::alloc_kernel(Kind::Data, px * 2, Purpose::Bench, Life::Service)?;
        Ok(SurfaceMem { addr: CACHED_BASE + b.off, len: px, handle })
    }
    fn pixels(&self) -> &[u16] {
        // SAFETY: a live kernel PSRAM block of `len` pixels (`alloc`), mapped while PSRAM is up; core 0 alone reads
        // and writes it, and never while a `pixels_mut` view lives (one serve round does one or the other).
        unsafe { core::slice::from_raw_parts(self.addr as *const u16, self.len) }
    }
    fn pixels_mut(&mut self) -> &mut [u16] {
        // SAFETY: as `pixels`; the `&mut self` makes it the only view.
        unsafe { core::slice::from_raw_parts_mut(self.addr as *mut u16, self.len) }
    }
}

struct State {
    comp: Compositor,
    flip: Flip,
    /// Composes so far, and those that found the engine reading the buffer being drawn (tears).
    composes: u32,
    tears: u32,
    /// The tear detector's self-test: it has seen the engine reading the front buffer (so a SAR read means something).
    saw_front: bool,
    /// The shown buffer's sampled-row CRC taken when its flip landed (`front_crc`), and the checks of it before the next
    /// flip: (checks, mismatches). A mismatch is a write into the buffer on the glass.
    front: Option<(usize, u32)>,
    front_checks: (u32, u32),
    /// Each composed buffer's sampled rows against the scene computed from the surfaces (`matches_scene`):
    /// (checks, mismatches). A mismatch is stale or wrong content about to be shown.
    correct: (u32, u32),
    mem: [Option<(u32, SurfaceMem)>; SURFACES],
    clients: [Client; 2],
    stats: Stats,
    /// `start` ran and the clients exist.
    up: bool,
    /// A write-back failed or the display went away: the compositor stops.
    off: bool,
}

/// Built in place (a const static, filled by `start`): a `State` on core 0's stack would cost ~6 KB of its 16 KB
/// (stack_depth, review of #632).
static STATE: Global<State> = Global::new(State::new());
/// `start` failed: it is not tried again (one FAIL row, not one per serve round).
static FAILED: Global<bool> = Global::new(false);
/// One framebuffer row for the correctness checks: a static, not 1.4 KB of stack per check.
static ROW: Global<[u16; lichen_gfx::WIDTH as usize]> = Global::new([0; lichen_gfx::WIDTH as usize]);

fn all() -> &'static mut State {
    // SAFETY: core 0's thread context only (the serve loop), never from a trap; no caller keeps the reference across a
    // call into this file.
    unsafe { STATE.get() }
}

fn state() -> Option<&'static mut State> {
    Some(all()).filter(|s| s.up)
}

fn row_buf() -> &'static mut [u16; lichen_gfx::WIDTH as usize] {
    // SAFETY: as `all`; `front_crc` and `matches_scene` are its only users and never nest.
    unsafe { ROW.get() }
}

impl State {
    const fn new() -> State {
        State {
            // Panel order (team-lead decision 2026-12-07, bench 8f687849): a compose copies runs, it does not rotate.
            comp: Compositor::new().with_layout(Layout::Panel),
            flip: Flip::new(),
            composes: 0,
            tears: 0,
            saw_front: false,
            front: None,
            front_checks: (0, 0),
            correct: (0, 0),
            mem: [None; SURFACES],
            clients: [Client {
                owner: 0,
                id: 0,
                at: Rect::SCREEN,
                period_us: 0,
                next_us: 0,
                step: 0,
                presents: 0,
                seen: u32::MAX,
            }; 2],
            stats: Stats::new(),
            up: false,
            off: false,
        }
    }

    /// A surface of `w x h` for `owner`, its pixels in `mem` (at least `w * h`). The surface id.
    fn create(&mut self, owner: u32, w: u32, h: u32, mem: SurfaceMem) -> Result<u32, Error> {
        if mem.len < w as usize * h as usize {
            return Err(Error::BadSize);
        }
        let slot = self.mem.iter().position(Option::is_none).ok_or(Error::Full)?;
        let id = self.comp.create(owner, w, h)?;
        self.mem[slot] = Some((id, mem));
        Ok(id)
    }

    /// Give back the memory of every surface the compositor no longer holds.
    fn reclaim(&mut self) {
        for i in 0..SURFACES {
            if let Some((id, m)) = self.mem[i] {
                if !self.comp.holds(id) {
                    self.mem[i] = None;
                    let _ = crate::psram::free_kernel(m.handle);
                }
            }
        }
    }
}

/// The app-facing path (#625b's gfx requests call these with the caller's process id as `owner`; #626's grant becomes
/// the `SurfaceMem`). Each answers like its `svc::gfx` operation; `Err(NoSurface)` with the compositor not running.
#[allow(dead_code)] // the gfx service's request path (#625b) is the caller; the bench clients use `State` directly
pub(super) mod api {
    use super::*;

    /// The calls that draw (create, damage, present) need a running compositor.
    fn with<R>(f: impl FnOnce(&mut State) -> Result<R, Error>) -> Result<R, Error> {
        state().filter(|s| !s.off).map_or(Err(Error::NoSurface), f)
    }
    /// The bookkeeping calls (release, owner_ended) run whenever the compositor was started, stopped or not
    /// (rev-632 L2): a stopped compositor still gives back surfaces and their memory (a #626 pin, later).
    fn books<R>(f: impl FnOnce(&mut State) -> Result<R, Error>) -> Result<R, Error> {
        state().map_or(Err(Error::NoSurface), f)
    }
    pub(in crate::prod) fn create(owner: u32, w: u32, h: u32, mem: SurfaceMem) -> Result<u32, Error> {
        with(|s| s.create(owner, w, h, mem))
    }
    pub(in crate::prod) fn release(owner: u32, id: u32) -> Result<(), Error> {
        books(|s| {
            s.comp.release(id, owner)?;
            s.reclaim();
            Ok(())
        })
    }
    pub(in crate::prod) fn damage(owner: u32, id: u32, r: Rect) -> Result<(), Error> {
        with(|s| s.comp.damage(id, owner, r))
    }
    pub(in crate::prod) fn present(owner: u32, id: u32) -> Result<u32, Error> {
        with(|s| s.comp.present(id, owner))
    }
    /// The owner of the topmost shown surface: input focus (#633 routes it). None once the compositor stopped:
    /// nothing is on the glass to type into (rev-632 L2).
    pub(in crate::prod) fn focus() -> Option<u32> {
        state().filter(|s| !s.off).and_then(|s| s.comp.focus())
    }
    /// A process ended: its surfaces go, their memory comes back.
    pub(in crate::prod) fn owner_ended(owner: u32) -> usize {
        books(|s| {
            let n = s.comp.release_owner(owner);
            s.reclaim();
            Ok(n)
        })
        .unwrap_or(0)
    }
}

fn pixels_of(mem: &[Option<(u32, SurfaceMem)>; SURFACES], id: u32) -> Option<&[u16]> {
    mem.iter().flatten().find(|(i, _)| *i == id).map(|(_, m)| m.pixels())
}

/// One test client: a surface it redraws every `period_us` with a band that moves, and presents.
#[derive(Clone, Copy)]
struct Client {
    owner: u32,
    id: u32,
    at: Rect,
    period_us: u64,
    next_us: u64,
    step: u32,
    presents: u32,
    /// A fast client's compose count at its last draw: it draws once per compose, one picture per shown frame.
    seen: u32,
}

/// The two test clients: A large and fast (every round), B overlapping it and slower (20 Hz), raised over A.
const CLIENTS: [(u32, Rect, u64); 2] =
    [(101, Rect::new(40, 80, 400, 400), 0), (102, Rect::new(300, 320, 380, 300), 50_000)];

/// Bring the compositor up with its two clients. False (and the compositor off) on any failure.
fn start() -> bool {
    let s = all();
    for (i, (owner, at, period_us)) in CLIENTS.into_iter().enumerate() {
        let mem = match SurfaceMem::alloc(at.w as usize * at.h as usize) {
            Ok(m) => m,
            Err(e) => {
                kcheck!("comp.start", Fail, "client {owner}: no PSRAM block for its surface ({e:?})");
                return abandon(s);
            }
        };
        let id = match s.create(owner, at.w, at.h, mem) {
            Ok(id) => id,
            Err(e) => {
                kcheck!("comp.start", Fail, "client {owner}: create refused ({e:?})");
                let _ = crate::psram::free_kernel(mem.handle);
                return abandon(s);
            }
        };
        let _ = s.comp.place(id, owner, at.x, at.y);
        s.clients[i] = Client { owner, id, at, period_us, next_us: 0, step: 0, presents: 0, seen: u32::MAX };
    }
    kprintln!(
        "compositor: two clients, {} and {} px surfaces",
        CLIENTS[0].1.w * CLIENTS[0].1.h,
        CLIENTS[1].1.w * CLIENTS[1].1.h
    );
    s.up = true;
    true
}

/// A start that failed half-way gives back the blocks it got. Always false.
fn abandon(s: &mut State) -> bool {
    for (_, m) in s.mem.iter_mut().filter_map(Option::take) {
        let _ = crate::psram::free_kernel(m.handle);
    }
    false
}

/// Client `c` draws its next picture in panel order (`Layout::Panel`: logical column x is the run at (w - 1 - x) * h,
/// top to bottom): background in its own colour, a vertical band 40 px wide moving 8 px per step, striped every
/// 32 rows.
fn draw(c: &mut Client, m: &mut SurfaceMem) {
    let (w, h) = (c.at.w as usize, c.at.h as usize);
    let bg = if c.owner == CLIENTS[0].0 { 0x001F } else { 0xF800 }; // blue, red
    let band = (c.step as usize * 8) % w;
    for (i, run) in m.pixels_mut().chunks_exact_mut(h).take(w).enumerate() {
        let x = w - 1 - i;
        if (band..band + 40).contains(&x) {
            run.iter_mut().enumerate().for_each(|(y, p)| *p = if y % 64 < 32 { 0xFFFF } else { 0xFFE0 });
        } else {
            run.fill(bg);
        }
    }
    c.step = c.step.wrapping_add(1);
}

/// The clients whose time has come draw (whole surface damaged) and present.
fn clients(s: &mut State, now: u64) {
    for i in 0..s.clients.len() {
        let c = &mut s.clients[i];
        // A fast client draws once per compose (its last picture reached the glass); a slow one on its period.
        let due = if c.period_us == 0 { c.seen != s.composes } else { now >= c.next_us };
        if !due {
            continue;
        }
        c.seen = s.composes;
        let Some((_, m)) = s.mem.iter_mut().flatten().find(|(id, _)| *id == c.id) else { continue };
        draw(c, m);
        c.next_us = now + c.period_us;
        let full = Rect::new(0, 0, c.at.w, c.at.h);
        if s.comp.damage(c.id, c.owner, full).is_ok() && s.comp.present(c.id, c.owner).is_ok() {
            c.presents += 1;
            if c.presents == 1 && i == 1 {
                let _ = s.comp.raise(c.id, c.owner);
            }
        }
    }
}

/// Is the engine reading buffer `b` now (its live source address inside `b`'s frame)?
fn scanning(fb: [&ScanoutBuf; 2], b: usize) -> bool {
    video::Source::from(fb[b]).offset_of(video::sar(&mut display::Board)).is_some()
}

/// Physical rows sampled by `front_crc`: through both test surfaces and the background.
const CRC_ROWS: [u32; 8] = [40, 130, 220, 310, 400, 490, 580, 670];

/// CRC-32 of `CRC_ROWS` of `fb`, read through the cache after its write-back (`ScanoutBuf::read_pixels`): a write
/// into the buffer shows in it. Uncached reads cost ~8 ms a check (bench b98c57e4), more than the frame budget.
fn front_crc(fb: &ScanoutBuf) -> u32 {
    let mut c = lichen_gfx::Crc32::new();
    let row_px = row_buf();
    for row in CRC_ROWS {
        // SAFETY: PSRAM is up (the display is); the read stays inside the frame.
        let n = unsafe { fb.read_pixels(row * lichen_gfx::WIDTH, row_px) };
        row_px[..n].iter().for_each(|p| c.bytes(&p.to_le_bytes()));
    }
    c.finish()
}

/// Do `CRC_ROWS` of `fb` hold the scene a full compose shows now (lichen-gfx `pixel_at`, computed from the surfaces,
/// no third framebuffer)? Physical row r, column c is logical (WIDTH - 1 - r, c).
fn matches_scene(fb: &ScanoutBuf, comp: &Compositor, mem: &[Option<(u32, SurfaceMem)>; SURFACES]) -> bool {
    let row_px = row_buf();
    CRC_ROWS.iter().all(|&row| {
        // SAFETY: as `front_crc`.
        let n = unsafe { fb.read_pixels(row * lichen_gfx::WIDTH, row_px) };
        let x = (lichen_gfx::WIDTH - 1 - row) as i32;
        n == row_px.len()
            && row_px.iter().enumerate().all(|(y, &p)| p == comp.pixel_at(x, y as i32, |id| pixels_of(mem, id)))
    })
}

/// `comp.correct` checks one compose in this many.
const CORRECT_EVERY: u32 = 16;

/// A `Canvas` that times its fills and blits (the PERF split of a compose).
struct Timed<'c, C: Canvas> {
    inner: &'c mut C,
    fill_us: u64,
    blit_us: u64,
    calls: u32,
}
impl<C: Canvas> Canvas for Timed<'_, C> {
    fn fill(&mut self, r: Rect, raw: u16) {
        let t = crate::timebase::now_us();
        self.inner.fill(r, raw);
        (self.fill_us, self.calls) = (self.fill_us + crate::timebase::now_us() - t, self.calls + 1);
    }
    fn blit(&mut self, r: Rect, src: &[u16], stride: usize, sx: u32, sy: u32) {
        let t = crate::timebase::now_us();
        self.inner.blit(r, src, stride, sx, sy);
        (self.blit_us, self.calls) = (self.blit_us + crate::timebase::now_us() - t, self.calls + 1);
    }
    fn blit_native(&mut self, r: Rect, src: &[u16], sw: u32, sh: u32, sx: u32, sy: u32) {
        let t = crate::timebase::now_us();
        self.inner.blit_native(r, src, sw, sh, sx, sy);
        (self.blit_us, self.calls) = (self.blit_us + crate::timebase::now_us() - t, self.calls + 1);
    }
}

/// Point the ring at buffer `b` and write it back; false when the write-back failed.
fn point(fb0: &mut ScanoutBuf, target: hw::dma::FbAddr) -> bool {
    // SAFETY: PSRAM is up (the display is), and FB0's slack holds only the ring.
    unsafe { fb0.write_ring(target) };
    crate::dma::fb_writeback(fb0, hw::dma::LLI_OFF, hw::dma::RING_BYTES).is_ok()
}

/// Step 1: land a pending flip. None with the display not up. No re-arm: the engine leaves the ring's items valid
/// (ring probe ac783b6a: still valid after 1 s and 60 flips), so the ring is written only to flip.
fn land(s: &mut State, now: u64) -> Option<bool> {
    let State { flip, stats, saw_front, front, .. } = s;
    display::with_both(|fb0, fb1| {
        if let Some(t) = flip.pending() {
            if scanning([fb0, fb1], t) && flip.land() {
                stats.shown(now);
                *front = Some((t, front_crc([&*fb0, &*fb1][t])));
            }
        } else if !*saw_front {
            *saw_front = scanning([fb0, fb1], flip.front());
        }
        true
    })
}

/// Step 3: compose the back buffer, point the ring at it, queue the flip. None with the display not up; false when a
/// write-back failed (the compositor stops).
fn compose(s: &mut State, back: usize) -> Option<bool> {
    let State { comp, mem, stats, flip, tears, composes, front, front_checks, correct, .. } = s;
    display::with_both(|fb0, fb1| {
        let t0 = crate::timebase::now_us();
        let torn = scanning([fb0, fb1], back);
        let fb = if back == 0 { &mut *fb0 } else { &mut *fb1 };
        let Some(mut f) = crate::dma::frame_mut(fb) else { return false };
        let mut tc = Timed { inner: &mut f, fill_us: 0, blit_us: 0, calls: 0 };
        let px = comp.compose(back, &mut tc, |id| pixels_of(mem, id));
        let (fill_us, blit_us, calls) = (tc.fill_us, tc.blit_us, tc.calls);
        let t1 = crate::timebase::now_us();
        if !f.commit() {
            return false;
        }
        let t2 = crate::timebase::now_us();
        *tears += (torn || scanning([fb0, fb1], back)) as u32;
        // What is about to be shown must be the scene, not a stale or partial one (buffer age, team-lead 2026-12-07).
        // Every CORRECT_EVERY-th compose only (team-lead, bench dfd049e1: an every-compose check cost 7.6 ms).
        if composes.is_multiple_of(CORRECT_EVERY) {
            correct.0 += 1;
            correct.1 += !matches_scene([&*fb0, &*fb1][back], comp, mem) as u32;
        }
        // The buffer on the glass must be as it was when its flip landed: nothing drew into it.
        if let Some((b, crc)) = *front {
            front_checks.0 += 1;
            front_checks.1 += (front_crc([&*fb0, &*fb1][b]) != crc) as u32;
        }
        let t3 = crate::timebase::now_us();
        *composes = composes.wrapping_add(1);
        stats.composed(t2 - t0, px, Split { fill_us, blit_us, calls, writeback_us: t2 - t1, check_us: t3 - t2 });
        let target = [fb0.addr(), fb1.addr()][back];
        point(fb0, target) && flip.queue()
    })
}

/// From the serve loop: one compositor round (see the module doc).
#[inline(never)] // its symbol is check.sh's marker that the compositor bench stays out of other images
pub(super) fn poll() {
    // SAFETY: core 0's thread context only, as `state`.
    let failed = unsafe { FAILED.get() };
    if *failed {
        return;
    }
    if !all().up && !start() {
        *failed = true;
        return;
    }
    let Some(s) = state() else { return };
    if s.off {
        return;
    }
    let now = crate::timebase::now_us();
    let r = match land(s, now) {
        Some(true) => {
            clients(s, now);
            match s.flip.back() {
                Some(back) if s.comp.dirty(back) => compose(s, back),
                _ => Some(true),
            }
        }
        other => other,
    };
    match r {
        Some(true) => {}
        Some(false) => {
            kcheck!("comp.run", Fail, "write-back failed: compositor stopped");
            s.off = true;
        }
        None => {
            kprintln!("compositor: display not up, stopped");
            s.off = true;
        }
    }
    report(s, now);
}

/// Compose times and the composed frame rate over a window.
/// Where one compose's time went: fills and blits (inside lichen-gfx's compose), the write-back, and the
/// correctness checks after it (bench only, outside the compose time).
#[derive(Clone, Copy, Default)]
struct Split {
    fill_us: u64,
    blit_us: u64,
    calls: u32,
    writeback_us: u64,
    check_us: u64,
}

struct Stats {
    t: [u32; 64],
    n: usize,
    px: u64,
    split: Split,
    frames0: Option<(u64, u32)>,
    reported: u32,
}

impl Stats {
    const fn new() -> Stats {
        Stats {
            t: [0; 64],
            n: 0,
            px: 0,
            split: Split { fill_us: 0, blit_us: 0, calls: 0, writeback_us: 0, check_us: 0 },
            frames0: None,
            reported: 0,
        }
    }
    fn composed(&mut self, us: u64, px: u64, sp: Split) {
        self.t[self.n % self.t.len()] = us as u32;
        self.n += 1;
        self.px += px;
        let a = &mut self.split;
        (a.fill_us, a.blit_us, a.calls) = (a.fill_us + sp.fill_us, a.blit_us + sp.blit_us, a.calls + sp.calls);
        (a.writeback_us, a.check_us) = (a.writeback_us + sp.writeback_us, a.check_us + sp.check_us);
    }
    /// A composed frame reached the framebuffer.
    fn shown(&mut self, now: u64) {
        self.frames0.get_or_insert((now, 0)).1 += 1;
    }
}

/// The window the rates are taken over, after `WARM_US` of running.
const WINDOW_US: u64 = 10_000_000;
/// Reports: one PERF set per window, this many times, then quiet.
const REPORTS: u32 = 3;

fn report(s: &mut State, now: u64) {
    let st = &mut s.stats;
    let Some((t0, frames)) = st.frames0 else { return };
    if now - t0 < WINDOW_US || st.reported >= REPORTS {
        return;
    }
    let us = now - t0;
    let rate = |c: &Client| (c.presents as u64 * 100_000_000) / us;
    let clients = (rate(&s.clients[0]), rate(&s.clients[1]));
    let (fps, p95) = perf_rows(st, frames, us, clients);
    run_row(s, fps, p95, clients);
    check_rows(s);
    let st = &mut s.stats;
    st.reported += 1;
    (st.frames0, st.n, st.px, st.split) = (Some((now, 0)), 0, 0, Split::default());
    s.clients.iter_mut().for_each(|c| c.presents = 0);
}

/// The window's PERF lines; (fps x 100, compose p95 in us).
fn perf_rows(st: &mut Stats, frames: u32, us: u64, (a, b): (u64, u64)) -> (u64, u32) {
    let fps = (frames as u64 * 100_000_000) / us;
    let n = st.n.min(st.t.len());
    let (p50, p95) = lichen_kcore::perf::median_p95(&mut st.t[..n]).unwrap_or((0, 0));
    kprintln!("PERF gfx.compose_fps fps={}.{:02} frames={frames} window_us={us}", fps / 100, fps % 100);
    kprintln!("PERF gfx.compose_time p50_us={p50} p95_us={p95} n={n} px_per_frame={}", st.px / st.n.max(1) as u64);
    kprintln!("PERF gfx.client_fps a={}.{:02} b={}.{:02}", a / 100, a % 100, b / 100, b % 100);
    let (sp, k) = (st.split, st.n.max(1) as u64);
    kprintln!(
        "PERF gfx.compose_split fill_us={} blit_us={} writeback_us={} check_us={} calls={} per=compose",
        sp.fill_us / k,
        sp.blit_us / k,
        sp.writeback_us / k,
        sp.check_us / k,
        sp.calls as u64 / k
    );
    (fps, p95)
}

/// `comp.run`: the rate floor, no underrun, and focus on the top client.
fn run_row(s: &State, fps: u64, p95: u32, (a, b): (u64, u64)) {
    let underruns = display::underruns().unwrap_or(u32::MAX);
    let focus = s.comp.focus();
    let ok = fps >= 2_500 && underruns == 0 && focus == Some(CLIENTS[1].0);
    kcheck!(
        "comp.run",
        if ok { Pass } else { Fail },
        "two surfaces composited: {}.{:02} fps, compose p95 {p95} us, client a {}.{:02} / b {}.{:02} presents/s, underruns={underruns}, focus={focus:?} (want Some({}))",
        fps / 100,
        fps % 100,
        a / 100,
        a % 100,
        b / 100,
        b % 100,
        CLIENTS[1].0
    );
}

/// The correctness rows, counted since start: tearing, the composed buffer against the scene, the shown buffer.
fn check_rows(s: &State) {
    // The tearing check (owner, 2026-12-07: the single-buffered image tore visibly): no compose since the start found
    // the engine reading the buffer it drew.
    let (t, c, seen) = (s.tears, s.composes, s.saw_front);
    kcheck!(
        "comp.tear",
        if t == 0 && c > 0 && seen { Pass } else { Fail },
        "{t} composes of {c} since start ran while the engine read the buffer being drawn; {} flips landed; detector saw the engine on the front: {seen}",
        s.flip.flips
    );
    let (n, bad) = s.correct;
    kcheck!(
        "comp.correct",
        if bad == 0 && n > 0 { Pass } else { Fail },
        "{bad} of {n} composed buffers differed from the scene computed from the surfaces ({} sampled rows, pixel by pixel)",
        CRC_ROWS.len()
    );
    let (n, bad) = s.front_checks;
    kcheck!(
        "comp.front",
        if bad == 0 && n > 0 { Pass } else { Fail },
        "{bad} of {n} checks found the shown buffer changed between its flip and the next ({} sampled rows, CRC-32)",
        CRC_ROWS.len()
    );
}
