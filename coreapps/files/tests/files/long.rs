//! Folders longer than what is kept in memory (#980): every entry is reached once, in order, whatever changes meanwhile.
use super::*;
use lichen_files::listing::{KEPT, ROWS};
use lichen_files::model::PART;
use lichen_files::{Next, Turn};

/// `/sd` with `n` files, in an order of their own as a FAT card gives them, a third of them folders.
fn many(n: usize) -> Card {
    let mut items: Vec<(String, bool, u64)> =
        (0..n).map(|i| (format!("{}-{i:04}", ["log", "Log"][i % 2]), i % 3 == 0, i as u64)).collect();
    // 7 has no factor in common with the lengths used here
    items = (0..n).map(|i| items[i * 7 % n].clone()).collect();
    Card { dirs: vec![(ROOT.into(), items)], ..Card::default() }
}

/// The names as the list shows them.
fn sorted(c: &Card) -> Vec<String> {
    let mut v = c.dirs[0].1.clone();
    v.sort_by_key(|(n, dir, _)| (!dir, n.to_lowercase(), n.clone()));
    v.into_iter().map(|i| i.0).collect()
}
fn here(f: &Files<Card>) -> String {
    f.list().get(f.focus()).unwrap().name().into()
}
fn go(f: &mut Files<Card>, by: isize) {
    f.walk(by);
    settle(f);
}
/// The focus on entry `at`, by pages.
fn go_to(f: &mut Files<Card>, at: usize) {
    while f.focus() != at {
        go(f, at as isize - f.focus() as isize);
    }
}

#[test]
fn down_and_up_reach_every_entry_once_and_wrap_at_both_ends() {
    for n in [1, 2, KEPT - 1, KEPT, KEPT + 1, 64, 65, 128, 1000] {
        let c = many(n);
        let want = sorted(&c);
        let mut f = open(c);
        for w in &want {
            assert_eq!(here(&f), *w, "{n}: down");
            go(&mut f, 1);
        }
        assert_eq!((f.focus(), f.list().len()), (0, n), "past the last one comes the first");
        go(&mut f, -1);
        for w in want.iter().rev() {
            assert_eq!(here(&f), *w, "{n}: up");
            go(&mut f, -1);
        }
        assert_eq!(f.focus(), n - 1);
    }
}

#[test]
fn a_page_ends_at_either_end_of_the_folder() {
    let mut f = open(many(100));
    let mut at = |by| {
        go(&mut f, by);
        f.focus()
    };
    assert_eq!([at(-8), at(8), at(8)], [0, 8, 16]);
    assert_eq!((0..11).map(|_| at(8)).last(), Some(99));
    assert_eq!([at(8), at(-8)], [99, 91]);
    assert_eq!(at(isize::MIN), 91 - ROWS, "never more than a page");
}

#[test]
fn an_empty_folder_has_nowhere_to_go() {
    let mut f = open(many(0));
    go(&mut f, 1);
    go(&mut f, -8);
    assert!((f.focus(), f.list().len(), f.error()) == (0, 0, None) && !press(&mut f, key(Key::Enter), 0));
}

/// Entries come and go while the person walks down: whoever stays the whole time is met exactly once.
#[test]
fn what_changes_on_the_way_neither_hides_nor_repeats_an_entry() {
    let mut f = open(many(300));
    let stay = sorted(&many(300)).into_iter().filter(|n| !n.ends_with('5')).collect::<Vec<_>>();
    let mut met: Vec<String> = Vec::new();
    for step in 0.. {
        met.push(here(&f));
        if f.focus() + 1 == f.list().len() {
            break;
        }
        // now one of those that end in 5 goes, now a new one comes, before and behind the focus
        change(&mut f, |items| {
            if step % 2 == 0 {
                if let Some(i) = items.iter().position(|i| i.0.ends_with('5')) {
                    items.remove(i);
                }
            } else {
                items.push((format!("log-{:04}x5", step * 7 % 300), step % 3 == 0, 1));
            }
        });
        if step % 5 == 0 {
            assert!(!f.tick());
            settle(&mut f);
        }
        go(&mut f, 1);
    }
    let met: Vec<String> = met.into_iter().filter(|n| !n.ends_with('5')).collect();
    assert_eq!(met, stay);
}

/// The card's top folder is changed by somebody else.
fn change(f: &mut Files<Card>, how: impl FnOnce(&mut Vec<(String, bool, u64)>)) {
    f.port_mut(|c| how(&mut c.dirs[0].1));
}

#[test]
fn a_look_that_finds_nothing_new_changes_nothing_and_ends_at_a_key() {
    let mut f = open(many(100));
    go(&mut f, 8);
    let opened = |f: &mut Files<Card>| f.port_mut(|c| c.opened);
    let before = opened(&mut f);
    assert!(!f.tick() && f.busy() && !f.building());
    while f.busy() {
        assert!(!f.work(), "nothing to draw");
    }
    assert_eq!((opened(&mut f), f.focus()), (before + 1, 8), "looked once, not read again");
    f.tick();
    f.work();
    assert!(f.busy());
    f.press(key(Key::Down));
    assert!(!f.busy() && f.focus() == 9, "the key did not wait");
}

#[test]
fn a_change_is_seen_and_the_focus_stays_on_its_entry() {
    let mut f = open(many(100));
    go_to(&mut f, 60);
    let (at, name) = (f.focus(), here(&f));
    change(&mut f, |i| i.push(("a-first-one".into(), true, 0)));
    f.tick();
    assert!(!f.building());
    settle(&mut f);
    assert_eq!((f.focus(), here(&f), f.list().len()), (at + 1, name.clone(), 101));
    // the entry itself goes: the next one takes its place
    let next = f.list().get(at + 2).unwrap().name().to_string();
    change(&mut f, |i| i.retain(|e| e.0 != name));
    f.tick();
    settle(&mut f);
    assert_eq!((f.focus(), here(&f)), (at + 1, next));
    // a size alone counts too
    change(&mut f, |i| i.iter_mut().for_each(|e| e.2 += 1));
    f.tick();
    settle(&mut f);
    assert_eq!(
        f.list().get(at + 1).unwrap().size % 100,
        f.port_mut(|c| c.dirs[0].1.iter().find(|e| e.0 == here_name(c, at + 1)).unwrap().2) % 100
    );
}
fn here_name(c: &Card, i: usize) -> String {
    sorted(c)[i].clone()
}

#[test]
fn a_card_that_fails_half_way_says_so_and_comes_back_to_the_same_entry() {
    let mut f = open(many(100));
    go_to(&mut f, 46);
    let name = here(&f);
    f.port_mut(|c| c.fails_at = Some(PART + 3));
    f.tick();
    let mut news = 0;
    while f.busy() {
        news += usize::from(f.work());
    }
    assert_eq!((news, f.error(), f.list().len(), f.focus()), (1, Some(FilesError::Unavailable), 0, 0));
    f.tick();
    while f.busy() {
        assert!(!f.work(), "the same trouble is not news");
    }
    f.port_mut(|c| c.fails_at = None);
    f.tick();
    settle(&mut f);
    assert_eq!((f.error(), here(&f), f.focus()), (None, name, 46));
}

#[test]
fn delete_keeps_its_place_in_a_long_folder() {
    let mut f = open(many(200));
    go_to(&mut f, 115);
    let next = f.list().get(116).unwrap().name().to_string();
    f.press(Press::Delete);
    f.press(key(Key::Enter));
    settle(&mut f);
    assert_eq!((f.focus(), here(&f), f.list().len()), (115, next, 199));
}

#[test]
fn back_returns_to_the_folder_that_was_left() {
    let mut c = many(300);
    let name = sorted(&c)[70].clone();
    c.dirs.push((format!("/sd/{name}"), vec![]));
    let mut f = open(c);
    go_to(&mut f, 70);
    assert_eq!(here(&f), name);
    press(&mut f, key(Key::Enter), 70);
    assert_eq!((f.path(), f.list().len(), f.focus()), (format!("/sd/{name}").as_str(), 0, 0));
    assert!(!press(&mut f, key(Key::Back), 0));
    assert_eq!((f.focus(), here(&f)), (70, name));
}

#[test]
fn a_name_that_was_cut_is_shown_and_never_used() {
    let long = "x".repeat(120);
    let c = Card { dirs: vec![(ROOT.into(), vec![(long, false, 1)])], ..Card::default() };
    let mut f = open(c);
    f.press(key(Key::Enter));
    assert_eq!(f.notice(), "That name is too long to open.");
    f.press(Press::Delete);
    assert_eq!(f.notice(), "Delete xxxxxxxxxxxxxxx...xxxxxxx? Enter: yes. Other key: no.");
    f.press(key(Key::Enter));
    assert_eq!(f.notice(), "That name is too long to delete.");
    assert!(f.port_mut(|c| c.removed.is_empty()));
}

/// Any keys, any changes: every row on the screen is there, the focus is one of them, and no press gets lost.
#[test]
fn every_row_on_the_screen_is_kept_whatever_the_keys() {
    let mut dice = 0x2F6E_2B1Du32;
    let mut roll = |n: usize| {
        dice ^= dice << 13;
        dice ^= dice >> 17;
        dice ^= dice << 5;
        dice as usize % n
    };
    for n in [3, KEPT + 5, 400] {
        let mut s = Shown::new(many(n));
        s.code(&[]);
        for _ in 0..400 {
            let keys: Vec<u16> =
                (0..1 + roll(12)).map(|_| [DOWN, DOWN, DOWN, UP, UP, RIGHT, RIGHT, LEFT][roll(8)]).collect();
            if roll(6) == 0 {
                let i = roll(n);
                s.screen.port_mut(|c| {
                    let items = &mut c.dirs[0].1;
                    if roll(2) == 0 && items.len() > 1 {
                        items.remove(i % items.len());
                    } else {
                        items.push((format!("new-{i}-{}", items.len()), false, 0));
                    }
                });
                s.later(4_000_000);
            }
            s.code(&keys);
            let f = s.screen.files();
            let shown = s.screen.shown();
            assert!(shown.contains(&f.focus()), "{n}: {shown:?} without {}", f.focus());
            assert!(shown.clone().all(|i| f.list().get(i).is_some()), "{n}: {shown:?} of {:?}", f.list().kept());
        }
    }
}

#[test]
fn a_slow_folder_says_how_far_it_is_and_back_leaves_it() {
    let mut c = many(3);
    let name = sorted(&c)[0].clone();
    c.dirs.push((format!("/sd/{name}"), (0..5000).map(|i| (format!("photo-{i:05}.jpg"), false, 1)).collect()));
    let mut s = Shown::new(c);
    s.code(&[]);
    s.step = 20_000; // 32 entries in 20 ms
    s.screen.key(ENTER);
    let mut frames = Vec::new();
    for turn in 0..60 {
        let before = s.frames;
        assert!(!s.turn());
        if s.frames > before {
            frames.push(turn);
        }
    }
    assert_eq!(frames, [16, 31, 46], "nothing at first, then three times a second");
    s.shot("reading");
    // other keys wait for the list, Back does not
    s.screen.key(DOWN);
    s.turn();
    assert_eq!(s.screen.files().waited_for(), Some(60 * PART));
    s.code(&[BACK]);
    assert!(!s.exit && s.screen.files().path() == ROOT && s.screen.files().focus() == 0);
    // now it is waited for, with two keys that count once it is there
    s.screen.key(ENTER);
    s.code(&[DOWN, DOWN]);
    assert_eq!((s.screen.files().focus(), s.screen.files().list().len()), (2, 5000));
}

/// Right shows the rows after those on the screen, Left the rows before them; the focus keeps its row.
#[test]
fn a_page_moves_the_whole_picture() {
    let mut s = Shown::new(many(200));
    s.code(&[DOWN, DOWN]);
    assert_eq!((s.screen.shown(), s.screen.files().focus()), (0..ROWS, 2));
    let mut after = |codes: &[u16]| {
        s.code(codes);
        (s.screen.shown(), s.screen.files().focus())
    };
    assert_eq!(after(&[RIGHT]), (9..18, 11));
    assert_eq!(after(&[RIGHT, RIGHT, RIGHT]), (36..45, 38), "three at once, with a reading in between");
    assert_eq!(after(&[LEFT]), (27..36, 29));
    assert_eq!(after(&[DOWN, RIGHT]), (36..45, 39));
    assert_eq!(after(&[LEFT; 9]), (0..9, 0), "the first page is whole");
    assert_eq!(after(&[UP]), (191..200, 199));
    assert_eq!(after(&[LEFT]), (182..191, 190));
    assert_eq!(after(&[RIGHT, RIGHT]), (191..200, 199));
}

/// The list renews itself behind the old picture; a key that comes meanwhile makes it somebody's wait.
#[test]
fn a_key_during_a_renewal_shows_that_it_is_waited_for() {
    let mut s = Shown::new(many(1000));
    s.code(&[]);
    s.screen.port_mut(|c| c.dirs[0].1.push(("a-first-one".into(), true, 0)));
    s.step = 20_000;
    s.now += 60_000_000;
    while !s.screen.files().building() {
        assert!(!s.turn());
    }
    let before = s.frames;
    (0..20).for_each(|_| assert!(!s.turn()));
    assert_eq!((s.frames, s.screen.files().waited_for()), (before, None), "the old picture stays");
    s.screen.key(DOWN);
    s.turn();
    assert_eq!((s.frames, s.screen.files().waited_for()), (before + 1, Some(21 * PART)));
    s.code(&[]);
    assert_eq!((s.screen.files().focus(), s.screen.files().list().len()), (2, 1001), "on its entry, and one down");
}

#[test]
fn a_look_waits_until_the_keys_are_quiet() {
    let mut s = Shown::new(many(100));
    s.code(&[]);
    let opened = |s: &mut Shown| s.screen.port_mut(|c| c.opened);
    let before = opened(&mut s);
    for _ in 0..20 {
        s.now += 700_000;
        s.code(&[DOWN]);
    }
    let walked = opened(&mut s);
    assert!(walked <= before + 1, "{} readings for twenty rows", walked - before);
    s.later(1_100_000);
    assert_eq!(opened(&mut s), walked + 1);
}

#[test]
fn behind_another_app_the_folder_is_left_alone() {
    let mut s = Shown::new(many(100));
    s.code(&[]);
    let opened = |s: &mut Shown| s.screen.port_mut(|c| c.opened);
    let before = opened(&mut s);
    s.screen.leave();
    s.now += 60_000_000;
    assert_eq!(s.screen.turn(s.now), Turn { draw: false, exit: false, next: Next::Event });
    s.screen.port_mut(|c| c.dirs[0].1.truncate(40));
    assert_eq!(opened(&mut s), before);
    s.screen.refocus();
    assert!(s.code(&[]), "back in front: painted");
    assert_eq!((opened(&mut s), s.screen.files().list().len()), (before + 2, 40), "looked at, and read again");
}

/// What somebody left with Back does not decide where the next list begins.
#[test]
fn a_page_that_was_given_up_leaves_no_trace() {
    let mut c = many(200);
    let name = sorted(&c)[50].clone();
    c.dirs.push((format!("/sd/{name}"), many(200).dirs[0].1.clone()));
    let mut s = Shown::new(c);
    s.code(&[RIGHT; 5]);
    s.code(&[DOWN; 5]);
    let shown = s.screen.shown();
    assert_eq!((shown.clone(), s.screen.files().focus()), (45..54, 50));
    s.code(&[ENTER]);
    s.code(&[DOWN; 8]);
    // five pages at once: the folder is read again on the way, and Back comes in the middle of that
    [RIGHT; 5].iter().for_each(|k| s.screen.key(*k));
    while !s.screen.files().building() {
        s.turn();
    }
    s.code(&[BACK]);
    let f = s.screen.files();
    assert_eq!((f.path(), f.focus(), s.screen.shown()), (ROOT, 50, 42..51), "at the lowest row, as a list comes in");
}

#[test]
fn a_folder_that_takes_long_gets_a_longer_rest_before_the_next_look() {
    let wait = |n: usize| {
        let mut s = Shown::new(many(n));
        s.step = 10_000;
        s.code(&[]);
        match s.screen.turn(s.now).next {
            Next::At(us) => us - s.now,
            next => panic!("{next:?}"),
        }
    };
    assert_eq!(wait(3), 3_000_000);
    let long = wait(1000);
    assert!(long > 5_000_000 && long < 8_000_000, "{long} us");
}

/// The first page, one in the middle and the last one, in both themes, and a folder with few entries.
#[test]
fn pictures() {
    use lichen_ui::{set_mode, Mode as Theme};
    let mut c = many(200);
    for (i, e) in c.dirs[0].1.iter_mut().enumerate() {
        *e = match i {
            0..=11 => (format!("Album {:02}", i + 1), true, 0),
            12 => ("minutes-of-the-long-meeting-about-the-camp-in-august-2025-final.txt".into(), false, 48_213),
            _ => (format!("photo-{:04}.jpg", 1000 + i * 3), false, 180_000 + 7919 * i as u64),
        };
    }
    for (theme, name) in [(Theme::Dark, "dark"), (Theme::Light, "light")] {
        set_mode(theme);
        let mut s = Shown::new(Card {
            dirs: vec![c.dirs[0].clone(), ("/sd/Album 01".into(), c.dirs[0].1.clone())],
            ..Card::default()
        });
        s.code(&[ENTER]);
        s.shot(&format!("long-first-{name}"));
        s.code(&[RIGHT]);
        s.shot(&format!("long-name-{name}"));
        s.code(&[RIGHT; 9]);
        s.shot(&format!("long-middle-{name}"));
        s.code(&[LEFT; 11]);
        s.code(&[UP]);
        s.shot(&format!("long-last-{name}"));
        s.code(&[DELETE]);
        s.shot(&format!("long-delete-{name}"));
        let mut few = Shown::new(card());
        few.code(&[]);
        few.shot(&format!("few-{name}"));
    }
    set_mode(Theme::Dark);
}
