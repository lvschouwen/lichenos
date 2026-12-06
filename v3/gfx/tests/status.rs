//! The stage-6 status screen (#684): formatting, "n/a" for what the kernel lacks, partial redraws that touch only
//! their cell, and the refresh timing.
use embedded_graphics::{pixelcolor::raw::RawU16, pixelcolor::Rgb565, prelude::*};
use lichen_gfx::*;

const CANARY: u16 = 0xBEEF;

fn full() -> Status<'static> {
    Status {
        build: "fw-6ece2c42",
        boot: Boot::Stage { slot: 1, safe: false, trial: true },
        cpu_mhz: Some(360),
        psram_bytes: Some(32 << 20),
        app_mem: Some((18, 576 << 10)),
        apps: Some((8, 9)),
        fps_x100: Some(6245),
        frames: None,
        crash: Some(Crash { kind: "stop", core: 1, code: 3, epc: 0x4FF1_234A, count: 2 }),
        uptime_ms: 3_723_000,
    }
}

fn none() -> Status<'static> {
    Status {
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
    }
}

fn texts(s: &Status) -> Vec<String> {
    fields(s).iter().map(|f| f.as_str().to_string()).collect()
}

#[test]
fn the_stages_rwdt_record_shows_only_its_count() {
    // review-696-d2 L1: the zeros the kernel passes for its core and pc are not shown as values
    let s = Status { crash: Some(Crash { kind: "rwdt", core: 0, code: 7, epc: 0, count: 3 }), ..full() };
    assert_eq!(texts(&s)[8], "rwdt x3");
}

#[test]
fn every_value_is_formatted() {
    assert_eq!(
        texts(&full()),
        [
            "fw-6ece2c42",
            "slot 1, trial",
            "360 MHz",
            "32 MiB",
            "18 blocks, 576 KiB",
            "8 running on core 1 (9 started)",
            "62.45 fps at bring-up",
            "n/a",
            "stop core 1 code 3 pc 0x4ff1234a x2",
            "1:02:03",
        ]
    );
}

#[test]
fn what_the_kernel_lacks_is_na_and_no_crash_is_none() {
    let t = texts(&none());
    assert_eq!(t[1], "load-ram (no BootInfo)");
    for i in [2, 3, 4, 5, 6, 7] {
        assert_eq!(t[i], "n/a", "field {i}");
    }
    assert_eq!(t[8], "none");
    assert_eq!(t[9], "0:00:00");
    let s = Status { boot: Boot::Invalid, ..none() };
    assert_eq!(texts(&s)[1], "BootInfo invalid");
    let s = Status { boot: Boot::Stage { slot: 0, safe: true, trial: false }, ..none() };
    assert_eq!(texts(&s)[1], "slot 0, SAFE");
    let s = Status { fps_x100: Some(6007), ..none() };
    assert_eq!(texts(&s)[6], "60.07 fps at bring-up");
}

#[test]
fn uptime_rolls_over_and_hours_are_unbounded() {
    let up = |ms| texts(&Status { uptime_ms: ms, ..none() })[9].clone();
    assert_eq!(up(999), "0:00:00");
    assert_eq!(up(59_999), "0:00:59");
    assert_eq!(up(60_000), "0:01:00");
    assert_eq!(up(3_599_999), "0:59:59");
    assert_eq!(up(3_600_000), "1:00:00");
    assert_eq!(up(100 * 3_600_000 + 61_000), "100:01:01");
    // Too long for the cell: cut, never a panic.
    assert!(up(u64::MAX).len() <= FIELD_MAX);
}

#[test]
fn long_and_non_ascii_text_is_cut_and_replaced() {
    let long = "x".repeat(500);
    let t = texts(&Status { build: &long, ..none() });
    assert_eq!(t[0].len(), FIELD_MAX);
    assert_eq!(texts(&Status { build: "caf\u{e9}\n", ..none() })[0], "caf??");
}

fn px(c: Rgb565) -> u16 {
    RawU16::from(c).into_inner()
}

fn screen(s: &Status) -> Vec<u16> {
    let mut b = vec![CANARY; 720 * 720];
    render_screen(&mut Frame::new(&mut b, 720).unwrap(), s);
    b
}

#[test]
fn the_screen_covers_the_panel_and_keeps_its_margins() {
    let b = screen(&full());
    assert!(b.iter().all(|&p| p != CANARY), "every pixel drawn");
    let bg = px(Rgb565::new(2, 6, 4));
    assert_eq!(lg(&b, 5, 5), bg, "#101820 background");
    // The wordmark, the rows and the uptime are drawn; the right 30 px margin of the rows stays background.
    let lit = |x0: usize, x1: usize, y0: usize, y1: usize| (y0..y1).any(|y| (x0..x1).any(|x| lg(&b, x, y) != bg));
    assert!(lit(60, 360, 40, 140), "wordmark");
    assert!(lit(540, 660, 56, 176), "mark");
    assert!(lit(230, 690, 232, 526), "rows");
    assert!(lit(228, 628, 568, 648), "uptime");
    assert!(!lit(690, 720, 220, 720), "right margin");
    dump("status", &b);
}

#[test]
fn a_field_redraw_touches_only_its_cell_and_equals_a_full_redraw() {
    let before = full();
    let after = Status { uptime_ms: 3_724_000, apps: Some((7, 9)), crash: None, ..full() };
    let mut b = screen(&before);
    let (old, new) = (fields(&before), fields(&after));
    let mut cells = Vec::new();
    for i in 0..FIELDS {
        if old[i] != new[i] {
            let mut f = Frame::new(&mut b, 720).unwrap();
            cells.push(render_field(&mut f, i, &new[i]));
        }
    }
    assert_eq!(cells.len(), 3, "uptime, apps and crash changed");
    let a = screen(&before);
    for y in 0..720 {
        for x in 0..720 {
            if lg(&a, x, y) != lg(&b, x, y) {
                let inside = cells.iter().any(|r| {
                    let (x0, y0) = (r.top_left.x as usize, r.top_left.y as usize);
                    (x0..x0 + r.size.width as usize).contains(&x) && (y0..y0 + r.size.height as usize).contains(&y)
                });
                assert!(inside, "pixel {x},{y} outside the changed cells");
            }
        }
    }
    assert_eq!(b, screen(&after), "partial redraws equal a full redraw at the new values");
}

#[test]
fn cells_do_not_overlap_and_fit_the_panel() {
    for i in 0..FIELDS {
        let r = field_rect(i);
        assert!(r.top_left.x >= 0 && r.top_left.x as u32 + r.size.width <= 720, "cell {i}");
        assert!(r.top_left.y >= 0 && r.top_left.y as u32 + r.size.height <= 720, "cell {i}");
        for j in i + 1..FIELDS {
            assert!(r.intersection(&field_rect(j)).is_zero_sized(), "cells {i} and {j}");
        }
    }
    assert!(field_rect(FIELDS).is_zero_sized());
    let mut b = vec![CANARY; 720 * 720];
    assert!(render_field(&mut Frame::new(&mut b, 720).unwrap(), FIELDS, &Field::EMPTY).is_zero_sized());
    assert!(b.iter().all(|&p| p == CANARY));
}

#[test]
fn refresh_is_due_on_whole_seconds_and_a_late_poll_skips_none() {
    let mut r = Refresh::new();
    assert!(r.due(5_000), "the first poll is due");
    assert!(!r.due(5_999));
    assert!(r.due(6_000));
    // A poll 900 ms late is due once; the next is the next whole second, not 1 s after the late poll.
    assert!(r.due(7_900));
    assert!(!r.due(7_999));
    assert!(r.due(8_000));
    let secs = |r: &mut Refresh, from: u64, to: u64, step: u64| {
        (from..to).step_by(step as usize).filter(|&t| r.due(t)).count()
    };
    // Polled every 7 ms for a minute: exactly 60 refreshes, one per second.
    let mut r = Refresh::new();
    assert_eq!(secs(&mut r, 10_000, 70_000, 7), 60);
}

fn changed(before: &Status, after: &Status) -> Refresh {
    let mut r = Refresh::new();
    r.changed(&fields(before), &fields(after));
    r
}

#[test]
fn only_changed_cells_are_queued_lowest_first() {
    let a = full();
    let mut r = changed(&a, &a);
    assert_eq!(r.next_cell(), None);
    let b = Status { uptime_ms: a.uptime_ms + 1_000, apps: Some((7, 9)), ..a };
    let mut r = changed(&a, &b);
    assert_eq!(r.next_cell(), Some(5), "apps");
    assert_eq!(r.next_cell(), Some(9), "uptime");
    assert_eq!(r.next_cell(), None);
}

/// The logical (upright, as on the glass) pixel at `(x, y)` of a 720-stride framebuffer.
fn lg(b: &[u16], x: usize, y: usize) -> u16 {
    let (c, r) = to_phys(x as u32, y as u32);
    b[r as usize * 720 + c as usize]
}

/// `<name>.ppm`: the physical framebuffer as stored (turned counter-clockwise); `<name>-glass.ppm`: as the panel shows it.
fn dump(name: &str, b: &[u16]) {
    let Ok(dir) = std::env::var("LICHEN_GFX_DUMP") else { return };
    let ppm = |px: &dyn Fn(usize, usize) -> u16| {
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for y in 0..720 {
            for x in 0..720 {
                let v = px(x, y);
                out.extend([((v >> 11) as u8 & 31) << 3, ((v >> 5) as u8 & 63) << 2, (v as u8 & 31) << 3]);
            }
        }
        out
    };
    std::fs::write(format!("{dir}/{name}.ppm"), ppm(&|x, y| b[y * 720 + x])).unwrap();
    std::fs::write(format!("{dir}/{name}-glass.ppm"), ppm(&|x, y| lg(b, x, y))).unwrap();
}
