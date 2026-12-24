//! The boot splash (#846): in prod the glass shows the poster-wall splash from the service start until gfx owns the
//! screen (home's first frame), in place of the bring-up pattern and the #684 status screen. Layout, step model and the
//! failure verdict are lichen-gfx's (host-tested); this file feeds it what the kernel observes (the supervisor's view of
//! every system-table entry, and whether gfx took the display) and draws the parts that changed, only.
//!
//! A step that failed for good, or a boot past `lichen_gfx::LIMIT_MS`, hands the screen to the diagnostics frame with the
//! step named (`status::splash_failed`): the splash never hangs. Everything past the three one-word entry points is cold
//! code (KCOLD, entry 8): without the install the splash never starts and the old screens show, as before.
#[cfg(all(feature = "blk", not(feature = "dev-wifi")))]
#[allow(clippy::redundant_closure)] // the closure keeps the call (and its cold code) inside the cold entry
mod on {
    use crate::global::Global;
    use crate::prod::{display, status, svc, BUILD_ID};
    use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
    use lichen_gfx::{console_line, Draw, Outcome, Splash, Verdict};

    static SPLASH: Global<Splash> = Global::new(Splash::new());
    /// 0 not started (or given up), 1 running; the cold side is the only writer of `SPLASH`.
    static STATE: AtomicU8 = AtomicU8::new(0);

    const OP_BEGIN: u32 = 0;
    const OP_POLL: u32 = 1;
    const KEEP: u32 = 0;
    /// gfx owns the screen: home's first frame is up.
    const OVER: u32 = 1;
    /// A step failed: the status screen shows the diagnostics frame with its name.
    const FAILED: u32 = 2;
    /// The screen cannot be drawn on: the old screens take over.
    const GIVE_UP: u32 = 3;

    crate::kcold_fn!(8, __kcold_entry_8, cold(op: u32) -> u32 {
        // SAFETY: core 0's thread context only (boot, then the serve loop), never a trap; the reference ends here.
        let sp = unsafe { SPLASH.get() };
        let now = crate::timebase::now_us() / 1000;
        let front = crate::ipc::serve::kernel_screen();
        if op == OP_BEGIN {
            sp.begin((0..).map_while(|i| svc::progress(i)).count(), now);
        }
        let v = sp.observe((0..).map_while(|i| svc::progress(i)), front.is_none(), now);
        // gfx took the screen: nothing more of ours to draw
        let Some(front) = front else { return OVER };
        if let Verdict::Failed(_) = v {
            status::splash_failed(sp.failed_name());
            return FAILED;
        }
        let drawn = display::with_front(front, |fb| {
            while let Some(d) = sp.take() {
                if !draw(fb, sp, d) {
                    return false;
                }
            }
            true
        });
        if drawn == Some(true) { KEEP } else { GIVE_UP }
    });

    fn draw(fb: &mut crate::platform::hw::dma::ScanoutBuf, sp: &Splash, d: Draw) -> bool {
        let Some(mut f) = crate::dma::frame_mut(fb) else { return false };
        lichen_gfx::render_splash(&mut f, sp, d, BUILD_ID);
        f.commit()
    }

    /// Is the splash on the glass? (status::poll leaves the screen alone then.)
    pub(in crate::prod) fn active() -> bool {
        STATE.load(Relaxed) == 1
    }

    fn step(op: u32) {
        let outcome = match cold(op) {
            Ok(KEEP) => Outcome::Keep,
            Ok(OVER) => Outcome::Over,
            Ok(FAILED) => Outcome::Failed,
            Ok(_) => Outcome::GiveUp,
            // the install has no entry 8: the splash cannot run, and says so (#851)
            Err(_) => Outcome::Missing,
        };
        let (on, line) = console_line(STATE.load(Relaxed) == 1, outcome);
        STATE.store(u8::from(on), Relaxed);
        if let Some(line) = line {
            crate::kprintln!("{line}");
        }
    }

    /// svc::boot, once the table is read and before the first start: the display is up, the steps are the table's.
    pub(in crate::prod) fn begin() {
        step(OP_BEGIN);
    }

    /// After every start at boot, and from the serve loop every round while the splash runs.
    pub(in crate::prod) fn poll() {
        if active() {
            step(OP_POLL);
        }
    }
}
#[cfg(all(feature = "blk", not(feature = "dev-wifi")))]
pub(super) use on::{active, begin, poll};

/// The images without the block service (benches, check) keep the bring-up pattern and the status screen. So do the
/// two radio test images (sys-dev-net and sys-dev-bt, #873), which need the splash's cold room.
#[cfg(any(not(feature = "blk"), feature = "dev-wifi"))]
mod off {
    pub(in crate::prod) fn active() -> bool {
        false
    }
    // Called only where svc's boot path is built (crash-test has it, the gfx benches do not).
    #[allow(dead_code)]
    pub(in crate::prod) fn begin() {}
    pub(in crate::prod) fn poll() {}
}
#[cfg(any(not(feature = "blk"), feature = "dev-wifi"))]
#[allow(unused_imports)]
pub(super) use off::{active, begin, poll};
