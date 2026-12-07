//! The compositor service (#632; feature `compositor-bench` until apps can reach it, never release): surfaces of
//! their owners composited into the back framebuffer and flipped to the glass at a frame boundary. The logic is
//! lichen-gfx's `Compositor` and `Flip` (host-tested); this file owns the two framebuffers, the surfaces' memory and
//! the scan-out retarget.
//!
//! One serve round (`poll`, core 0, from the serve loop in place of the status screen):
//! 1. the frame count moved since a flip was queued: the flip is done, the old front is the back buffer again;
//! 2. the test clients draw and present (`clients`);
//! 3. with a free back buffer that has damage: compose into it through `FrameMut` (rows written back), point the
//!    scan-out at it, read the frame count and queue the flip. Never a wait for a frame boundary.
//!
//! The app-facing path is `create`, `release`, `damage`, `present`, `focus`, `owner_ended`: the gfx protocol's
//! operations (lichen-abi `svc::gfx`) with the caller's owner id. A surface's pixels are a `SurfaceMem`, which today
//! only the kernel's test clients make (a kernel PSRAM block each); #626's shared-memory grant becomes one: resolved
//! to a base and length, pinned while the surface lives, revoked from the client on release or its end.
use super::display;
use crate::global::Global;
use crate::platform::hw;
use crate::{kcheck, kprintln};
use hw::dsi::video;
use lichen_gfx::{Compositor, Error, Flip, Rect, SURFACES};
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
    /// A kernel PSRAM block of at least `px` pixels (zeroed by palloc).
    fn alloc(px: usize) -> Option<SurfaceMem> {
        let (handle, b) = crate::psram::alloc_kernel(Kind::Data, px * 2, Purpose::Shm, Life::Service).ok()?;
        Some(SurfaceMem { addr: CACHED_BASE + b.off, len: px, handle })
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
    mem: [Option<(u32, SurfaceMem)>; SURFACES],
    clients: [Client; 2],
    stats: Stats,
    /// A write-back failed or the display went away: the compositor stops.
    off: bool,
}

static STATE: Global<Option<State>> = Global::new(None);

fn state() -> Option<&'static mut State> {
    // SAFETY: core 0's thread context only (the serve loop), never from a trap; no caller keeps the reference across a
    // call into this file.
    unsafe { STATE.get().as_mut() }
}

impl State {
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

    fn with<R>(f: impl FnOnce(&mut State) -> Result<R, Error>) -> Result<R, Error> {
        state().filter(|s| !s.off).map_or(Err(Error::NoSurface), f)
    }
    pub(in crate::prod) fn create(owner: u32, w: u32, h: u32, mem: SurfaceMem) -> Result<u32, Error> {
        with(|s| s.create(owner, w, h, mem))
    }
    pub(in crate::prod) fn release(owner: u32, id: u32) -> Result<(), Error> {
        with(|s| {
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
    /// The owner of the topmost shown surface: input focus (#633 routes it).
    pub(in crate::prod) fn focus() -> Option<u32> {
        state().and_then(|s| s.comp.focus())
    }
    /// A process ended: its surfaces go, their memory comes back.
    pub(in crate::prod) fn owner_ended(owner: u32) -> usize {
        with(|s| {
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
    /// A fast client's flip count at its last draw: it draws once per flip, one picture per shown frame.
    seen: u32,
}

/// The two test clients: A large and fast (every round), B overlapping it and slower (20 Hz), raised over A.
const CLIENTS: [(u32, Rect, u64); 2] =
    [(101, Rect::new(40, 80, 400, 400), 0), (102, Rect::new(300, 320, 380, 300), 50_000)];

/// Bring the compositor up with its two clients. False (and the compositor off) on any failure.
fn start() -> bool {
    let mut s = State {
        comp: Compositor::new(),
        flip: Flip::new(),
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
        off: false,
    };
    for (i, (owner, at, period_us)) in CLIENTS.into_iter().enumerate() {
        let Some(mem) = SurfaceMem::alloc(at.w as usize * at.h as usize) else {
            kcheck!("comp.start", Fail, "client {owner}: no PSRAM block for its surface");
            return false;
        };
        let id = match s.create(owner, at.w, at.h, mem) {
            Ok(id) => id,
            Err(e) => {
                kcheck!("comp.start", Fail, "client {owner}: create refused ({e:?})");
                return false;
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
    // SAFETY: core 0's thread context, the first and only write before `poll` reads it.
    unsafe { *STATE.get() = Some(s) };
    true
}

/// Client `c` draws its next picture: background in its own colour, a band 40 px wide moving 8 px per step.
fn draw(c: &mut Client, m: &mut SurfaceMem) {
    let (w, h) = (c.at.w as usize, c.at.h as usize);
    let bg = if c.owner == CLIENTS[0].0 { 0x001F } else { 0xF800 }; // blue, red
    let band = (c.step as usize * 8) % w;
    for (y, row) in m.pixels_mut().chunks_exact_mut(w).take(h).enumerate() {
        row.fill(bg);
        let end = (band + 40).min(w);
        row[band..end].fill(if y % 64 < 32 { 0xFFFF } else { 0xFFE0 });
    }
    c.step = c.step.wrapping_add(1);
}

/// The clients whose time has come draw (whole surface damaged) and present.
fn clients(s: &mut State, now: u64) {
    for i in 0..s.clients.len() {
        let c = &mut s.clients[i];
        // A fast client draws once per flip (its last picture reached the glass); a slow one on its period.
        let due = if c.period_us == 0 { c.seen != s.flip.flips } else { now >= c.next_us };
        if !due {
            continue;
        }
        c.seen = s.flip.flips;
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

/// Compose the back buffer, point the scan-out at it and queue the flip. False when the frame could not be written
/// back (the compositor stops: that buffer is stale).
fn compose(s: &mut State, back: usize) -> Option<bool> {
    let State { comp, mem, flip, stats, .. } = s;
    display::with_pair(|fb| {
        let t0 = crate::timebase::now_us();
        let Some(mut f) = crate::dma::frame_mut(&mut fb[back]) else { return false };
        let px = comp.compose(back, &mut f, |id| pixels_of(mem, id));
        if !f.commit() {
            return false;
        }
        let _ = video::retarget(&mut display::Board, video::Source::from(&fb[back]));
        stats.composed(crate::timebase::now_us() - t0, px);
        true
    })
    .map(|ok| ok && flip.queue(display::frames()))
}

/// From the serve loop: one compositor round (see the module doc).
#[inline(never)] // its symbol is check.sh's marker that the compositor bench stays out of other images
pub(super) fn poll() {
    if state().is_none() && !start() {
        return;
    }
    let Some(s) = state() else { return };
    if s.off {
        return;
    }
    let now = crate::timebase::now_us();
    if s.flip.poll(display::frames()) {
        s.stats.flipped(now);
    }
    clients(s, now);
    let Some(back) = s.flip.back() else { return };
    if !s.comp.dirty(back) {
        return;
    }
    match compose(s, back) {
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

/// Compose times and the flip rate over a window.
struct Stats {
    t: [u32; 64],
    n: usize,
    px: u64,
    flips0: Option<(u64, u32)>,
    reported: u32,
}

impl Stats {
    const fn new() -> Stats {
        Stats { t: [0; 64], n: 0, px: 0, flips0: None, reported: 0 }
    }
    fn composed(&mut self, us: u64, px: u64) {
        self.t[self.n % self.t.len()] = us as u32;
        self.n += 1;
        self.px += px;
    }
    fn flipped(&mut self, now: u64) {
        self.flips0.get_or_insert((now, 0)).1 += 1;
    }
}

/// The window the rates are taken over, after `WARM_US` of running.
const WINDOW_US: u64 = 10_000_000;
/// Reports: one PERF set per window, this many times, then quiet.
const REPORTS: u32 = 3;

fn report(s: &mut State, now: u64) {
    let st = &mut s.stats;
    let Some((t0, flips)) = st.flips0 else { return };
    if now - t0 < WINDOW_US || st.reported >= REPORTS {
        return;
    }
    let us = now - t0;
    let fps = (flips as u64 * 100_000_000) / us;
    let n = st.n.min(st.t.len());
    let (p50, p95) = lichen_kcore::perf::median_p95(&mut st.t[..n]).unwrap_or((0, 0));
    let rate = |c: &Client| (c.presents as u64 * 100_000_000) / us;
    let (a, b) = (rate(&s.clients[0]), rate(&s.clients[1]));
    kprintln!("PERF gfx.compose_fps fps={}.{:02} flips={flips} window_us={us}", fps / 100, fps % 100);
    kprintln!("PERF gfx.compose_time p50_us={p50} p95_us={p95} n={n} px_per_frame={}", st.px / st.n.max(1) as u64);
    kprintln!("PERF gfx.client_fps a={}.{:02} b={}.{:02}", a / 100, a % 100, b / 100, b % 100);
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
    st.reported += 1;
    (st.flips0, st.n, st.px) = (Some((now, 0)), 0, 0);
    s.clients.iter_mut().for_each(|c| c.presents = 0);
}
