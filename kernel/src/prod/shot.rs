//! Remote framebuffer capture (#916, feature `dev-screen`, a sys-dev image only): the `screen` console word streams the
//! frame on the glass as `lichen_kcore::fbcap` lines. Cold code (KCOLD). The word books a job; the serve loop's console
//! pass then sends a few rows each time (`step`), so the display service and the input pump keep running during the
//! 10 to 90 s a frame takes at the console's 115200 baud.
//!
//! The pixels are read through the uncached alias, which is what the scan-out DMA sees, so no cache state can make the
//! picture stale. Frames the kernel draws itself (the diagnostics frame) are captured like any other; the capture is of
//! whichever buffer the engine is reading, as stored (the scan-out orientation, checked on the glass by the bench).
use super::display;
use crate::global::Global;
use crate::kreplyln;
use lichen_kcore::fbcap::{self, Region};

const W: usize = 720;
const H: usize = 720;
/// Console bytes after which a pass hands the serve loop back (about 90 ms at 115200 baud).
const PASS_BYTES: usize = 1000;

struct Job {
    r: Region,
    buf: usize,
    /// Next output row.
    row: usize,
}

static JOB: Global<Option<Job>> = Global::new(None);
/// One source row, read once and sampled for the output row.
static ROW: Global<[u16; W]> = Global::new([0; W]);

/// A capture is running (the resident console pass asks before it books the cold step).
pub(crate) fn active() -> bool {
    // SAFETY: core 0's serve loop only (the console pass and the word handler), no reference outlives the call.
    unsafe { JOB.get() }.is_some()
}

/// The code is all in `cold` (the link script's rule for modules of that name): the console words are cold code.
pub(crate) mod cold {
    use super::*;

    /// The buffer the scan-out engine is reading, None before the display is up.
    fn on_glass() -> Option<usize> {
        [0, 1].into_iter().find(|&b| display::scanning(b))
    }

    /// Book the capture a `screen` line names and print its `begin` line.
    pub(crate) fn start(line: &str) {
        // SAFETY: as `active`.
        let job = unsafe { JOB.get() };
        if job.is_some() {
            kreplyln!("screen err reason=busy");
            return;
        }
        let r = match fbcap::parse(line, W, H) {
            Ok(r) => r,
            Err(reason) => {
                kreplyln!("screen err reason={reason}");
                return;
            }
        };
        let Some(buf) = on_glass() else {
            kreplyln!("screen err reason=nodisplay");
            return;
        };
        let (ow, oh) = r.out_size();
        kreplyln!("screen begin {ow} {oh} {} {} {} {buf}", r.x, r.y, r.scale);
        *job = Some(Job { r, buf, row: 0 });
    }

    /// Send rows until a pass has printed about `PASS_BYTES`, then the `end` line after the last one.
    pub(super) fn step() {
        // SAFETY: as `active`.
        let Some(job) = (unsafe { JOB.get() }).as_mut() else { return };
        let (ow, oh) = job.r.out_size();
        let mut sent = 0;
        while sent < PASS_BYTES && job.row < oh {
            let y = job.r.y + job.row * job.r.scale;
            // SAFETY: core 0's serve loop; ROW is read only inside this function.
            let row = unsafe { ROW.get() };
            if !read_row(job.buf, y, row) {
                kreplyln!("screen err reason=read");
                // SAFETY: as above; `job` is not used after this.
                *unsafe { JOB.get() } = None;
                return;
            }
            let (x0, s) = (job.r.x, job.r.scale);
            fbcap::emit_row(
                job.row as u16,
                |i| row[x0 + i * s],
                ow,
                |l| {
                    sent += l.len() + 1;
                    wait_room(l.len() + 2);
                    kreplyln!("{l}");
                },
            );
            job.row += 1;
        }
        if job.row >= oh {
            let still = u32::from(on_glass() == Some(job.buf));
            kreplyln!("screen end {oh} {still}");
            // SAFETY: as above; `job` is not used after this.
            *unsafe { JOB.get() } = None;
        }
    }

    /// Waits until the console ring takes `n` more bytes. The ring drops its oldest bytes when it is full, and a row of flat
    /// colour is a short line sent in a burst: at 115200 baud the UART drains about 11 KB/s, so a capture that does not wait
    /// loses whole rows (bench 12-20). Bounded, so a dead UART cannot hold the serve loop.
    fn wait_room(n: usize) {
        for _ in 0..4_000_000 {
            if crate::platform::console_free() >= n {
                return;
            }
            crate::platform::console_pump();
        }
    }

    /// Source row `y` of buffer `buf` into `out`, through the uncached alias.
    fn read_row(buf: usize, y: usize, out: &mut [u16; W]) -> bool {
        display::with_front(buf, |fb| {
            for (k, pair) in out.chunks_mut(2).enumerate() {
                let off = ((y * W + 2 * k) * 2) as u32;
                // SAFETY: the display is up (`with_front` ran), so PSRAM and the framebuffer region are mapped.
                let Some(w) = (unsafe { fb.uncached_word(off) }) else { return false };
                pair[0] = w as u16;
                pair[1] = (w >> 16) as u16;
            }
            true
        })
        .unwrap_or(false)
    }
}

pub(crate) use cold::start;

crate::kcold_fn!(19, __kcold_entry_19, step_cold() -> () { cold::step() });
