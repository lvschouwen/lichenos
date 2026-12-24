//! A change is painted once, and what it left out of the other buffer comes along with the next one (#876). The reference
//! is a painter of the test's own: every shown surface whole, from the bottom up, and the banner over them.
use super::*;
use crate::words::tests::Noise;

/// What a full repaint shows now, in panel order.
fn full(s: &Service<Mem, Out>) -> Vec<u16> {
    let (w, h) = (WIDTH as i32, HEIGHT as i32);
    let mut px = vec![crate::compose::BACKGROUND; (w * h) as usize];
    for (id, r) in s.comp.scene() {
        let key = s.slots.iter().flatten().find(|t| t.comp == id).expect("a shown surface has its memory").key;
        let (pic, sw, sh) = (&s.mem.objs[&key], r.w as i32, r.h as i32);
        let (y0, y1) = (r.y.max(0), (r.y + sh).min(h));
        for x in r.x.max(0)..(r.x + sw).min(w) {
            if y0 < y1 {
                let from = ((sw - 1 - (x - r.x)) * sh + y0 - r.y) as usize;
                let to = ((w - 1 - x) * h + y0) as usize;
                let n = (y1 - y0) as usize;
                px[to..to + n].copy_from_slice(&pic[from..from + n]);
            }
        }
    }
    if let Some(c) = &s.banner {
        banner::draw(&mut px, c, Rect::SCREEN);
    }
    px
}

/// One step. A buffer that goes to the glass by it, also by a flip that was answered with an error, is a full repaint.
/// The pixels it painted from the surfaces, 0 when no flip was queued.
fn checked_step(s: &mut Service<Mem, Out>) -> (Step, u64) {
    let (was, back) = (s.out.pending, s.out.front ^ 1);
    let area = s.comp.damage_of(back).area();
    let step = s.step();
    let queued = was.is_none() && s.out.pending.is_some();
    if let (true, Some(b)) = (queued, s.out.pending) {
        assert!(s.out.glass[b] == full(s), "buffer {b} goes to the glass and is not what a full repaint shows");
    }
    (step, if queued { area } else { 0 })
}

/// Step and land until there is nothing to do: the flips it took and the pixels painted. The glass is then right.
fn show(s: &mut Service<Mem, Out>) -> (usize, u64) {
    let (mut flips, mut painted) = (0, 0);
    loop {
        let (step, px) = checked_step(s);
        painted += px;
        match step {
            Step::Flipped { .. } => flips += 1,
            Step::Idle if s.out.pending.is_none() => break,
            Step::Idle => {}
            Step::Retry(e) => panic!("nothing fails here: {e}"),
        }
        assert!(flips < 10, "it never comes to rest");
        s.out.land();
    }
    assert!(s.out.glass[s.out.front] == full(s), "at rest, and the glass is not what a full repaint shows");
    (flips, painted)
}

/// Change `r` of surface `id` to `c` and tell the service, without presenting.
fn draw(s: &mut Service<Mem, Out>, who: Caller, id: u32, r: WRect, c: u16) {
    let slot = s.slots.iter().flatten().find(|x| x.id == id).copied().unwrap();
    let pic = s.mem.objs.get_mut(&slot.key).unwrap();
    for x in r.x..r.x + r.w {
        let at = (slot.w - 1 - x) as usize * slot.h as usize + r.y as usize;
        for (k, p) in pic[at..at + r.h as usize].iter_mut().enumerate() {
            *p = c ^ (k as u16) ^ (x << 5);
        }
    }
    s.call(who, Request::Damage { surface: id, rect: r }).unwrap();
}

fn present(s: &mut Service<Mem, Out>, who: Caller, id: u32) {
    s.call(who, Request::Present { surface: id }).unwrap();
}

#[test]
fn a_frame_of_a_game_is_composed_once() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 640, 400);
    subscribe(&mut s, A, id, true).unwrap();
    paint(&mut s, A, id, 1);
    show(&mut s);
    // the other buffer has never been painted: the second frame brings it up whole
    paint(&mut s, A, id, 2);
    assert_eq!(show(&mut s), (1, 720 * 720));
    for n in 3..12 {
        while poll(&mut s, A).is_some() {}
        paint(&mut s, A, id, n);
        assert_eq!(show(&mut s), (1, 640 * 400), "composes and painted pixels of frame {n}");
        assert!(matches!(poll(&mut s, A), Some(Event::PresentDone { .. })), "and it is reported");
        assert_eq!(poll(&mut s, A), None, "once");
    }
}

#[test]
fn what_a_buffer_missed_is_painted_with_the_next_change() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 720, 720);
    for c in 1..3 {
        paint(&mut s, A, id, c);
        show(&mut s);
    }
    let rect = |x, w| WRect { x, y: 10, w, h: 20 };
    let mut change = |r: WRect, c| {
        draw(&mut s, A, id, r, c);
        present(&mut s, A, id);
        show(&mut s)
    };
    // the picture before was whole, and this buffer missed it
    assert_eq!(change(rect(600, 10), 3), (1, 720 * 720));
    assert_eq!(change(rect(0, 30), 4), (1, 200 + 600), "this change and the one before");
    assert_eq!(change(rect(0, 30), 5), (1, 600), "the same place twice is painted once");
}

#[test]
fn a_picture_being_drawn_is_not_shown_before_its_present() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 720, 720);
    subscribe(&mut s, A, id, true).unwrap();
    paint(&mut s, A, id, 0x1111);
    assert!(matches!(s.step(), Step::Flipped { .. }));
    assert!(poll(&mut s, A).is_some(), "told as soon as the frame is queued");
    // the app goes on with its next picture while the last one is on its way to the panel
    let key = s.slots[0].unwrap().key;
    s.mem.objs.get_mut(&key).unwrap()[..5000].fill(0x2222);
    s.out.land();
    assert_eq!(s.step(), Step::Idle);
    assert!(s.out.glass[s.out.front].iter().all(|&p| p == 0x1111));
}

#[test]
fn an_empty_present_is_reported_while_the_last_flip_is_pending() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 100, 100);
    subscribe(&mut s, A, id, true).unwrap();
    paint(&mut s, A, id, 1);
    s.step();
    poll(&mut s, A).expect("the first frame");
    present(&mut s, A, id);
    assert_eq!((s.step(), s.out.pending), (Step::Idle, Some(1)));
    assert!(matches!(poll(&mut s, A), Some(Event::PresentDone { .. })), "its picture is queued already");
}

/// A game that waits behind Home (#987): its pictures cost no compose and no flip, it hears of them once a second, and the
/// newest one is there when it comes back.
#[test]
fn a_covered_app_paints_nothing_and_is_told_once_a_second() {
    const HOME: Caller = CALLERS[3];
    let mut s = service();
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    let (game, _) = create(&mut s, A, 720, 560);
    subscribe(&mut s, A, game, true).unwrap();
    s.call(HOME, Request::Focus { pid: A.pid }).unwrap();
    paint(&mut s, A, game, 1);
    show(&mut s);
    poll(&mut s, A).expect("in front it hears at once");
    s.system_raise().unwrap();
    show(&mut s);
    // sixteen passes a second, a new picture whenever the app hears that the last one is done
    let flips = s.out.flips.len();
    let mut pictures = 1;
    paint(&mut s, A, game, 2);
    for now in (0..10_000_000).step_by(62_500) {
        s.tick(5_000_000 + now);
        assert_eq!(checked_step(&mut s), (Step::Idle, 0));
        if poll(&mut s, A).is_some() {
            pictures += 1;
            paint(&mut s, A, game, 1 + pictures);
        }
    }
    assert_eq!((s.out.flips.len() - flips, pictures), (0, 11));
    // back in front: its newest picture, and the answer that was still due
    s.call(HOME, Request::Focus { pid: A.pid }).unwrap();
    show(&mut s);
    assert_eq!(at(&s.out, s.out.front, 10, 10), 1 + pictures);
    assert!(poll(&mut s, A).is_some());
    paint(&mut s, A, game, 99);
    assert_eq!(show(&mut s).0, 1);
    assert!(poll(&mut s, A).is_some(), "and at full speed again");
}

/// Covered means covered by one surface that is shown: a part that sticks out is painted, and so is all of it under a surface
/// that nobody has presented yet.
#[test]
fn an_app_that_is_seen_in_part_is_painted_as_before() {
    let mut s = service();
    let (under, _) = create(&mut s, A, 300, 200);
    subscribe(&mut s, A, under, true).unwrap();
    paint(&mut s, A, under, 1);
    let (over, _) = create(&mut s, B, 300, 200);
    s.call(CALLERS[3], Request::Focus { pid: B.pid }).unwrap();
    show(&mut s);
    poll(&mut s, A).expect("the first picture");
    let told_and_flips = |s: &mut Service<Mem, Out>, c| {
        paint(s, A, under, c);
        let flips = show(s).0;
        (poll(s, A).is_some(), flips)
    };
    assert_eq!(told_and_flips(&mut s, 2), (true, 1), "nothing of the other one is shown yet");
    paint(&mut s, B, over, 7);
    show(&mut s);
    assert_eq!(told_and_flips(&mut s, 3), (false, 0), "exactly covered");
    let top = s.slots.iter().flatten().find(|t| t.id == over).copied().unwrap();
    s.comp.place(top.comp, top.conn, 1, 0).unwrap();
    show(&mut s);
    while poll(&mut s, A).is_some() {}
    assert_eq!(told_and_flips(&mut s, 4), (true, 1), "one column of it can be seen");
}

#[test]
fn a_failed_flip_is_tried_again_though_nothing_new_came() {
    for fail in [Fail::Refused, Fail::LandsAnyway] {
        let mut s = service();
        let (id, _) = create(&mut s, A, 300, 200);
        subscribe(&mut s, A, id, true).unwrap();
        for c in 1..4 {
            paint(&mut s, A, id, c);
            show(&mut s);
        }
        while poll(&mut s, A).is_some() {}
        paint(&mut s, A, id, 9);
        s.out.fail = Some(fail);
        for _ in 0..3 {
            checked_step(&mut s);
            assert_eq!(poll(&mut s, A), None, "{fail:?}: not told before a flip is taken");
        }
        s.out.fail = None;
        s.out.land();
        assert_eq!(show(&mut s).0, 1, "{fail:?}");
        assert!(poll(&mut s, A).is_some());
    }
}

const C: Caller = Caller { conn: 3, pid: 30, shell: false, system: true };
const CALLERS: [Caller; 4] = [A, B, C, Caller { conn: 9, pid: 90, shell: true, system: true }];

fn some_rect(r: &mut Noise, w: u16, h: u16) -> WRect {
    let (x, y) = (r.next(w as usize) as u16, r.next(h as usize) as u16);
    WRect { x, y, w: 1 + r.next((w - x) as usize) as u16, h: 1 + r.next((h - y) as usize) as u16 }
}

/// A surface the service holds, and whose it is.
fn some_surface(s: &Service<Mem, Out>, r: &mut Noise) -> Option<(Caller, Slot)> {
    let held: Vec<Slot> = s.slots.iter().flatten().copied().collect();
    let slot = *held.get(r.next(held.len().max(1)))?;
    Some((*CALLERS.iter().find(|c| c.conn == slot.conn)?, slot))
}

/// One change of the scene, as clients, the shell, the user and the notices make them.
fn change(s: &mut Service<Mem, Out>, r: &mut Noise) {
    let some = some_surface(s, r);
    match (r.next(20), some) {
        (0..=1, _) | (_, None) => {
            let who = CALLERS[r.next(4)];
            let (w, h) = if r.next(3) == 0 { (720, 720) } else { (1 + r.next(720) as u16, 1 + r.next(720) as u16) };
            let new = s.call(who, Request::SurfaceCreate { width: w, height: h, format: PixelFormat::Rgb565Panel });
            if let Ok((Reply::Surface(i), _)) = new {
                subscribe(s, who, i.surface, r.next(4) != 0).unwrap();
            }
        }
        (2..=9, Some((who, t))) => {
            // more pieces than the damage list holds, at times
            let pieces = if r.next(6) == 0 { 12 } else { 1 + r.next(3) };
            for _ in 0..pieces {
                let piece = some_rect(r, t.w, t.h);
                draw(s, who, t.id, piece, r.next(1 << 16) as u16);
            }
            present(s, who, t.id);
        }
        (10, Some((who, t))) => present(s, who, t.id),
        (11..=13, Some((_, t))) => {
            let (x, y) = (r.next(1000) as i32 - 500, r.next(1000) as i32 - 500);
            s.comp.place(t.comp, t.conn, x, y).unwrap();
        }
        (14, Some((_, t))) => {
            s.call(CALLERS[3], Request::Focus { pid: t.pid }).unwrap();
        }
        (15, _) => {
            let _ = s.system_raise();
        }
        (16, Some((who, t))) => {
            s.call(who, Request::SurfaceRelease { surface: t.id }).unwrap();
        }
        (17, Some((who, _))) => s.peer_closed(who.conn),
        (18, _) => {
            s.set_banner(None);
        }
        _ => {
            let title = r.text(30);
            s.set_banner(Some(card(r.next(1000) as u32, &title)));
        }
    }
}

/// The service ended and a new one starts: no surfaces, and buffers that hold anything (the kernel's own screen, a half
/// painted frame). A flip under way still lands.
fn restart(s: Service<Mem, Out>, r: &mut Noise) -> Service<Mem, Out> {
    let mut out = s.out;
    for b in 0..2 {
        let from = r.next(500_000);
        out.bufs[b][from..from + 18_000].fill(0xBAD0 + b as u16);
        let cpu = out.bufs[b].clone();
        out.glass[b].copy_from_slice(&cpu);
    }
    Service::new(Mem { limit: 4 << 20, ..Mem::default() }, out)
}

/// Whatever comes, in whatever order, with flips and mappings that fail: each buffer that goes to the glass is a full
/// repaint, everything is on the glass once nothing is left to do, and there are never more flips than changes. No app that
/// asked is left without the answer to its present, seen or covered.
#[test]
fn the_glass_is_always_a_full_repaint() {
    let mut half_painted = 0;
    for seed in 1..=8u64 {
        let mut r = Noise(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let mut s = service();
        // a new service has one thing to show: the empty screen
        let mut changes = 1;
        let mut now = 0;
        for i in 0..220 {
            if r.next(60) == 0 {
                s = restart(s, &mut r);
                changes += 1;
            }
            for _ in 0..r.next(3) {
                change(&mut s, &mut r);
                changes += 1;
            }
            s.out.fail = match r.next(12) {
                0 => Some(Fail::Refused),
                1 => Some(Fail::LandsAnyway),
                _ => None,
            };
            // the first mapping, or one of a later pass: the buffer is then half painted
            let maps = (r.next(3) == 0).then(|| [0, 1, MAPPED, MAPPED, 3][r.next(5)]);
            s.mem.maps_left = maps;
            let (step, _) = checked_step(&mut s);
            if step == Step::Retry(err::ENOSPC) && maps.is_some_and(|n| n >= MAPPED) {
                half_painted += 1;
            }
            assert!(s.mem.mapped.is_empty(), "seed {seed}, round {i}: a refusal leaves nothing mapped");
            s.mem.maps_left = None;
            s.out.fail = None;
            if r.next(3) != 0 {
                s.out.land();
            }
            if r.next(10) == 0 {
                s.out.land();
                show(&mut s);
                assert_eq!(show(&mut s), (0, 0), "seed {seed}, round {i}: at rest nothing is painted");
                now += UNSEEN_US;
                s.tick(now);
                let waits = s.slots.iter().flatten().any(|t| t.notify && t.pending.is_some());
                assert!(!waits, "seed {seed}, round {i}: a present without an answer");
            }
        }
        assert!(s.out.flips.len() <= changes, "seed {seed}: {} flips for {changes} changes", s.out.flips.len());
        assert!(s.out.flips.len() > 60, "seed {seed}: it did show something: {}", s.out.flips.len());
    }
    assert!(half_painted > 10, "a mapping of a later pass was refused {half_painted} times");
}
