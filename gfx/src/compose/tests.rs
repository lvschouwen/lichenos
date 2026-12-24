//! The compositor core's host tests (#632): real `Compositor` and `Frame` against independent expectations.
use super::*;
use crate::frame::to_phys;

const SENTINEL: u16 = 0xDEAD;

impl Compositor {
    /// The shown surfaces from the bottom up and where each lies: what a test's own painter needs.
    pub(crate) fn scene(&self) -> Vec<(u32, Rect)> {
        self.stack().filter(|s| s.shown).map(|s| (s.id, s.at)).collect()
    }
}

fn frame(px: &mut [u16]) -> Frame<'_> {
    Frame::new(px, WIDTH as usize).unwrap()
}

/// The logical pixel `(x, y)` of a physical framebuffer.
fn at(px: &[u16], x: u32, y: u32) -> u16 {
    let (c, r) = to_phys(x, y);
    px[(r * WIDTH + c) as usize]
}

/// A surface picture whose pixel encodes its position and a tag, so a wrong offset shows.
fn picture(w: u32, h: u32, tag: u16) -> Vec<u16> {
    (0..w * h).map(|i| tag ^ ((i % w) as u16).wrapping_mul(31) ^ ((i / w) as u16).wrapping_mul(7)).collect()
}

/// What the screen must show at `(x, y)`: the topmost shown surface's pixel, else the background.
fn expected(layers: &[(Rect, &[u16])], x: i32, y: i32) -> u16 {
    for (r, p) in layers.iter().rev() {
        if x >= r.x && y >= r.y && x < r.x + r.w as i32 && y < r.y + r.h as i32 {
            return p[((y - r.y) as u32 * r.w + (x - r.x) as u32) as usize];
        }
    }
    BACKGROUND
}

fn check_screen(px: &[u16], layers: &[(Rect, &[u16])]) {
    for y in (0..HEIGHT).step_by(7) {
        for x in (0..WIDTH).step_by(5) {
            assert_eq!(at(px, x, y), expected(layers, x as i32, y as i32), "logical ({x}, {y})");
        }
    }
}

/// Every pixel of `want` is in exactly one rectangle of `d`, and `d` holds nothing else.
fn covers_exactly(d: &Damage, want: &[Rect]) {
    let mut n = vec![0u8; (WIDTH * HEIGHT) as usize];
    for r in d.rects() {
        for y in r.y..r.y + r.h as i32 {
            for x in r.x..r.x + r.w as i32 {
                n[(y as u32 * WIDTH + x as u32) as usize] += 1;
            }
        }
    }
    for y in 0..HEIGHT as i32 {
        for x in 0..WIDTH as i32 {
            let inside = want.iter().any(|r| !r.intersect(&Rect::new(x, y, 1, 1)).is_empty());
            assert_eq!(n[(y as u32 * WIDTH + x as u32) as usize], inside as u8, "({x}, {y})");
        }
    }
}

#[test]
fn damage_keeps_overlaps_disjoint_and_collapses_when_full() {
    let mut d = Damage::EMPTY;
    let (a, b) = (Rect::new(0, 0, 10, 10), Rect::new(5, 5, 10, 10));
    d.add(a);
    d.add(b);
    covers_exactly(&d, &[a, b]);
    assert_eq!(d.area(), 100 + 100 - 25);
    d.add(Rect::new(2, 2, 3, 3));
    assert_eq!(d.area(), 175, "a rectangle already held adds nothing");
    d.add(Rect::new(100, 100, 0, 5));
    assert_eq!(d.area(), 175, "an empty rectangle is dropped");
    let mut added = vec![a, b];
    for i in 0..DAMAGE_RECTS as i32 {
        let r = Rect::new(50 + i * 20, 300, 10, 10);
        d.add(r);
        added.push(r);
    }
    // Full lists collapsed on the way: still bounded, disjoint, and covering everything added.
    assert!(d.rects().len() < DAMAGE_RECTS);
    for (i, r) in d.rects().iter().enumerate() {
        assert!(d.rects()[i + 1..].iter().all(|o| o.intersect(r).is_empty()), "overlap in {:?}", d.rects());
    }
    for r in &added {
        assert_eq!(d.rects().iter().map(|o| o.intersect(r).area()).sum::<u64>(), r.area(), "{r:?} not covered");
    }
}

#[test]
fn a_rectangle_across_two_held_ones_adds_only_what_they_miss() {
    let mut d = Damage::EMPTY;
    let rs = [Rect::new(0, 0, 10, 10), Rect::new(20, 0, 10, 10), Rect::new(5, 5, 20, 2)];
    rs.iter().for_each(|r| d.add(*r));
    covers_exactly(&d, &rs);
    assert_eq!(d.area(), 100 + 100 + 10 * 2);
}

#[test]
fn minus_leaves_four_disjoint_pieces_around_the_hole() {
    let (r, hole) = (Rect::new(0, 0, 10, 10), Rect::new(3, 4, 2, 2));
    let p = r.minus(&hole);
    assert_eq!(p.iter().map(|x| x.area()).sum::<u64>(), 100 - 4);
    assert_eq!(r.minus(&Rect::new(50, 50, 1, 1))[0], r, "no overlap: itself");
    assert!(r.minus(&Rect::new(-5, -5, 30, 30)).iter().all(Rect::is_empty), "covered whole: nothing");
}

#[test]
fn surfaces_answer_their_owner_only() {
    let mut c = Compositor::new();
    let a = c.create(1, 100, 100).unwrap();
    assert_eq!(c.present(a, 2), Err(Error::NoSurface));
    assert_eq!(c.damage(a, 2, Rect::new(0, 0, 1, 1)), Err(Error::NoSurface));
    assert_eq!(c.release(a, 2), Err(Error::NoSurface));
    assert_eq!(c.create(1, 0, 5), Err(Error::BadSize));
    assert_eq!(c.create(1, WIDTH + 1, 5), Err(Error::BadSize));
    assert_eq!(c.present(a, 1), Ok(1));
    assert_eq!(c.release(a, 1), Ok(()));
    assert_eq!(c.present(a, 1), Err(Error::NoSurface));
}

#[test]
fn the_table_is_bounded_and_ids_are_not_reused() {
    let mut c = Compositor::new();
    let ids: Vec<u32> = (0..SURFACES).map(|_| c.create(7, 8, 8).unwrap()).collect();
    assert_eq!(c.create(7, 8, 8), Err(Error::Full));
    c.release(ids[3], 7).unwrap();
    let again = c.create(7, 8, 8).unwrap();
    assert!(!ids.contains(&again));
    assert!(!c.holds(ids[3]) && c.holds(again));
    assert_eq!(c.release_owner(7), SURFACES);
    assert!(c.create(9, 8, 8).is_ok());
}

#[test]
fn focus_falls_back_to_a_shell_surface_never_to_an_app() {
    let mut c = Compositor::new();
    assert_eq!(c.focus(), None);
    let app = c.create(2, 100, 100).unwrap();
    c.present(app, 2).unwrap();
    assert_eq!(c.focus(), None, "an app's first surface takes no focus (focus-follows-topmost did)");
    let a = c.create_shell(1, 100, 100).unwrap();
    let b = c.create(3, 100, 100).unwrap();
    assert_eq!(c.focus(), None, "nothing presented yet");
    c.present(a, 1).unwrap();
    assert_eq!(c.focus(), Some(1));
    c.present(b, 3).unwrap();
    assert_eq!(c.focus(), Some(1), "b is on top but did not take focus");
    c.place(a, 1, -200, 0).unwrap();
    assert_eq!(c.focus(), None, "a surface wholly off the screen takes no input, and no app inherits it");
    c.place(a, 1, 0, 0).unwrap();
    assert_eq!(c.focus(), Some(1));
    c.user_focus(b).unwrap();
    assert_eq!(c.release_owner(3), 1);
    assert_eq!(c.focus(), Some(1), "back to the shell, not to the app left on top");
}

#[test]
fn a_background_app_cannot_steal_focus() {
    let mut c = Compositor::new();
    let home = c.create_shell(1, 100, 100).unwrap();
    c.present(home, 1).unwrap();
    let bg = c.create(2, 100, 100).unwrap();
    c.present(bg, 2).unwrap();
    // every call an app has: create, present, damage, raise of its own surface
    c.damage(bg, 2, Rect::new(0, 0, 10, 10)).unwrap();
    assert_eq!(c.raise(bg, 2, Caps::NONE), Err(Error::NotPermitted));
    c.present(bg, 2).unwrap();
    assert_eq!(c.focus(), Some(1));
    // asking for focus without the shell capability is refused, as is naming another owner's surface
    assert_eq!(c.focus_to(bg, Caps::NONE), Err(Error::NotPermitted));
    assert_eq!(c.focus(), Some(1));
}

#[test]
fn the_shell_and_the_user_move_focus() {
    let mut c = Compositor::new();
    let a = c.create(1, 100, 100).unwrap();
    let b = c.create(2, 100, 100).unwrap();
    let hidden = c.create(3, 100, 100).unwrap();
    c.present(a, 1).unwrap();
    c.present(b, 2).unwrap();
    assert_eq!(c.focus_to(hidden, Caps::SHELL), Err(Error::NotFocusable));
    assert_eq!(c.focus_to(999, Caps::SHELL), Err(Error::NoSurface));
    c.focus_to(b, Caps::SHELL).unwrap();
    assert_eq!(c.focus(), Some(2));
    c.user_focus(a).unwrap();
    assert_eq!(c.focus(), Some(1));
    // the focused surface is now on top
    assert_eq!(c.pixel_at(1, 1, |_| None), BACKGROUND);
}

#[test]
fn two_surfaces_compose_in_order_into_both_buffers() {
    let mut c = Compositor::new();
    let (ra, rb) = (Rect::new(40, 60, 300, 200), Rect::new(200, 150, 400, 500));
    let a = c.create_shell(1, ra.w, ra.h).unwrap();
    let b = c.create(2, rb.w, rb.h).unwrap();
    c.place(a, 1, ra.x, ra.y).unwrap();
    c.place(b, 2, rb.x, rb.y).unwrap();
    let (mut pa, pb) = (picture(ra.w, ra.h, 0x1111), picture(rb.w, rb.h, 0x2222));
    c.present(a, 1).unwrap();
    c.present(b, 2).unwrap();
    // the shell's surface went on top with the focus
    c.raise(b, 2, Caps::SHELL).unwrap();
    let mut bufs = [vec![SENTINEL; (WIDTH * HEIGHT) as usize], vec![SENTINEL; (WIDTH * HEIGHT) as usize]];
    for (i, px) in bufs.iter_mut().enumerate() {
        let pics = [(a, pa.clone()), (b, pb.clone())];
        c.compose(i, &mut frame(px), |id| pics.iter().find(|p| p.0 == id).map(|p| &p.1[..]));
        check_screen(px, &[(ra, &pa), (rb, &pb)]);
        assert!(!c.dirty(i));
    }
    // a changes under b, and is raised: both buffers catch up, each on its own compose.
    pa.iter_mut().for_each(|p| *p ^= 0x00F0);
    c.damage(a, 1, Rect::new(0, 0, ra.w, ra.h)).unwrap();
    c.present(a, 1).unwrap();
    c.raise(a, 1, Caps::NONE).unwrap();
    for (i, px) in bufs.iter_mut().enumerate() {
        let pics = [(a, pa.clone()), (b, pb.clone())];
        c.compose(i, &mut frame(px), |id| pics.iter().find(|p| p.0 == id).map(|p| &p.1[..]));
        check_screen(px, &[(rb, &pb), (ra, &pa)]);
    }
}

/// A canvas that counts what is written, per pixel (logical), to prove each damaged pixel is written once.
struct Count(Vec<u8>);
impl Canvas for Count {
    fn fill(&mut self, r: Rect, _: u16) {
        self.mark(r);
    }
    fn blit(&mut self, r: Rect, _: &[u16], _: usize, _: u32, _: u32) {
        self.mark(r);
    }
    fn blit_native(&mut self, r: Rect, _: &[u16], _: u32, _: u32, _: u32, _: u32) {
        self.mark(r);
    }
}
impl Count {
    fn mark(&mut self, r: Rect) {
        for y in r.y..r.y + r.h as i32 {
            for x in r.x..r.x + r.w as i32 {
                self.0[(y as u32 * WIDTH + x as u32) as usize] += 1;
            }
        }
    }
}

/// Bench da8390a0: two overlapping surfaces redrawn whole cost 620k pixel writes a frame (their bounding box filled
/// with background, then each surface over it): 25 ms a compose. Every damaged pixel is written exactly once, and
/// nothing outside the surfaces is touched when only they changed.
#[test]
fn overlapping_surfaces_cost_each_damaged_pixel_once() {
    let mut c = Compositor::new();
    let (ra, rb) = (Rect::new(40, 80, 400, 400), Rect::new(300, 320, 380, 300));
    let a = c.create(101, ra.w, ra.h).unwrap();
    let b = c.create(102, rb.w, rb.h).unwrap();
    c.place(a, 101, ra.x, ra.y).unwrap();
    c.place(b, 102, rb.x, rb.y).unwrap();
    c.present(a, 101).unwrap();
    c.present(b, 102).unwrap();
    let (pa, pb) = (picture(ra.w, ra.h, 1), picture(rb.w, rb.h, 2));
    let mut first = Count(vec![0; (WIDTH * HEIGHT) as usize]);
    c.compose(0, &mut first, |id| Some(if id == a { &pa[..] } else { &pb[..] }));
    assert!(first.0.iter().all(|&n| n == 1), "the first compose paints the whole screen once");
    for _ in 0..2 {
        c.damage(a, 101, Rect::new(0, 0, ra.w, ra.h)).unwrap();
        c.present(a, 101).unwrap();
        c.damage(b, 102, Rect::new(0, 0, rb.w, rb.h)).unwrap();
        c.present(b, 102).unwrap();
    }
    let mut cnt = Count(vec![0; (WIDTH * HEIGHT) as usize]);
    let written = c.compose(0, &mut cnt, |id| Some(if id == a { &pa[..] } else { &pb[..] }));
    let union = ra.area() + rb.area() - ra.intersect(&rb).area();
    assert_eq!(written, union);
    assert!(cnt.0.iter().all(|&n| n <= 1), "a pixel written twice");
    assert_eq!(cnt.0.iter().filter(|&&n| n == 1).count() as u64, union);
}

/// Buffer age (double buffering): a buffer is one flip stale, so its compose repaints this frame's damage and the
/// frame before's, which the other buffer drew; never more.
#[test]
fn the_back_buffer_repaints_this_and_the_previous_frames_damage_only() {
    let mut c = Compositor::new();
    let a = c.create(1, 400, 400).unwrap();
    c.present(a, 1).unwrap();
    let pic = picture(400, 400, 5);
    for b in 0..2 {
        c.compose(b, &mut Count(vec![0; (WIDTH * HEIGHT) as usize]), |_| Some(&pic[..]));
    }
    let (r1, r2) = (Rect::new(0, 0, 50, 50), Rect::new(100, 100, 30, 30));
    c.damage(a, 1, r1).unwrap();
    c.present(a, 1).unwrap();
    assert_eq!(c.compose(0, &mut Count(vec![0; (WIDTH * HEIGHT) as usize]), |_| Some(&pic[..])), r1.area());
    c.damage(a, 1, r2).unwrap();
    c.present(a, 1).unwrap();
    let mut cnt = Count(vec![0; (WIDTH * HEIGHT) as usize]);
    let n = c.compose(1, &mut cnt, |_| Some(&pic[..]));
    assert_eq!(n, r1.area() + r2.area(), "buffer 1 missed frame 1's damage and has frame 2's");
    assert_eq!(c.compose(0, &mut Count(vec![0; (WIDTH * HEIGHT) as usize]), |_| Some(&pic[..])), r2.area());
}

/// Buffer age with motion: a surface moved every frame, composes alternating between the buffers; after each
/// compose its buffer equals a full redraw of the current scene (`pixel_at`), so no stale strip survives.
#[test]
fn a_moving_surface_leaves_no_stale_pixels_in_either_buffer() {
    let mut c = Compositor::new();
    let (a, b) = (c.create(1, 120, 90).unwrap(), c.create(2, 200, 200).unwrap());
    let (mut pa, pb) = (picture(120, 90, 0x0A0A), picture(200, 200, 0x0B0B));
    c.place(b, 2, 300, 300).unwrap();
    c.present(a, 1).unwrap();
    c.present(b, 2).unwrap();
    let mut bufs = [vec![SENTINEL; (WIDTH * HEIGHT) as usize], vec![SENTINEL; (WIDTH * HEIGHT) as usize]];
    for step in 0..12i32 {
        if step > 0 {
            c.place(a, 1, step * 37, step * 29).unwrap();
            pa.iter_mut().for_each(|p| *p = p.wrapping_add(1));
            c.damage(a, 1, Rect::new(0, 0, 120, 90)).unwrap();
            c.present(a, 1).unwrap();
        }
        let i = step as usize % 2;
        let pics = |id: u32| Some(if id == a { &pa[..] } else { &pb[..] });
        c.compose(i, &mut frame(&mut bufs[i]), pics);
        for y in (0..HEIGHT).step_by(3) {
            for x in (0..WIDTH).step_by(3) {
                assert_eq!(at(&bufs[i], x, y), c.pixel_at(x as i32, y as i32, pics), "step {step} buf {i} ({x}, {y})");
            }
        }
    }
}

/// Bench b98c57e4: the bench scene must stay a handful of maximal copies, not many narrow ones: two overlapping
/// surfaces redrawn whole are 6 blits (A's two bands, B's visible part in three bands, A's left part beside B) and
/// no fill.
#[test]
fn the_bench_scene_is_six_maximal_blits() {
    struct Calls(Vec<(bool, Rect)>);
    impl Canvas for Calls {
        fn fill(&mut self, r: Rect, _: u16) {
            self.0.push((true, r));
        }
        fn blit(&mut self, r: Rect, _: &[u16], _: usize, _: u32, _: u32) {
            self.0.push((false, r));
        }
        fn blit_native(&mut self, r: Rect, _: &[u16], _: u32, _: u32, _: u32, _: u32) {
            self.0.push((false, r));
        }
    }
    let mut c = Compositor::new();
    let (ra, rb) = (Rect::new(40, 80, 400, 400), Rect::new(300, 320, 380, 300));
    let a = c.create(101, ra.w, ra.h).unwrap();
    let b = c.create(102, rb.w, rb.h).unwrap();
    c.place(a, 101, ra.x, ra.y).unwrap();
    c.place(b, 102, rb.x, rb.y).unwrap();
    c.present(a, 101).unwrap();
    c.present(b, 102).unwrap();
    let (pa, pb) = (picture(ra.w, ra.h, 1), picture(rb.w, rb.h, 2));
    c.compose(0, &mut Calls(Vec::new()), |id| Some(if id == a { &pa[..] } else { &pb[..] }));
    for s in [(a, 101, ra), (b, 102, rb)] {
        c.damage(s.0, s.1, Rect::new(0, 0, s.2.w, s.2.h)).unwrap();
        c.present(s.0, s.1).unwrap();
    }
    let mut calls = Calls(Vec::new());
    c.compose(0, &mut calls, |id| Some(if id == a { &pa[..] } else { &pb[..] }));
    assert!(calls.0.iter().all(|(fill, _)| !fill), "{:?}", calls.0);
    assert!(calls.0.len() <= 6, "{} copies: {:?}", calls.0.len(), calls.0);
    assert!(calls.0.iter().all(|(_, r)| r.w >= 140 && r.h >= 140), "a narrow copy: {:?}", calls.0);
}

/// A panel-native picture copied with `blit_native` shows the same as the upright picture through `blit`.
#[test]
fn a_native_picture_blits_to_the_same_pixels() {
    let (w, h) = (90u32, 70u32);
    let up = picture(w, h, 0x0C0C);
    // Native: logical column c is the run at (w - 1 - c) * h, top to bottom.
    let mut native = vec![0u16; (w * h) as usize];
    for c in 0..w {
        for r in 0..h {
            native[((w - 1 - c) * h + r) as usize] = up[(r * w + c) as usize];
        }
    }
    let (mut a, mut b) = (vec![SENTINEL; (WIDTH * HEIGHT) as usize], vec![SENTINEL; (WIDTH * HEIGHT) as usize]);
    let r = Rect::new(-10, 650, w, h);
    frame(&mut a).blit(r, &up, w as usize, 0, 0);
    frame(&mut b).blit_native(r, &native, w, h, 0, 0);
    assert!(a == b, "native and upright copies differ");
    assert_eq!(at(&b, 0, 650), up[10]);
}

/// An upright picture in the panel's order (`Layout::Panel`).
fn to_panel(up: &[u16], w: u32, h: u32) -> Vec<u16> {
    let mut native = vec![0u16; (w * h) as usize];
    for c in 0..w {
        for r in 0..h {
            native[((w - 1 - c) * h + r) as usize] = up[(r * w + c) as usize];
        }
    }
    native
}

/// The same scene with panel-order pictures composes to the same framebuffer, and `pixel_at` agrees.
#[test]
fn a_panel_layout_compositor_shows_the_same_scene() {
    let (ra, rb) = (Rect::new(-20, 80, 400, 400), Rect::new(300, 320, 380, 300));
    let (pa, pb) = (picture(ra.w, ra.h, 0x0D0D), picture(rb.w, rb.h, 0x0E0E));
    let (na, nb) = (to_panel(&pa, ra.w, ra.h), to_panel(&pb, rb.w, rb.h));
    let mut out = Vec::new();
    for layout in [Layout::Upright, Layout::Panel] {
        let mut c = Compositor::new().with_layout(layout);
        let a = c.create(1, ra.w, ra.h).unwrap();
        let b = c.create(2, rb.w, rb.h).unwrap();
        c.place(a, 1, ra.x, ra.y).unwrap();
        c.place(b, 2, rb.x, rb.y).unwrap();
        c.present(a, 1).unwrap();
        c.present(b, 2).unwrap();
        let pics = |id: u32| match (layout, id == a) {
            (Layout::Upright, true) => Some(&pa[..]),
            (Layout::Upright, false) => Some(&pb[..]),
            (Layout::Panel, true) => Some(&na[..]),
            (Layout::Panel, false) => Some(&nb[..]),
        };
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        c.compose(0, &mut frame(&mut px), pics);
        for y in (0..HEIGHT).step_by(7) {
            for x in (0..WIDTH).step_by(5) {
                assert_eq!(at(&px, x, y), c.pixel_at(x as i32, y as i32, pics), "{layout:?} ({x}, {y})");
            }
        }
        out.push(px);
    }
    assert!(out[0] == out[1], "upright and panel layouts differ on the glass");
}

#[test]
fn compose_writes_only_the_damage() {
    let mut c = Compositor::new();
    let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
    c.compose(0, &mut frame(&mut px), |_| None);
    let a = c.create(1, 100, 100).unwrap();
    let pic = picture(100, 100, 0x3333);
    c.present(a, 1).unwrap();
    c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
    px.iter_mut().for_each(|p| *p = SENTINEL);
    c.damage(a, 1, Rect::new(10, 20, 5, 6)).unwrap();
    c.damage(a, 1, Rect::new(90, 90, 50, 50)).unwrap(); // clipped to the surface
    c.present(a, 1).unwrap();
    let mut f = frame(&mut px);
    let n = c.compose(0, &mut f, |_| Some(&pic[..]));
    assert_eq!(n, 5 * 6 + 10 * 10);

    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let inside =
                (10..15).contains(&x) && (20..26).contains(&y) || (90..100).contains(&x) && (90..100).contains(&y);
            let v = at(&px, x, y);
            if inside {
                assert_eq!(v, pic[(y * 100 + x) as usize]);
            } else {
                assert_eq!(v, SENTINEL, "({x}, {y}) written outside the damage");
            }
        }
    }
}

#[test]
fn a_surface_under_a_whole_cover_is_not_read() {
    let mut c = Compositor::new();
    let low = c.create(1, 720, 720).unwrap();
    let top = c.create(2, 720, 720).unwrap();
    c.present(low, 1).unwrap();
    c.present(top, 2).unwrap();
    let pic = picture(720, 720, 0x4444);
    let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
    let mut asked = Vec::new();
    c.compose(0, &mut frame(&mut px), |id| {
        asked.push(id);
        Some(&pic[..])
    });
    assert_eq!(asked, [top]);
}

#[test]
fn a_missing_or_short_picture_shows_background_and_release_repaints() {
    let mut c = Compositor::new();
    let a = c.create(1, 200, 200).unwrap();
    c.present(a, 1).unwrap();
    let short = vec![0x5555u16; 200 * 199];
    let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
    c.compose(0, &mut frame(&mut px), |_| Some(&short[..]));
    assert_eq!(at(&px, 10, 10), BACKGROUND);
    let pic = picture(200, 200, 0x6666);
    c.damage(a, 1, Rect::new(0, 0, 200, 200)).unwrap();
    c.present(a, 1).unwrap();
    c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
    assert_eq!(at(&px, 10, 10), pic[10 * 200 + 10]);
    c.release(a, 1).unwrap();
    assert_eq!(c.damage_of(0).rects(), &[Rect::new(0, 0, 200, 200)]);
    c.compose(0, &mut frame(&mut px), |_| None);
    assert_eq!(at(&px, 10, 10), BACKGROUND);
}

#[test]
fn a_surface_partly_off_screen_is_clipped_with_the_right_offset() {
    let mut c = Compositor::new();
    let a = c.create(1, 100, 100).unwrap();
    c.place(a, 1, -30, 680).unwrap();
    c.present(a, 1).unwrap();
    let pic = picture(100, 100, 0x7777);
    let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
    c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
    check_screen(&px, &[(Rect::new(-30, 680, 100, 100), &pic)]);
    assert_eq!(at(&px, 0, 680), pic[30]);
    assert_eq!(at(&px, 69, 719), pic[39 * 100 + 99]);
}

#[test]
fn a_blit_from_a_short_source_clips_instead_of_panicking() {
    let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
    let src = vec![9u16; 50 * 10 + 20];
    let mut f = frame(&mut px);
    f.blit(Rect::new(0, 0, 50, 50), &src, 50, 0, 0);
    assert_eq!(f.take_dirty(), Some((WIDTH - 50, WIDTH)));

    assert_eq!(at(&px, 0, 9), 9);
    assert_eq!(at(&px, 0, 10), SENTINEL, "row 10 is not whole in the source");
    let mut short = vec![SENTINEL; 1000];
    Frame::new(&mut short, WIDTH as usize).unwrap().blit(Rect::SCREEN, &src, 50, 0, 0);
}

#[test]
fn a_flip_keeps_both_buffers_until_it_lands() {
    let mut f = Flip::new();
    assert_eq!((f.front(), f.back()), (0, Some(1)));
    assert!(f.queue());
    assert_eq!(f.back(), None, "nothing may be drawn while the flip is pending");
    assert!(!f.queue(), "one flip at a time");
    assert_eq!(f.front(), 0, "the old front is on the glass until the flip lands");
    assert!(f.land());
    assert_eq!((f.front(), f.back(), f.flips), (1, Some(0), 1));
    assert!(f.queue() && f.land());
    assert_eq!(f.front(), 0);
}

#[test]
fn a_flip_lands_only_when_told_and_names_its_target() {
    let mut f = Flip::new();
    assert!(!f.land(), "nothing pending");
    assert_eq!(f.pending(), None);
    assert!(f.queue());
    assert_eq!((f.pending(), f.back()), (Some(1), None));
    assert!(f.land());
    assert_eq!((f.front(), f.back(), f.pending(), f.flips), (1, Some(0), None, 1));
}

/// rev-632 L1: adversarial sequences (a fixed LCG of overlapping, nested and edge-touching rectangles) keep the list
/// bounded, disjoint and covering everything added, through the worklist and its collapses.
#[test]
fn damage_stays_bounded_disjoint_and_covering_under_any_sequence() {
    let mut seed = 0x2545_F491_u32;
    let mut next = |m: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) % m
    };
    for _ in 0..200 {
        let mut d = Damage::EMPTY;
        let mut added = Vec::new();
        for _ in 0..(1 + next(30)) {
            let r = Rect::new(next(700) as i32, next(700) as i32, 1 + next(200), 1 + next(200));
            d.add(r);
            added.push(r);
            assert!(d.rects().len() <= DAMAGE_RECTS);
            for (i, a) in d.rects().iter().enumerate() {
                assert!(d.rects()[i + 1..].iter().all(|b| b.intersect(a).is_empty()), "overlap {:?}", d.rects());
            }
            for r in &added {
                let covered: u64 = d.rects().iter().map(|o| o.intersect(r).area()).sum();
                assert_eq!(covered, r.area(), "{r:?} not covered by {:?}", d.rects());
            }
        }
    }
}

#[test]
fn a_background_surface_is_created_below_the_focused_one() {
    let mut c = Compositor::new();
    let home = c.create_shell(1, 100, 100).unwrap();
    c.present(home, 1).unwrap();
    let bg = c.create(2, 100, 100).unwrap();
    c.present(bg, 2).unwrap();
    let (ph, pb) = (vec![0x1111u16; 100 * 100], vec![0x2222u16; 100 * 100]);
    assert_eq!(c.pixel_at(5, 5, |id| Some(if id == home { &ph[..] } else { &pb[..] })), 0x1111, "home stays on top");
}

#[test]
fn an_app_raises_its_own_surface_only_while_focused() {
    let mut c = Compositor::new();
    let a = c.create_shell(1, 100, 100).unwrap();
    c.present(a, 1).unwrap();
    let b = c.create(2, 100, 100).unwrap();
    c.present(b, 2).unwrap();
    assert_eq!(c.raise(a, 1, Caps::NONE), Ok(()), "the focused app may");
    assert_eq!(c.raise(b, 2, Caps::NONE), Err(Error::NotPermitted));
    assert_eq!(c.raise(b, 2, Caps::SHELL), Ok(()), "the shell may");
    assert_eq!(c.raise(a, 2, Caps::SHELL), Err(Error::NoSurface), "still only the owner's surface");
    assert_eq!(c.focus(), Some(1), "raising never moves focus");
}

#[test]
fn passes_of_two_surfaces_paint_what_one_compose_paints() {
    let rects = [Rect::new(10, 10, 300, 300), Rect::new(100, 50, 300, 300), Rect::new(200, 200, 300, 300)];
    let build = || {
        let mut c = Compositor::new();
        let ids: Vec<u32> = rects
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let id = c.create(i as u32 + 1, r.w, r.h).unwrap();
                c.place(id, i as u32 + 1, r.x, r.y).unwrap();
                id
            })
            .collect();
        for (i, id) in ids.iter().enumerate() {
            c.present(*id, i as u32 + 1).unwrap();
        }
        (c, ids)
    };
    let pics: Vec<Vec<u16>> =
        rects.iter().enumerate().map(|(i, r)| picture(r.w, r.h, 0x1000 * (i as u16 + 1))).collect();
    let (mut one, ids) = build();
    let (mut many, _) = build();
    let (mut a, mut b) = (vec![SENTINEL; (WIDTH * HEIGHT) as usize], vec![SENTINEL; (WIDTH * HEIGHT) as usize]);
    let find = |id: u32| ids.iter().position(|&i| i == id).map(|k| &pics[k][..]);
    one.compose(0, &mut frame(&mut a), find);
    // the passes: two surfaces at a time, topmost first, the background in the first
    let mut vis = [0u32; SURFACES];
    let n = many.visible_in_damage(0, &mut vis);
    assert_eq!(n, 3);
    for (k, chunk) in vis[..n].chunks(2).enumerate() {
        many.compose_pass(0, &mut frame(&mut b), |id| chunk.contains(&id), k == 0, find);
    }
    many.finish(0);
    assert!(!many.dirty(0));
    assert!(a == b, "passes differ from one compose");
}
