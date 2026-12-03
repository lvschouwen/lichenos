//! The drawing guard (#689 audit L3): what is drawn through a `FrameMut` is written back, rows rounded out to whole
//! cache lines, on commit or on drop.
use lichen_gfx::*;
use std::cell::RefCell;

/// Records every write-back; `ok` is what it reports.
struct Rec<'a> {
    log: &'a RefCell<Vec<(u32, u32)>>,
    ok: bool,
}
impl WriteBack for Rec<'_> {
    fn write_back(&mut self, off: u32, len: u32) -> bool {
        self.log.borrow_mut().push((off, len));
        self.ok
    }
}

const ROW: u32 = 1440;
const LEN: u32 = 720 * 720 * 2;

/// The physical rows of logical columns `[x0, x1)`: mirrored, `[720 - x1, 720 - x0)` (the frame is drawn turned,
/// `to_phys`).
fn rows(x0: u32, x1: u32) -> (u32, u32) {
    (720 - x1, 720 - x0)
}

/// Each written-back range covers its physical rows and is whole cache lines.
fn covers(log: &[(u32, u32)], y0: u32, y1: u32) {
    assert_eq!(log.len(), 1, "one write-back: {log:?}");
    let (off, len) = log[0];
    assert_eq!(off % LINE, 0);
    assert_eq!(len % LINE, 0);
    assert!(off <= y0 * ROW && off + len >= y1 * ROW, "{off}+{len} covers rows {y0}..{y1}");
    assert!(y0 * ROW - off < LINE && off + len - y1 * ROW < LINE, "no more than a line either side");
}

#[test]
fn span_rounds_out_to_lines_and_stops_at_the_frame() {
    // Row 1 starts at 1440 = 11.25 lines: rounded down to 1408, its end 2880 up to 2944.
    assert_eq!(span((1, 2), ROW, LEN), Some((1408, 1536)));
    assert_eq!(span((0, 720), ROW, LEN), Some((0, LEN)));
    assert_eq!(span((719, 800), ROW, LEN), Some((719 * ROW / 128 * 128, LEN - 719 * ROW / 128 * 128)));
    assert_eq!(span((5, 5), ROW, LEN), None);
    assert_eq!(span((800, 900), ROW, LEN), None, "past the frame");
}

#[test]
fn a_committed_draw_writes_back_exactly_its_rows() {
    let log = RefCell::new(Vec::new());
    let mut b = vec![0u16; 720 * 720];
    let f = Frame::new(&mut b, 720).unwrap();
    let mut g = FrameMut::new(f, Rec { log: &log, ok: true });
    let r = render_field(&mut g, 9, &fields(&status())[9]);
    let (y0, y1) = rows(r.top_left.x as u32, r.top_left.x as u32 + r.size.width);
    assert!(g.commit());
    covers(&log.borrow(), y0, y1);
}

#[test]
fn a_dropped_guard_writes_back_too_and_nothing_drawn_writes_nothing() {
    let log = RefCell::new(Vec::new());
    let mut b = vec![0u16; 720 * 720];
    {
        let mut g = FrameMut::new(Frame::new(&mut b, 720).unwrap(), Rec { log: &log, ok: true });
        render_field(&mut g, 0, &fields(&status())[0]);
    }
    let r = field_rect(0);
    let (y0, y1) = rows(r.top_left.x as u32, r.top_left.x as u32 + r.size.width);
    covers(&log.borrow(), y0, y1);
    log.borrow_mut().clear();
    let g = FrameMut::new(Frame::new(&mut b, 720).unwrap(), Rec { log: &log, ok: true });
    assert!(g.commit());
    assert!(log.borrow().is_empty());
}

#[test]
fn two_cells_write_back_the_rows_between_them_and_a_failure_is_reported() {
    let log = RefCell::new(Vec::new());
    let mut b = vec![0u16; 720 * 720];
    let mut g = FrameMut::new(Frame::new(&mut b, 720).unwrap(), Rec { log: &log, ok: false });
    let f = fields(&status());
    let a = render_field(&mut g, 2, &f[2]);
    let c = render_field(&mut g, 5, &f[5]);
    assert!(!g.commit(), "the write-back's failure comes back");
    let x0 = a.top_left.x.min(c.top_left.x) as u32;
    let x1 = (a.top_left.x as u32 + a.size.width).max(c.top_left.x as u32 + c.size.width);
    let (y0, y1) = rows(x0, x1);
    covers(&log.borrow(), y0, y1);
}

#[test]
fn a_full_screen_writes_back_the_whole_frame() {
    let log = RefCell::new(Vec::new());
    let mut b = vec![0u16; 720 * 720];
    let mut g = FrameMut::new(Frame::new(&mut b, 720).unwrap(), Rec { log: &log, ok: true });
    render_screen(&mut g, &status());
    assert!(g.commit());
    assert_eq!(*log.borrow(), [(0, LEN)]);
}

fn status() -> Status<'static> {
    Status {
        build: "fw-x",
        boot: Boot::LoadRam,
        cpu_mhz: Some(360),
        psram_bytes: None,
        app_mem: None,
        apps: Some((1, 2)),
        fps_x100: None,
        frames: None,
        crash: None,
        uptime_ms: 1_000,
    }
}
