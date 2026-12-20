//! The boot splash (#846): the step model, the partial redraws, the failure verdict and the layout at 720x720.
use lichen_gfx::*;

const ENTRIES: [&str; 4] = ["gfx-svc", "fs-svc", "rng-svc", "home"];

fn obs(s: &mut Splash, ups: usize, handed: bool, now: u64) -> Verdict {
    let it = ENTRIES.iter().enumerate().map(|(i, n)| (*n, if i < ups { Prog::Up } else { Prog::Wait }));
    s.observe(it, handed, now)
}

fn drain(s: &mut Splash) -> Vec<Draw> {
    std::iter::from_fn(|| s.take()).collect()
}

#[test]
fn steps_are_display_entries_home() {
    let mut s = Splash::new();
    s.begin(4, 0);
    assert_eq!(s.steps(), 6);
    let mut many = Splash::new();
    many.begin(40, 0);
    assert_eq!(many.steps(), STEPS_MAX);
}

#[test]
fn first_draw_is_the_frame_then_only_what_changed() {
    let mut s = Splash::new();
    s.begin(4, 0);
    assert_eq!(drain(&mut s), vec![Draw::Frame, Draw::Segment(0, Seg::Done)]);
    assert_eq!(obs(&mut s, 0, false, 10), Verdict::Going);
    // gfx-svc is the step in progress
    assert_eq!(drain(&mut s), vec![Draw::Segment(1, Seg::Active), Draw::Label]);
    assert_eq!(s.label(), "starting gfx-svc");
    // nothing new: nothing to draw
    obs(&mut s, 0, false, 20);
    assert!(drain(&mut s).is_empty());
    obs(&mut s, 2, false, 30);
    assert_eq!(
        drain(&mut s),
        vec![Draw::Segment(1, Seg::Done), Draw::Segment(2, Seg::Done), Draw::Segment(3, Seg::Active), Draw::Label]
    );
    assert_eq!(s.label(), "starting rng-svc");
}

#[test]
fn all_up_waits_for_home_then_hands_over() {
    let mut s = Splash::new();
    s.begin(4, 0);
    drain(&mut s);
    obs(&mut s, 4, false, 100);
    assert_eq!(s.label(), "opening home");
    assert!(drain(&mut s).contains(&Draw::Segment(5, Seg::Active)));
    obs(&mut s, 4, true, 200);
    assert_eq!(s.label(), "ready");
    assert!(drain(&mut s).contains(&Draw::Segment(5, Seg::Done)));
}

#[test]
fn a_service_down_for_good_names_its_step() {
    let mut s = Splash::new();
    s.begin(4, 0);
    let it = [("gfx-svc", Prog::Up), ("fs-svc", Prog::Failed), ("rng-svc", Prog::Wait), ("home", Prog::Wait)];
    assert_eq!(s.observe(it.into_iter(), false, 50), Verdict::Failed(2));
    assert_eq!(s.failed_name(), "fs-svc");
}

#[test]
fn a_boot_past_the_limit_fails_the_step_in_progress() {
    let mut s = Splash::new();
    s.begin(4, 1_000);
    assert_eq!(obs(&mut s, 2, false, 1_000 + LIMIT_MS), Verdict::Going);
    assert_eq!(obs(&mut s, 2, false, 1_001 + LIMIT_MS), Verdict::Failed(3));
    assert_eq!(s.failed_name(), "rng-svc");
    // all up but home never drew: the step is home's frame
    assert_eq!(obs(&mut s, 4, false, 2_000 + LIMIT_MS), Verdict::Failed(5));
    assert_eq!(s.failed_name(), "home");
    // a handed-over screen is never a failure
    assert_eq!(obs(&mut s, 4, true, 3_000 + LIMIT_MS), Verdict::Going);
}

#[test]
fn a_long_name_is_cut_and_ascii() {
    let mut s = Splash::new();
    s.begin(1, 0);
    let long = "a-very-long-service-name-\u{e9}";
    s.observe([(long, Prog::Failed)].into_iter(), false, 0);
    assert_eq!(s.failed_name().len(), NAME_MAX);
}

#[test]
fn the_bar_fits_and_segments_do_not_overlap_at_every_step_count() {
    for n in 1..=STEPS_MAX {
        let first = segment_rect(n, 0);
        let last = segment_rect(n, n - 1);
        assert!(first.top_left.x >= 36, "n={n}");
        assert!(last.top_left.x + last.size.width as i32 <= 720 - 36, "n={n}");
        for i in 1..n {
            let (a, b) = (segment_rect(n, i - 1), segment_rect(n, i));
            assert!(a.top_left.x + a.size.width as i32 + 8 <= b.top_left.x, "n={n} i={i}");
            assert!(b.size.width >= 20, "n={n}: chunky");
        }
    }
}

fn frame(pix: &mut [u16]) -> Frame<'_> {
    Frame::new(pix, 720).unwrap()
}

#[test]
fn the_label_fits_its_cell_and_a_segment_touches_only_its_rectangle() {
    let mut s = Splash::new();
    s.begin(4, 0);
    let mut a = vec![0xBEEFu16; 720 * 720];
    let r = render_segment(&mut frame(&mut a), s.steps(), 2, Seg::Done);
    for y in 0..720 {
        for x in 0..720 {
            let (px, py) = to_phys(x, y);
            let inside = (x as i32) >= r.top_left.x
                && (x as i32) < r.top_left.x + r.size.width as i32
                && (y as i32) >= r.top_left.y
                && (y as i32) < r.top_left.y + r.size.height as i32;
            assert_eq!(a[py as usize * 720 + px as usize] == 0xBEEF, !inside, "({x},{y})");
        }
    }
    let l = label_rect();
    assert!(l.top_left.x + l.size.width as i32 <= 720 && l.top_left.y + l.size.height as i32 <= 720);
}

#[test]
fn the_frame_paints_every_pixel() {
    let mut s = Splash::new();
    s.begin(4, 0);
    let mut a = vec![0xBEEFu16; 720 * 720];
    render_splash(&mut frame(&mut a), &s, Draw::Frame, "fw-0123abcd");
    assert!(!a.contains(&0xBEEF));
}

#[test]
fn the_failure_line_changes_the_diagnostics_frame_in_its_own_place() {
    let st = Status {
        build: "fw-x",
        boot: Boot::LoadRam,
        cpu_mhz: None,
        psram_bytes: None,
        app_mem: None,
        apps: None,
        fps_x100: None,
        frames: None,
        crash: None,
        uptime_ms: 0,
    };
    let mut plain = vec![0u16; 720 * 720];
    render_screen(&mut frame(&mut plain), &st);
    let mut marked = plain.clone();
    render_failed(&mut frame(&mut marked), "fs-svc");
    let mut changed = 0;
    for x in 0..720u32 {
        for y in 0..720u32 {
            let (px, py) = to_phys(x, y);
            let i = py as usize * 720 + px as usize;
            if plain[i] != marked[i] {
                changed += 1;
                assert!((60..660).contains(&x) && (150..190).contains(&y), "({x},{y})");
            }
        }
    }
    assert!(changed > 0);
}

/// The console says what the splash did (#851): a prod boot with the glass unseen can still be told from serial. The
/// bench found the splash line absent on a prod trial because the kernel printed only a failure; a splash that never
/// started (its cold entry missing) said nothing at all.
#[test]
fn the_console_line_tells_every_way_the_splash_goes() {
    use lichen_gfx::{console_line, Outcome};
    // starting: said once, then silent while it keeps drawing
    assert_eq!(console_line(false, Outcome::Keep), (true, Some("kernel: boot splash on")));
    assert_eq!(console_line(true, Outcome::Keep), (true, None));
    // the end: gfx took the screen, a step failed, the screen could not be drawn on
    assert_eq!(console_line(true, Outcome::Over), (false, Some("kernel: boot splash over: gfx has the screen")));
    assert_eq!(
        console_line(true, Outcome::Failed),
        (false, Some("kernel: boot splash: a step failed, diagnostics frame"))
    );
    assert_eq!(
        console_line(true, Outcome::GiveUp),
        (false, Some("kernel: boot splash gave up: the screen cannot be drawn on"))
    );
    // the entry the install never reached: the splash silently skipped before; now it says so
    assert_eq!(
        console_line(false, Outcome::Missing),
        (false, Some("kernel: boot splash: its cold entry is not installed"))
    );
    // a splash that cannot draw at its very first step was never on: it still says so (the case #851 is about)
    assert_eq!(
        console_line(false, Outcome::GiveUp),
        (false, Some("kernel: boot splash gave up: the screen cannot be drawn on"))
    );
    // an end seen when it was not running (a poll after it ended) says nothing
    assert_eq!(console_line(false, Outcome::Over), (false, None));
}
