//! Home's behaviour on a scripted platform: grid, paging, focus across a refresh, launch and its failure, SD missing.
use lichen_home::apps::AppList;
use lichen_home::home::{hint, launch_failure, strip, Focus, PER_PAGE, SEP, UNSEEN_US};
use lichen_home::platform::{Child, LaunchError, Radio, Sd, Status};
use lichen_home::{Home, Platform};
use lichen_ui::{Key, Surface};

const N: u32 = 720;

struct Fake {
    apps: Vec<String>,
    status: Status,
    launched: Vec<String>,
    fail: Option<LaunchError>,
    stopped: Vec<u32>,
    stop_result: Result<(), LaunchError>,
    list_calls: usize,
    /// The list breaks off after this many apps.
    breaks_at: Option<usize>,
    child: Child,
    /// App names that hold cap::BACKGROUND, the counts they left (by pid), and processes that ended.
    background: Vec<String>,
    counts: std::collections::BTreeMap<u32, u16>,
    ended: std::collections::BTreeMap<u32, Child>,
    lock: lichen_home::platform::Cover,
    unread: u16,
    /// Apps whose files are not whole.
    broken: Vec<String>,
}

impl Fake {
    fn new(n: usize) -> Self {
        Fake {
            apps: (0..n).map(|i| format!("app{i}")).collect(),
            status: Status { sd: Sd::Ready, battery_pct: Some(80), clock: None, radio: Radio::default() },
            launched: vec![],
            fail: None,
            stopped: vec![],
            stop_result: Ok(()),
            list_calls: 0,
            breaks_at: None,
            child: Child::Running,
            background: vec![],
            counts: Default::default(),
            ended: Default::default(),
            lock: Default::default(),
            unread: 0,
            broken: vec![],
        }
    }
}

impl Platform for Fake {
    fn cover(&mut self) -> lichen_home::platform::Cover {
        self.lock
    }
    fn unread(&mut self) -> u16 {
        self.unread
    }
    fn list_apps(&mut self, out: &mut AppList) -> bool {
        self.list_calls += 1;
        out.clear();
        for a in self.apps.iter().take(self.breaks_at.unwrap_or(usize::MAX)) {
            out.push(a);
        }
        self.breaks_at.is_none()
    }
    fn status(&mut self) -> Status {
        self.status
    }
    fn launch(&mut self, name: &str) -> Result<u32, LaunchError> {
        self.launched.push(name.into());
        self.fail.map_or(Ok(40 + self.launched.len() as u32), Err)
    }
    fn poll(&mut self, pid: u32) -> Child {
        self.ended.get(&pid).copied().unwrap_or(self.child)
    }
    fn background_ok(&mut self, name: &str) -> bool {
        self.background.iter().any(|b| b == name)
    }
    fn can_start(&mut self, name: &str) -> bool {
        !self.broken.iter().any(|b| b == name)
    }
    fn notice(&mut self, pid: u32) -> u16 {
        self.counts.get(&pid).copied().unwrap_or(0)
    }
    fn stop(&mut self, pid: u32) -> Result<(), LaunchError> {
        self.stopped.push(pid);
        self.stop_result
    }
}

fn run(h: &mut Home<Fake>, buf: &mut [u16], keys: &[Key]) {
    let mut s = Surface::new(buf, N, N, N as usize).unwrap();
    h.frame(&mut s, None);
    for k in keys {
        let out = h.frame(&mut s, Some(*k));
        assert!(!out.overflow);
        // what the app loop does after a frame: a card app's start was announced, now it is carried out
        if h.launch_waits() {
            h.frame(&mut s, None);
            h.finish_launch();
        }
    }
}

fn buf() -> Vec<u16> {
    vec![0; (N * N) as usize]
}

#[test]
fn enter_launches_the_focused_app() {
    let mut h = Home::new(Fake::new(4));
    run(&mut h, &mut buf(), &[Key::Right, Key::Down, Key::Enter]);
    assert_eq!(h.platform().launched, ["app3"]);
    assert_eq!(h.notice(), "");
}

#[test]
fn a_failed_launch_says_why_and_what_next() {
    let mut f = Fake::new(2);
    f.fail = Some(LaunchError::NoMemory);
    let mut h = Home::new(f);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.notice(), "app0: not enough memory. Close an app, try again.");
    // the next success clears it
    h.platform().fail = None;
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.notice(), "");
}

#[test]
fn down_and_up_page_through_more_apps_than_fit() {
    let mut h = Home::new(Fake::new(PER_PAGE + 3));
    assert_eq!(h.pages(), 2);
    let mut b = buf();
    // two Downs reach the last row of page 0 (focus on app4), the third turns the page
    run(&mut h, &mut b, &[Key::Down, Key::Down, Key::Down]);
    assert_eq!((h.page(), h.focused()), (1, Some(PER_PAGE)));
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    assert_eq!(h.platform().launched, [format!("app{}", PER_PAGE + 1)]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Back]); // stop it
                                       // Up from the top row goes back to the bottom row of page 0, same column
    run(&mut h, &mut b, &[Key::Up]);
    assert_eq!((h.page(), h.focused()), (0, Some(PER_PAGE - 1)));
}

#[test]
fn the_last_page_row_may_be_short() {
    // 7 apps: page 1 holds one card; Down from column 1 clamps to it
    let mut h = Home::new(Fake::new(7));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Right, Key::Down, Key::Down, Key::Down]);
    assert_eq!((h.page(), h.focused()), (1, Some(6)));
}

#[test]
fn focus_survives_a_refresh_by_name() {
    let mut h = Home::new(Fake::new(8));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Down, Key::Down, Key::Down, Key::Right]); // app7 on page 1
    assert_eq!(h.focused(), Some(7));
    // an app disappears in front of it: the focus stays on app7, not on index 7
    h.platform().apps.remove(0);
    h.refresh();
    let i = h.focused().unwrap();
    assert_eq!(h.apps().get(i), Some("app7"));
}

#[test]
fn a_missing_sd_card_is_shown_not_fatal() {
    let mut f = Fake::new(3);
    f.status = Status { sd: Sd::Missing, battery_pct: None, clock: None, radio: Radio::default() };
    let mut h = Home::new(f);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.platform().launched, ["app0"]);
    let s = strip(&Status { sd: Sd::Missing, battery_pct: None, clock: None, radio: Radio::default() }, 0, 1);
    assert_eq!(s.as_str(), "No SD card: insert one to add apps");
}

#[test]
fn the_strip_names_card_battery_and_page() {
    let s = strip(&Status { sd: Sd::Ready, battery_pct: Some(82), clock: None, radio: Radio::default() }, 1, 3);
    assert_eq!(s.as_str(), format!("SD card ready {SEP} Battery 82% {SEP} Page 2 of 3"));
    let s = strip(&Status { sd: Sd::Unreadable, battery_pct: None, clock: None, radio: Radio::default() }, 0, 1);
    assert!(s.as_str().starts_with("SD card not readable"));
}

#[test]
fn a_long_name_cuts_instead_of_overflowing() {
    let l = launch_failure(&"x".repeat(32), LaunchError::NoMemory);
    assert!(l.as_str().len() <= 96);
    let mut f = Fake::new(1);
    f.apps[0] = "y".repeat(40);
    let mut h = Home::new(f);
    assert_eq!(h.apps().get(0).unwrap().len(), 32);
    run(&mut h, &mut buf(), &[Key::Enter]);
}

#[test]
fn many_apps_and_long_names_never_overflow_the_widget_table() {
    let mut f = Fake::new(40);
    f.apps.iter_mut().for_each(|a| a.push_str("-with-a-very-long-name-indeed"));
    let mut h = Home::new(f);
    assert_eq!(h.apps().len(), 32);
    assert_eq!(h.apps().over, 8, "what does not fit is counted, to be said");
    run(&mut h, &mut buf(), &[Key::Down, Key::Down, Key::Down, Key::Up]);
}

#[test]
fn duplicate_names_and_empty_names_are_dropped() {
    let mut l = AppList::new();
    assert!(l.push("Status"));
    assert!(!l.push("Status"));
    assert!(!l.push(""));
    assert_eq!(l.len(), 1);
}

#[test]
fn the_grid_draws_something() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[]);
    assert!(b.iter().any(|&p| p != b[0]));
}

/// Frames after a launch return no damage: Home does not draw over the child.
#[test]
fn a_started_app_takes_the_screen_and_the_keys() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    assert!(!h.visible());
    assert_eq!(h.child(), Some("app0"));
    let mut f = FakeFocus::default();
    h.sync_focus(&mut f);
    h.sync_focus(&mut f);
    assert_eq!(f.focused, 0, "Home keeps its focus request while the child runs");
    let mut s = Surface::new(&mut b, N, N, N as usize).unwrap();
    let out = h.frame(&mut s, Some(Key::Down));
    assert_eq!(out.damage, None);
    assert_eq!(h.focused(), Some(0)); // the key went nowhere
                                      // the focus comes back: Home repaints whole and says what still runs
    h.on_focus(true);
    let out = h.frame(&mut s, None);
    assert!(out.damage.is_some());
    assert_eq!(h.notice(), "app0 is still running.");
}

#[test]
fn back_stops_the_running_child() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!(h.platform().stopped, [41]);
    assert_eq!((h.child(), h.notice()), (None, "Stopped app0."));
    // and another app can start now
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.platform().launched.len(), 2);
}

#[test]
fn a_second_launch_waits_for_the_first_to_stop() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    // the same app again is raised, not started a second time and not refused
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.platform().launched.len(), 1);
    assert_eq!(h.notice(), "");
    assert!(h.needs_retry(), "the raise is pending");
    // another one waits for an answer
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    assert!(h.asking());
    assert_eq!(h.platform().launched.len(), 1);
}

#[test]
fn a_child_that_is_already_gone_is_forgotten_and_a_failed_stop_is_kept() {
    let mut h = Home::new(Fake::new(2));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    h.platform().stop_result = Err(LaunchError::Other);
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!((h.child(), h.notice()), (Some("app0"), "app0 did not stop. Try again."));
    h.platform().stop_result = Err(LaunchError::NotFound);
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!((h.child(), h.notice()), (None, ""));
}

#[test]
fn back_without_a_child_does_nothing() {
    let mut h = Home::new(Fake::new(2));
    run(&mut h, &mut buf(), &[Key::Back]);
    assert!(h.platform().stopped.is_empty());
}

#[test]
fn refresh_repaints_only_when_something_changed() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    let mut s = Surface::new(&mut b, N, N, N as usize).unwrap();
    h.frame(&mut s, None);
    h.refresh();
    assert_eq!(h.frame(&mut s, None).damage, None);
    h.platform().apps.push("new".into());
    h.refresh();
    assert!(h.frame(&mut s, None).damage.is_some());
    h.platform().status.battery_pct = Some(79);
    h.refresh();
    assert!(h.frame(&mut s, None).damage.is_some());
    h.refresh();
    assert_eq!(h.frame(&mut s, None).damage, None);
}

#[test]
fn the_hint_is_bullet_separated_and_names_paging_and_stop() {
    assert_eq!(hint(1, None).as_str(), format!("Arrows: move {SEP} Enter: open"));
    assert_eq!(
        hint(2, Some("x")).as_str(),
        format!("Arrows: move {SEP} Enter: open {SEP} Up and Down: more apps {SEP} Back: stop it")
    );
}

#[test]
fn the_bullet_is_drawn_as_a_dot_not_a_glyph() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[]);
    // the hint row: no '?' fallback glyph is checked here; the dot lives between "move" and "Enter"
    let y = N as usize - 150 + 3 * 30 + 6;
    let row = &b[y * N as usize..(y + 1) * N as usize];
    // the dark palette's dim (the default, #926) as raw RGB565 (16, 36, 20)
    let dim = (16u16 << 11) | (36 << 5) | 20;
    assert!(row.iter().filter(|&&p| p == dim).count() >= 6);
}

/// The focus shadow of the lowest tiles stays clear of the strip under it, on both sides of the grid.
#[test]
fn the_lowest_tiles_shadow_ends_above_the_strip() {
    let strip_top = N as usize - 150;
    for keys in [&[Key::Down, Key::Down][..], &[Key::Down, Key::Down, Key::Right]] {
        let mut h = Home::new(Fake::new(6));
        let mut b = buf();
        run(&mut h, &mut b, keys);
        let sheet = b[0];
        let bare = |y: usize| b[y * N as usize..(y + 1) * N as usize].iter().all(|&p| p == sheet);
        // one colour ends the picture above the strip: the shadow of the chosen tile
        let last = (0..strip_top).rev().find(|&y| !bare(y)).unwrap();
        let row = &b[last * N as usize..(last + 1) * N as usize];
        let shadow = row.iter().find(|&&p| p != sheet).unwrap();
        assert!(
            row.iter().all(|p| p == shadow || *p == sheet)
                && row.iter().filter(|&p| p == shadow).count() < N as usize / 2
        );
        assert!(strip_top - last > 4, "{} free rows above the strip", strip_top - last - 1);
    }
}

#[derive(Default)]
struct FakeFocus {
    focused: usize,
    fail_focus: bool,
}

impl Focus for FakeFocus {
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        self.focused += 1;
        if self.fail_focus {
            Err(lichen_sdk::Error::AGAIN)
        } else {
            Ok(true)
        }
    }
}

#[test]
fn a_child_that_ends_while_unfocused_brings_home_back() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    let mut f = FakeFocus::default();
    run(&mut h, &mut b, &[Key::Enter]);
    h.sync_focus(&mut f);
    h.poll_child();
    assert!(!h.visible()); // still running: nothing changes
    h.platform().child = Child::Exited;
    h.poll_child();
    assert!(h.visible());
    assert_eq!((h.child(), h.notice()), (None, "app0 ended."));
    h.sync_focus(&mut f);
    assert_eq!(f.focused, 1);
    h.sync_focus(&mut f); // asked once
    assert_eq!(f.focused, 1);
    let mut s = Surface::new(&mut b, N, N, N as usize).unwrap();
    assert!(h.frame(&mut s, None).damage.is_some());
}

#[test]
fn a_child_that_failed_is_named_so_and_no_longer_running() {
    let mut h = Home::new(Fake::new(2));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.platform().child = Child::Failed;
    h.on_focus(true); // the focus came back first: no "still running" for a dead child
    assert_eq!((h.child(), h.notice()), (None, "app0 stopped with an error."));
}

#[test]
fn a_failing_focus_is_retried() {
    let mut h = Home::new(Fake::new(2));
    let mut b = buf();
    let mut f = FakeFocus { fail_focus: true, ..Default::default() };
    run(&mut h, &mut b, &[Key::Enter]);
    h.sync_focus(&mut f);
    assert_eq!(h.child(), Some("app0")); // carried on
    h.platform().child = Child::Exited;
    h.poll_child();
    h.sync_focus(&mut f);
    h.sync_focus(&mut f);
    assert_eq!(f.focused, 2);
    f.fail_focus = false;
    h.sync_focus(&mut f);
    h.sync_focus(&mut f);
    assert_eq!(f.focused, 3);
}

#[test]
fn an_unknown_child_state_keeps_the_child_and_a_broken_one_says_so_once() {
    let mut h = Home::new(Fake::new(2));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.platform().child = Child::Unknown;
    h.poll_child();
    assert_eq!((h.child(), h.notice(), h.visible()), (Some("app0"), "", false));
    h.platform().child = Child::Broken;
    h.poll_child();
    assert_eq!(h.notice(), "Cannot tell whether app0 is still running.");
    assert_eq!((h.child(), h.visible()), (Some("app0"), false));
    // once: a later notice is not overwritten by another round of Broken
    h.on_focus(true);
    assert_eq!(h.notice(), "app0 is still running.");
    h.poll_child();
    assert_eq!(h.notice(), "app0 is still running.");
}

struct Shell {
    raised: Vec<u32>,
    fail_raise: usize,
}

impl Focus for Shell {
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        Ok(true)
    }
    fn raise(&mut self, pid: u32) -> Result<(), lichen_sdk::Error> {
        if self.fail_raise > 0 {
            self.fail_raise -= 1;
            return Err(lichen_sdk::Error::INVAL);
        }
        self.raised.push(pid);
        Ok(())
    }
}

#[test]
fn a_launch_asks_the_compositor_to_give_the_child_the_screen_until_it_got_through() {
    let mut h = Home::new(Fake::new(2));
    run(&mut h, &mut buf(), &[Key::Enter]);
    let mut f = Shell { raised: vec![], fail_raise: 1 };
    h.sync_focus(&mut f);
    assert!(f.raised.is_empty(), "the first request failed");
    h.sync_focus(&mut f);
    assert_eq!(f.raised, [41], "retried with the child's pid");
    h.sync_focus(&mut f);
    assert_eq!(f.raised, [41], "asked once it went through");
}

/// #841: the child has no surface the moment it is launched, so the first raise is refused; the app loop must look again
/// soon (`needs_retry`), not after its 2 s refresh.
#[test]
fn the_app_loop_looks_again_soon_while_a_hand_over_is_pending() {
    let mut h = Home::new(Fake::new(2));
    assert!(!h.needs_retry());
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert!(h.needs_retry(), "the raise is pending");
    let mut f = Shell { raised: vec![], fail_raise: 2 };
    h.sync_focus(&mut f);
    assert!(h.needs_retry(), "refused: still pending");
    h.sync_focus(&mut f);
    assert!(h.needs_retry());
    h.sync_focus(&mut f);
    assert!(!h.needs_retry(), "through");
}

#[test]
fn a_child_that_ends_before_the_raise_got_through_is_not_raised() {
    let mut h = Home::new(Fake::new(2));
    run(&mut h, &mut buf(), &[Key::Enter]);
    h.platform().child = Child::Exited;
    h.poll_child();
    let mut f = Shell { raised: vec![], fail_raise: 0 };
    h.sync_focus(&mut f);
    assert!(f.raised.is_empty());
}

/// #817: the compositor gives Home the focus only after its surface shows, so a start without the focus must still
/// draw the first frame; hiding Home until FocusGained left the panel black for ever.
#[test]
fn a_start_without_the_focus_still_shows_the_first_frame() {
    let mut h = Home::new(Fake::new(3));
    h.started(false);
    assert!(h.visible(), "not granted yet is not hidden");
    h.started(true);
    assert!(h.visible());
}

/// #958: the storage service did not answer for ten seconds, the card's apps left the grid and Enter hit another one.
#[test]
fn a_list_that_breaks_off_takes_no_app_away_and_leaves_the_focus() {
    use lichen_home::home::{RELIST_TICKS, RETRY_TICKS};
    let mut h = Home::new(Fake::new(12));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Right, Key::Down, Key::Down]);
    h.platform().breaks_at = Some(3);
    h.refresh();
    assert_eq!(h.apps().len(), 12);
    // read again soon, but not on every tick
    let calls = h.platform().list_calls;
    for _ in 0..RETRY_TICKS - 1 {
        h.tick();
    }
    assert_eq!(h.platform().list_calls, calls);
    h.tick();
    assert_eq!(h.platform().list_calls, calls + 1);
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.platform().launched, ["app5"]);
    // the whole list counts again, also when it is shorter, and then the slow rhythm is back
    h.platform().breaks_at = None;
    h.platform().apps.truncate(4);
    h.refresh();
    assert_eq!(h.apps().len(), 4);
    let calls = h.platform().list_calls;
    for _ in 0..RELIST_TICKS - 1 {
        h.tick();
    }
    assert_eq!(h.platform().list_calls, calls);
}

#[test]
fn a_first_list_that_breaks_off_is_shown_and_does_not_say_that_nothing_is_installed() {
    let frame = |breaks_at| {
        let mut p = Fake::new(3);
        p.breaks_at = breaks_at;
        let mut h = Home::new(p);
        assert_eq!(h.apps().len(), 3);
        let mut b = buf();
        run(&mut h, &mut b, &[]);
        b
    };
    let (whole, broken) = (frame(None), frame(Some(3)));
    let note = (N * (N - 90)) as usize..(N * (N - 70)) as usize;
    assert!(whole[note.clone()] != broken[note.clone()], "only a whole list says that no app is installed");
    assert!(broken[note.clone()].iter().all(|p| *p == broken[note.start]), "nothing in its place");
}

#[test]
fn card_states_are_told_apart_and_an_empty_list_explains_itself() {
    let words =
        |sd| strip(&Status { sd, battery_pct: None, clock: None, radio: Radio::default() }, 0, 1).as_str().to_string();
    assert!(words(Sd::Missing).starts_with("No SD card"));
    // the line points to the page that can prepare the card (#836)
    assert!(words(Sd::Unreadable).ends_with("Settings, Storage"));
    assert_eq!(words(Sd::Unprepared), "SD card not prepared for apps: Settings, Storage");
    assert!(words(Sd::Unavailable).starts_with("Storage is busy: wait"));
    let note = lichen_home::home::empty_note(true, 0).unwrap();
    assert!(note.contains("in Apps") && Surface::text_width(note, lichen_ui::TextSize::Body) <= 720 - 2 * 36);
    assert_eq!(lichen_home::home::empty_note(true, 1), None);
    assert_eq!(lichen_home::home::empty_note(false, 0), None, "no card: the strip says so");
}

#[test]
fn the_strip_shows_the_clock_in_the_zone_and_nothing_while_it_is_unset() {
    use lichen_home::platform::clock_face;
    // 2026-12-20 13:05:00 UTC
    let utc = 1_797_771_900_000_000u64;
    let cet = clock_face(utc, "CET-1CEST,M3.5.0,M10.5.0/3");
    assert_eq!((cet.hour, cet.minute, cet.abbr.as_str()), (14, 5, "CET"));
    let bad = clock_face(utc, "not a zone");
    assert_eq!((bad.hour, bad.minute, bad.abbr.as_str()), (13, 5, "UTC"));
    let empty = clock_face(utc, "");
    assert_eq!((empty.hour, empty.abbr.as_str()), (13, "UTC"));
    let s = |clock| {
        strip(&Status { sd: Sd::Ready, battery_pct: None, clock, radio: Radio::default() }, 0, 1).as_str().to_string()
    };
    assert_eq!(s(Some(cet)), "SD card ready \u{2022} 14:05 CET");
    assert_eq!(s(None), "SD card ready");
}

// ---- an app that holds cap::BACKGROUND stays running behind another (#880) ----

fn bg_home(n: usize) -> Home<Fake> {
    let mut f = Fake::new(n);
    f.background = vec!["app0".into()];
    Home::new(f)
}

struct Focuser {
    raised: Vec<u32>,
}
impl Focus for Focuser {
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        Ok(true)
    }
    fn raise(&mut self, pid: u32) -> Result<(), lichen_sdk::Error> {
        self.raised.push(pid);
        Ok(())
    }
}

#[test]
fn a_background_app_is_parked_when_another_is_opened_and_comes_back_when_picked_again() {
    let mut h = bg_home(3);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]); // app0 starts as pid 41
    let mut f = Focuser { raised: vec![] };
    h.sync_focus(&mut f);
    assert_eq!(f.raised, [41]);
    h.on_focus(true); // hold-Esc: Home is back, app0 still runs
    run(&mut h, &mut b, &[Key::Right, Key::Enter]); // open app1
    assert_eq!(h.platform().launched, ["app0", "app1"], "not refused");
    assert_eq!(h.child(), Some("app1"));
    assert_eq!(h.notice(), "");
    h.sync_focus(&mut f);
    assert_eq!(f.raised, [41, 42]);
    // app1 ends; Home is back and says app0 runs behind, with what it left on the strip
    h.platform().ended.insert(42, Child::Exited);
    h.platform().counts.insert(41, 3);
    h.poll_child();
    h.poll_parked();
    h.on_focus(true);
    let strip = lichen_home::home::strip_with(
        &Status { sd: Sd::Ready, battery_pct: Some(80), clock: None, radio: Radio::default() },
        0,
        1,
        Some(("app0", 3)),
    );
    assert!(strip.as_str().ends_with(&format!("{SEP} app0: 3 new")), "{}", strip.as_str());
    // picking app0 again raises the parked process, no new start
    run(&mut h, &mut b, &[Key::Left, Key::Enter]);
    assert_eq!(h.platform().launched.len(), 2);
    h.sync_focus(&mut f);
    assert_eq!((f.raised.last(), h.child()), (Some(&41), Some("app0")));
}

#[test]
fn hold_esc_parks_a_background_app_at_once_so_the_strip_shows_its_count() {
    let mut h = bg_home(3);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]); // app0 starts as pid 41
    h.platform().counts.insert(41, 2);
    h.on_focus(true); // hold-Esc: Home is back, app0 still runs behind it
    assert_eq!(h.child(), None, "no longer the child in front");
    assert_eq!(h.notice(), "app0 keeps running behind Home.");
    assert_eq!(h.parked(), Some(("app0", 2)), "the strip shows its count now");
    // the count moves with what the app tells the system, and picking it raises it, no second start
    h.platform().counts.insert(41, 5);
    h.poll_parked();
    assert_eq!(h.parked(), Some(("app0", 5)));
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!((h.platform().launched.len(), h.child()), (1, Some("app0")));
    // Back with nothing in front stops the parked app
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Back]);
    assert!(h.platform().stopped.contains(&41));
}

#[test]
fn a_child_without_the_capability_stays_the_child_after_hold_esc() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    assert_eq!(h.child(), Some("app0"));
    assert_eq!(h.notice(), "app0 is still running.");
}

#[test]
fn an_app_without_the_capability_is_never_parked() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    assert!(h.asking());
    assert_eq!(h.platform().launched, ["app0"]);
}

#[test]
fn only_one_app_is_parked_and_a_third_one_asks_about_the_one_in_front() {
    let mut f = Fake::new(3);
    f.background = vec!["app0".into(), "app1".into()];
    let mut h = Home::new(f);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]); // app0
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]); // app1 in front, app0 parked
    h.on_focus(true);
    assert_eq!(h.notice(), "Only one app waits behind Home. Running: app1");
    // app1 may stay behind too, but the one place is taken: the third asks about app1
    run(&mut h, &mut b, &[Key::Left, Key::Down]);
    assert_eq!(h.focused(), Some(2));
    run(&mut h, &mut b, &[Key::Enter]);
    assert!(h.asking());
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.platform().stopped, [42], "the one in front goes, the parked one stays");
    assert_eq!((h.child(), h.parked()), (Some("app2"), Some(("app0", 0))));
}

#[test]
fn back_stops_the_child_first_and_then_the_parked_app() {
    let mut h = bg_home(3);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!((h.platform().stopped.clone(), h.child()), (vec![42], None));
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!(h.platform().stopped, [42, 41]);
    assert_eq!(h.notice(), "Stopped app0.");
    // nothing left to stop
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!(h.platform().stopped.len(), 2);
}

#[test]
fn a_parked_app_that_ended_is_forgotten_once_and_its_count_follows_what_it_left() {
    let mut h = bg_home(3);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    h.platform().counts.insert(41, 2);
    h.poll_parked();
    h.platform().counts.insert(41, 5);
    h.poll_parked();
    h.platform().ended.insert(41, Child::Failed);
    h.poll_parked();
    assert_eq!(h.notice(), "app0 stopped with an error.");
    // gone: a new launch of it is a fresh start, and polling again says nothing more
    h.platform().ended.insert(42, Child::Exited);
    h.poll_child();
    h.on_focus(true);
    let n = h.notice().to_string();
    h.poll_parked();
    assert_eq!(h.notice(), n);
    run(&mut h, &mut b, &[Key::Left, Key::Enter]);
    assert_eq!(h.platform().launched, ["app0", "app1", "app0"]);
}

#[test]
fn the_card_slot_being_held_is_said_in_words() {
    let mut f = Fake::new(2);
    f.fail = Some(LaunchError::Busy);
    let mut h = Home::new(f);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.notice(), "Stop the other card app (Back), then open app0.");
}

/// #756: an app that was built for one place, and the app behind Home has that place.
#[test]
fn an_app_whose_place_is_taken_names_the_app_in_the_way() {
    let mut f = Fake::new(2);
    f.background = vec!["app0".into()];
    let mut h = Home::new(f);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    h.platform().fail = Some(LaunchError::PlaceTaken);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    assert_eq!(h.notice(), "Stop app0 (Back). A newer app1 runs beside it.");
    // Back does what the line says, and then there is room
    run(&mut h, &mut b, &[Key::Back]);
    assert_eq!(h.notice(), "Stopped app0.");
    // with nothing behind Home there is no name to give
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.notice(), "Stop the other card app (Back), then open app1.");
}

#[test]
fn a_tick_reads_the_strip_but_relists_the_apps_only_when_something_asks() {
    use lichen_home::home::RELIST_TICKS;
    let mut h = Home::new(Fake::new(4));
    assert_eq!(h.platform().list_calls, 1);
    // nothing changed: ten ticks never read the apps again (each read walks every app's record, about a second)
    for _ in 0..10 {
        h.tick();
    }
    assert_eq!(h.platform().list_calls, 1, "a tick without a reason does not relist");
    // the battery moving is the strip's business only
    h.platform().status.battery_pct = Some(79);
    h.tick();
    assert_eq!(h.platform().list_calls, 1);
    // the card coming or going relists at once
    h.platform().status.sd = Sd::Missing;
    h.tick();
    assert_eq!(h.platform().list_calls, 2);
    // after a long quiet it relists anyway (an install over the console)
    for _ in 0..RELIST_TICKS {
        h.tick();
    }
    assert_eq!(h.platform().list_calls, 3);
    // getting the screen back asks for a fresh list at the next tick
    h.on_focus(false);
    h.on_focus(true);
    h.tick();
    assert_eq!(h.platform().list_calls, 4);
}

#[test]
fn a_new_app_shows_up_after_the_relist_and_the_focus_stays_on_its_app() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Down]);
    assert_eq!(h.focused(), Some(2));
    h.platform().apps.insert(0, "aaa".into());
    h.on_focus(false);
    h.on_focus(true);
    h.tick();
    assert_eq!(h.apps().len(), 4);
    assert_eq!(h.focused(), Some(3), "still on app2, now one later");
}

#[test]
fn nine_downs_reach_the_fourth_page() {
    let mut h = Home::new(Fake::new(3 * PER_PAGE + 2));
    assert_eq!(h.pages(), 4);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Down; 9]);
    assert_eq!((h.page(), h.focused()), (3, Some(3 * PER_PAGE)));
}

#[test]
fn a_card_app_is_announced_before_its_slow_start_and_a_core_app_is_not() {
    let mut h = Home::new(Fake::new(3));
    let mut b = buf();
    let mut s = Surface::new(&mut b, N, N, N as usize).unwrap();
    h.frame(&mut s, None);
    // "app0" is a card app here: Enter only announces it, nothing started yet, nothing hidden
    h.frame(&mut s, Some(Key::Enter));
    assert!(h.launch_waits() && h.platform().launched.is_empty() && h.visible());
    assert!(h.notice().starts_with("Starting app0"), "{}", h.notice());
    // the announcement frame is drawn, then the start runs and takes the screen
    assert!(h.frame(&mut s, None).damage.is_some());
    h.finish_launch();
    assert_eq!(
        (h.platform().launched.clone(), h.visible(), h.launch_waits()),
        (vec!["app0".to_string()], false, false)
    );
    assert_eq!(h.notice(), "");
    // finishing with nothing announced does nothing
    h.finish_launch();
    assert_eq!(h.platform().launched.len(), 1);
}

#[test]
fn raising_a_running_card_app_is_not_announced() {
    let mut h = bg_home(3);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]); // app0 starts
    h.on_focus(true); // hold-Esc: parked
    assert_eq!(h.parked(), Some(("app0", 0)));
    let mut s = Surface::new(&mut b, N, N, N as usize).unwrap();
    h.frame(&mut s, Some(Key::Enter));
    assert!(!h.launch_waits(), "it is running: raised at once, no slow start");
    assert_eq!(h.child(), Some("app0"));
}

#[test]
fn the_cover_goes_up_with_the_lock_shows_its_progress_and_hands_the_screen_back() {
    use lichen_home::platform::Cover;
    let mut h = Home::new(Fake::new(3));
    let mut px = vec![0u16; (N * N) as usize];
    let mut draw = |h: &mut Home<Fake>| {
        let mut s = Surface::new_panel(&mut px, N, N).unwrap();
        h.frame(&mut s, None).damage
    };
    assert!(draw(&mut h).is_some() && !h.covered());
    // an app is in front when the lock comes on: Home becomes visible and draws the cover
    h.frame(&mut Surface::new_panel(&mut vec![0u16; (N * N) as usize], N, N).unwrap(), Some(Key::Enter));
    h.finish_launch(); // a card app's slow start is announced first, then done
    assert!(!h.visible(), "the child has the screen");
    h.platform().lock = Cover { locked: true, progress: 0, saver: false };
    h.poll_cover();
    assert!(h.covered() && h.visible());
    assert!(draw(&mut h).is_some(), "the cover paints");
    h.platform().lock = Cover { locked: true, progress: 60, saver: false };
    h.poll_cover();
    assert!(draw(&mut h).is_some(), "the bar moved");
    h.poll_cover();
    assert!(draw(&mut h).is_none(), "nothing changed, nothing repainted");
    // the lock opens: the cover goes and the app that was in front is raised again
    h.platform().lock = Cover::default();
    h.poll_cover();
    assert!(!h.covered() && !h.visible());
    let mut raised = Raise(Vec::new());
    h.sync_focus(&mut raised);
    assert_eq!(raised.0.len(), 1, "the child's surface is raised again");
}

struct Raise(Vec<u32>);
impl Focus for Raise {
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        Ok(true)
    }
    fn raise(&mut self, pid: u32) -> Result<(), lichen_sdk::Error> {
        self.0.push(pid);
        Ok(())
    }
}

#[test]
fn the_strip_says_what_the_radios_do_and_leaves_out_what_it_was_not_told() {
    use lichen_home::platform::{LoraBar, WifiBar};
    let s = |wifi, lora| {
        let st = Status { sd: Sd::Ready, battery_pct: None, clock: None, radio: Radio { wifi, lora } };
        strip(&st, 0, 1).as_str().to_string()
    };
    let dot = SEP;
    assert_eq!(s(None, None), "SD card ready", "no answer: nothing claimed");
    assert_eq!(s(Some(WifiBar::Off), Some(LoraBar::Off)), format!("SD card ready {dot} Wi-Fi off {dot} LoRa off"));
    assert_eq!(
        s(Some(WifiBar::Connected(-61)), Some(LoraBar::On)),
        format!("SD card ready {dot} Wi-Fi -61 dBm {dot} LoRa on")
    );
    assert_eq!(s(Some(WifiBar::Searching), None), format!("SD card ready {dot} Wi-Fi searching"));
    assert_eq!(
        s(Some(WifiBar::Connecting), Some(LoraBar::Fault)),
        format!("SD card ready {dot} Wi-Fi connecting {dot} LoRa fault")
    );
    assert_eq!(
        s(Some(WifiBar::Off), Some(LoraBar::Airplane)),
        format!("SD card ready {dot} Airplane mode"),
        "airplane mode says so once"
    );
}

#[test]
fn the_strip_is_cut_down_to_the_screen_never_through_the_page_marker() {
    use lichen_home::home::strip_fit;
    use lichen_home::platform::{ClockFace, LoraBar, WifiBar};
    let clock = lichen_home::platform::clock_face(1_797_771_900_000_000, "CET-1CEST,M3.5.0,M10.5.0/3");
    let full = |sd| Status {
        sd,
        battery_pct: Some(80),
        clock: Some(clock),
        radio: Radio { wifi: Some(WifiBar::Connected(-61)), lora: Some(LoraBar::On) },
    };
    let _: Option<ClockFace> = Some(clock);
    let width = |l: &lichen_home::home::Line| {
        l.as_str()
            .split(SEP)
            .enumerate()
            .map(|(i, p)| Surface::text_width(p.trim(), lichen_ui::TextSize::Body) + if i > 0 { 2 * 12 + 8 } else { 0 })
            .sum::<i32>()
    };
    const AVAIL: i32 = 720 - 2 * 36;
    // plenty of room: everything shows, the page marker last
    let few = Status { battery_pct: None, clock: None, ..full(Sd::Ready) };
    let l = strip_fit(&few, 1, 3, None, AVAIL);
    let ok =
        l.as_str().ends_with("Page 2 of 3") && l.as_str().contains("LoRa on") && l.as_str().contains("Wi-Fi -61 dBm");
    assert!(ok, "{} px: {:?}", width(&l), l.as_str());
    assert_eq!(l.as_str(), strip(&few, 1, 3).as_str(), "nothing is dropped while it fits");
    // every card state, with a long running-behind name: it fits, ends with the marker, and keeps what matters most
    for sd in [Sd::Ready, Sd::Missing, Sd::Unreadable, Sd::Unprepared, Sd::Unavailable] {
        let l = strip_fit(&full(sd), 11, 12, Some(("a-long-app-name", 12)), AVAIL);
        assert!(width(&l) <= AVAIL, "{sd:?}: {} px, {:?}", width(&l), l.as_str());
        assert!(l.as_str().ends_with("Page 12 of 12"), "{:?}", l.as_str());
        assert!(l.as_str().contains("a-long-app-name: 12 new"), "{:?}", l.as_str());
    }
    // the low-priority parts go first: LoRa, then Wi-Fi
    let l = strip_fit(&full(Sd::Unreadable), 0, 2, None, AVAIL);
    assert!(!l.as_str().contains("LoRa") && l.as_str().ends_with("Page 1 of 2"), "{:?}", l.as_str());
}

const SAVER: lichen_home::platform::Cover = lichen_home::platform::Cover { locked: false, progress: 0, saver: true };

fn draw_clock(h: &mut Home<Fake>, px: &mut [u16]) -> Option<lichen_ui::Rect> {
    h.frame(&mut Surface::new_panel(px, N, N).unwrap(), None).damage
}

/// Home with card app `app0` in front of it.
fn with_child_in_front(background: bool) -> Home<Fake> {
    let mut f = Fake::new(3);
    if background {
        f.background = vec!["app0".into()];
    }
    let mut h = Home::new(f);
    run(&mut h, &mut buf(), &[Key::Enter]);
    h.sync_focus(&mut Raise(Vec::new()));
    assert!(!h.visible());
    h
}

fn raised_after(h: &mut Home<Fake>) -> Vec<u32> {
    let mut r = Raise(Vec::new());
    h.sync_focus(&mut r);
    r.0
}

#[test]
fn the_screensaver_covers_an_app_and_gives_it_the_screen_back_without_parking_it() {
    let mut h = with_child_in_front(true);
    h.platform().lock = SAVER;
    // the kernel's raise reaches Home as the focus, before the next poll
    h.on_focus(true);
    assert!(h.covered() && h.visible());
    assert_eq!(h.parked(), None, "raised for the clock: the app is not put behind");
    assert_eq!(h.notice(), "");
    h.platform().lock = Default::default();
    h.poll_cover();
    assert!(!h.covered() && !h.visible());
    assert_eq!(raised_after(&mut h), [41]);
    assert_eq!(h.child(), Some("app0"));
}

#[test]
fn a_focus_that_arrives_after_the_screensaver_already_ended_parks_nothing() {
    let mut h = with_child_in_front(true);
    h.platform().lock = SAVER;
    h.poll_cover();
    // the key ends the clock before the raise reaches Home as the focus
    h.platform().lock = Default::default();
    h.on_focus(true);
    assert_eq!((h.parked(), h.child()), (None, Some("app0")));
    assert!(!h.visible());
    assert_eq!(raised_after(&mut h), [41]);
}

#[test]
fn a_screensaver_over_home_leaves_home_in_front() {
    // nothing runs
    let mut h = Home::new(Fake::new(3));
    h.platform().lock = SAVER;
    h.poll_cover();
    h.platform().lock = Default::default();
    h.poll_cover();
    assert!(h.visible() && raised_after(&mut h).is_empty());
    // an app still runs but the person went back to Home: the clock does not bring the app forward
    let mut h = with_child_in_front(false);
    h.on_focus(true);
    h.platform().lock = SAVER;
    h.poll_cover();
    h.platform().lock = Default::default();
    h.poll_cover();
    assert!(h.visible() && raised_after(&mut h).is_empty());
}

#[test]
fn the_lock_goes_over_the_clock_and_the_app_still_comes_back_after_both() {
    use lichen_home::platform::Cover;
    let mut h = with_child_in_front(false);
    h.platform().lock = SAVER;
    h.poll_cover();
    let mut px = buf();
    assert!(draw_clock(&mut h, &mut px).is_some());
    h.platform().lock = Cover { locked: true, progress: 0, saver: false };
    h.poll_cover();
    assert!(draw_clock(&mut h, &mut px).is_some(), "the lock cover replaces the clock");
    h.platform().lock = Default::default();
    h.poll_cover();
    assert_eq!(raised_after(&mut h), [41]);
}

#[test]
fn an_app_that_ends_under_the_screensaver_is_not_raised() {
    let mut h = with_child_in_front(false);
    h.platform().lock = SAVER;
    h.poll_cover();
    h.platform().child = Child::Exited;
    h.poll_child();
    h.platform().lock = Default::default();
    h.poll_cover();
    assert!(h.visible() && raised_after(&mut h).is_empty());
    assert_eq!(h.notice(), "app0 ended.");
}

#[test]
fn the_clock_repaints_only_on_a_change_and_shows_no_time_while_unset() {
    use lichen_home::platform::clock_face;
    let utc = 1_797_771_900_000_000;
    let mut h = Home::new(Fake::new(3));
    h.platform().lock = SAVER;
    h.poll_cover();
    let mut px = buf();
    let whole = draw_clock(&mut h, &mut px).unwrap();
    assert_eq!((whole.w, whole.h), (N as i32, N as i32));
    let unset = px.clone();
    assert!(draw_clock(&mut h, &mut px).is_none(), "nothing changed, nothing repainted");

    h.platform().status.clock = Some(clock_face(utc, "UTC0"));
    h.tick();
    assert!(draw_clock(&mut h, &mut px).is_some());
    assert_ne!(px, unset, "the time replaces the words");
    let shown = px.clone();
    h.platform().status.clock = Some(clock_face(utc + 1_000_000, "UTC0"));
    h.tick();
    assert!(draw_clock(&mut h, &mut px).is_none(), "the same minute");
    h.platform().status.clock = Some(clock_face(utc + 60_000_000, "UTC0"));
    h.tick();
    assert!(draw_clock(&mut h, &mut px).is_some(), "the next minute");
    assert_ne!(px, shown);

    let without = px.clone();
    h.platform().unread = 3;
    h.tick();
    assert!(draw_clock(&mut h, &mut px).is_some());
    assert_ne!(px, without, "the count is on the screen");
}

#[test]
fn the_clock_names_the_date() {
    use lichen_home::platform::clock_face;
    let t = clock_face(1_797_771_900_000_000, "CET-1CEST,M3.5.0,M10.5.0/3");
    let line = lichen_home::clock::date(&t);
    assert_eq!(line.as_str(), "20 DEC 2026");
}

/// A notice is one line of the screen and is clipped there, so what to do must not be at a cut end (#880).
#[test]
fn every_launch_notice_fits_its_line_for_a_name_like_meshcores() {
    use lichen_home::home::launch_failure;
    const AVAIL: i32 = 720 - 2 * 36;
    let fits = |text: &str| {
        let w = Surface::text_width(text, lichen_ui::TextSize::Body);
        assert!(w <= AVAIL, "{w} px: {text:?}");
    };
    use LaunchError::{Busy, Denied, NoMemory, NotFound, Other};
    for why in [NoMemory, NotFound, Denied, Busy, Other] {
        fits(launch_failure("meshcore", why).as_str());
    }
    fits(lichen_home::home::place_taken("lora-air", "meshcore").as_str());
    // the longest name there is: the action still shows, only the name is cut
    let long = "a".repeat(lichen_home::apps::NAME_MAX);
    let busy = launch_failure(&long, Busy);
    fits(busy.as_str().split(&long).next().unwrap());
    let mut f = Fake::new(2);
    f.background = vec!["app0".into(), "app1".into()];
    let mut h = Home::new(f);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    h.on_focus(true);
    let (why, name) = h.notice().split_once("app1").expect("names the app");
    assert_eq!(name, "", "the name comes last");
    fits(why);
    fits(&format!("{why}meshcore"));
    fits("meshcore has no screen. It keeps running behind Home.");
}

/// #964: Home stepped back for `app0`, which shows nothing; the wait runs from the first look after the launch.
fn waiting_for_app0(background: bool) -> Home<Fake> {
    let mut h = with_child_in_front(background);
    h.poll_unseen(1_000_000);
    h
}

const LATE: u64 = 1_000_000 + UNSEEN_US;

#[test]
fn an_app_that_shows_nothing_gives_the_keys_back_and_home_says_so() {
    let mut h = waiting_for_app0(false);
    h.poll_unseen(LATE - 1);
    assert!(!h.visible(), "it still has time");
    h.poll_unseen(LATE);
    assert!(h.visible());
    assert_eq!((h.child(), h.notice()), (Some("app0"), "app0 has no screen. Press Back to stop it."));
    let mut px = buf();
    assert!(draw_clock(&mut h, &mut px).is_some(), "the words get on the screen");
    // the keys work while it runs, and Back stops it as the words say
    run(&mut h, &mut px, &[Key::Right]);
    assert_eq!(h.focused(), Some(1));
    h.poll_unseen(LATE * 2);
    assert_eq!(h.notice(), "app0 has no screen. Press Back to stop it.", "said once, not again each look");
    run(&mut h, &mut px, &[Key::Back]);
    assert_eq!((h.platform().stopped.clone(), h.child()), (vec![41], None));
}

#[test]
fn a_background_app_without_a_screen_is_parked_and_another_app_opens() {
    let mut h = waiting_for_app0(true);
    h.poll_unseen(LATE);
    assert_eq!((h.child(), h.parked()), (None, Some(("app0", 0))));
    assert_eq!(h.notice(), "app0 has no screen. It keeps running behind Home.");
    run(&mut h, &mut buf(), &[Key::Right, Key::Enter]);
    assert_eq!((h.platform().launched.len(), h.child()), (2, Some("app1")));
    assert_eq!(h.parked(), Some(("app0", 0)));
}

#[test]
fn a_second_app_without_a_screen_stays_the_child_beside_the_parked_one() {
    let mut f = Fake::new(3);
    f.background = vec!["app0".into(), "app1".into()];
    let mut h = Home::new(f);
    let mut b = buf();
    run(&mut h, &mut b, &[Key::Enter]);
    h.on_focus(false);
    h.on_focus(true);
    run(&mut h, &mut b, &[Key::Right, Key::Enter]);
    h.poll_unseen(0);
    h.poll_unseen(UNSEEN_US);
    assert_eq!((h.child(), h.parked()), (Some("app1"), Some(("app0", 0))));
    assert_eq!(h.notice(), "app1 has no screen. Press Back to stop it.");
}

#[test]
fn an_app_that_shows_itself_late_still_gets_the_screen() {
    for background in [false, true] {
        let mut h = waiting_for_app0(background);
        h.poll_unseen(LATE);
        assert!(h.visible());
        // its first present takes the focus, which the compositor kept for it
        h.on_focus(false);
        assert!(!h.visible());
        assert_eq!((h.child(), h.parked()), (Some("app0"), None), "in front, not behind");
        h.poll_unseen(LATE * 3);
        assert!(!h.visible(), "it has shown itself: no more waiting");
        // and as the app in front it gets the screen back after a cover
        h.platform().lock = SAVER;
        h.on_focus(true);
        h.platform().lock = Default::default();
        h.poll_cover();
        assert_eq!(raised_after(&mut h), [41]);
    }
}

#[test]
fn an_app_that_shows_itself_in_time_is_left_alone() {
    let mut h = waiting_for_app0(false);
    h.on_focus(false);
    h.poll_unseen(LATE * 3);
    assert!(!h.visible());
    assert_eq!(h.notice(), "");
}

#[test]
fn a_held_esc_brings_home_back_when_it_never_lost_the_focus() {
    let mut px = buf();
    for background in [false, true] {
        let mut h = waiting_for_app0(background);
        let mut s = Surface::new(&mut px, N, N, N as usize).unwrap();
        // any other key is not taken
        assert_eq!(h.frame(&mut s, Some(Key::Enter)).damage, None);
        // Esc reaches Home, which has the focus, and no focus event ever comes
        assert!(h.frame(&mut s, Some(Key::Back)).damage.is_some());
        assert!(h.visible());
        assert!(h.platform().stopped.is_empty(), "this press does not stop the app");
        assert_eq!((h.child().is_some(), h.parked().is_some()), (!background, background));
        h.frame(&mut s, Some(Key::Right));
        assert_eq!(h.focused(), Some(1));
    }
}

/// The Esc was typed before the app took the focus and is read together with that change: it is not Home's any more.
#[test]
fn an_esc_read_after_the_app_took_the_focus_leaves_the_app_in_front() {
    let mut h = waiting_for_app0(false);
    h.on_focus(false);
    let mut px = buf();
    let mut s = Surface::new(&mut px, N, N, N as usize).unwrap();
    h.frame(&mut s, Some(Key::Back));
    assert!(!h.visible());
}

#[test]
fn a_screenless_app_that_ended_first_is_said_to_have_ended() {
    let mut h = waiting_for_app0(false);
    h.platform().child = Child::Exited;
    h.poll_unseen(LATE);
    assert!(h.visible());
    assert_eq!((h.child(), h.notice()), (None, "app0 ended."));
}

#[test]
fn a_cover_during_the_start_waits_with_the_raise_and_the_time() {
    // the lock came on while the launch blocked: the raise must not put the app over the cover
    let mut h = Home::new(Fake::new(3));
    run(&mut h, &mut buf(), &[Key::Enter]);
    h.platform().lock = SAVER;
    assert!(raised_after(&mut h).is_empty());
    assert!(h.covered() && h.visible());
    h.poll_unseen(LATE);
    assert_eq!(h.notice(), "", "nobody waits for the app under a cover");
    // the cover goes: now the app is raised, with its whole time
    h.platform().lock = Default::default();
    h.poll_cover();
    assert_eq!(raised_after(&mut h), [41]);
    h.poll_unseen(LATE * 2);
    h.poll_unseen(LATE * 2 + UNSEEN_US - 1);
    assert!(!h.visible());
    h.poll_unseen(LATE * 2 + UNSEEN_US);
    assert_eq!(h.notice(), "app0 has no screen. Press Back to stop it.");
}

/// The shell's side of #956: what Notices left to open, and what was raised.
#[derive(Default)]
struct Chosen {
    open: Option<&'static str>,
    asked: usize,
    raised: Vec<u32>,
}
impl Focus for Chosen {
    // the input service says "granted" while its FocusGained may still wait in the queue
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        Ok(true)
    }
    fn raise(&mut self, pid: u32) -> Result<(), lichen_sdk::Error> {
        self.raised.push(pid);
        Ok(())
    }
    fn take_open(&mut self) -> Option<lichen_home::apps::AppName> {
        self.asked += 1;
        self.open.take().map(lichen_home::apps::AppName::new)
    }
}

/// `app0` parked (pid 41) and Notices (pid 42) in front of Home, with the keys.
fn in_notices() -> Home<Fake> {
    let mut f = Fake::new(1);
    f.apps.push("Notices".into());
    f.background = vec!["app0".into()];
    let mut h = Home::new(f);
    h.started(true);
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    h.sync_focus(&mut Chosen::default());
    h.on_focus(false);
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Right, Key::Enter]);
    h.sync_focus(&mut Chosen::default());
    h.on_focus(false);
    assert_eq!((h.child(), h.parked()), (Some("Notices"), Some(("app0", 0))));
    h
}

fn end_notices(h: &mut Home<Fake>) {
    h.platform().ended.insert(42, Child::Exited);
}

#[test]
fn a_parked_app_chosen_in_notices_is_raised_only_when_the_focus_is_back() {
    let mut h = in_notices();
    let mut f = Chosen { open: Some("app0"), ..Default::default() };
    end_notices(&mut h);
    h.poll_child();
    h.sync_focus(&mut f);
    h.sync_focus(&mut f);
    assert_eq!((f.asked, f.raised.len()), (0, 0), "granted, but FocusGained was not read yet");
    h.on_focus(true);
    h.sync_focus(&mut f);
    assert_eq!((f.asked, f.raised.as_slice()), (1, &[41][..]));
    assert_eq!((h.child(), h.parked(), h.visible()), (Some("app0"), None, false), "in front, not parked again");
    assert_eq!(h.platform().launched.len(), 2, "raised, not started again");
    h.on_focus(false);
    h.sync_focus(&mut f);
    assert_eq!((f.asked, h.child()), (1, Some("app0")));
}

#[test]
fn the_focus_may_come_back_before_the_end_is_seen() {
    let mut h = in_notices();
    let mut f = Chosen { open: Some("app0"), ..Default::default() };
    h.on_focus(true); // still "running" for the process manager
    h.sync_focus(&mut f);
    assert_eq!(f.asked, 0, "only after Notices ended");
    end_notices(&mut h);
    h.poll_child();
    h.sync_focus(&mut f);
    assert_eq!((f.raised.as_slice(), h.child()), (&[41][..], Some("app0")));
}

/// Home was busy: Notices came, was used and ended before Home read one focus event of it.
#[test]
fn a_whole_visit_to_notices_that_home_slept_through_still_waits_for_the_events() {
    let mut f = Fake::new(1);
    f.apps.push("Notices".into());
    let mut h = Home::new(f);
    h.started(true);
    run(&mut h, &mut buf(), &[Key::Right, Key::Enter]);
    let mut f = Chosen { open: Some("app0"), ..Default::default() };
    h.platform().child = Child::Exited;
    h.poll_child();
    h.sync_focus(&mut f);
    assert_eq!(f.asked, 0);
    h.on_focus(false);
    h.on_focus(true);
    h.sync_focus(&mut f);
    assert!(h.launch_waits());
}

#[test]
fn an_app_that_does_not_run_is_announced_and_then_started_by_name() {
    let mut h = in_notices();
    let mut f = Chosen { open: Some("gone"), ..Default::default() };
    end_notices(&mut h);
    h.on_focus(true);
    h.sync_focus(&mut f);
    // not in the grid, and no key was pressed: the app loop sees that a start waits
    assert!(h.launch_waits() && h.visible());
    assert_eq!(h.notice(), "Starting gone: a card app takes a few seconds.");
    h.platform().fail = Some(LaunchError::NotFound);
    h.finish_launch();
    assert_eq!(h.platform().launched.last().unwrap(), "gone");
    assert_eq!(h.notice(), "gone did not start: it is gone. Check the SD card.");
    assert_eq!((h.visible(), h.parked()), (true, Some(("app0", 0))));
}

/// A second Enter right after the one in Notices is read together with the focus, and the grid still has Notices selected:
/// the app loop syncs before it hands keys over and drops them when a choice was taken up.
#[test]
fn a_choice_that_is_taken_up_says_so_before_the_keys_reach_the_grid() {
    for (name, started) in [("app0", 2), ("other", 3)] {
        let mut h = in_notices();
        let mut f = Chosen { open: Some(name), ..Default::default() };
        end_notices(&mut h);
        h.on_focus(true);
        assert_eq!(h.apps().get(h.focused().unwrap()), Some("Notices"), "what Enter would open");
        assert!(h.sync_focus(&mut f), "the keys read with the focus are dropped");
        h.finish_launch();
        assert_eq!(h.child(), Some(name));
        assert_eq!(h.platform().launched.len(), started);
        // the next ones are taken as ever, also while Home waits for an app that shows nothing (#964)
        assert!(!h.sync_focus(&mut f));
        let mut px = buf();
        run(&mut h, &mut px, &[Key::Back]);
        assert!(h.visible());
    }
    // nothing chosen, or a cover: keys are not dropped
    for (open, cover) in [(None, Default::default()), (Some("app0"), SAVER)] {
        let mut h = in_notices();
        end_notices(&mut h);
        h.on_focus(true);
        h.platform().lock = cover;
        assert!(!h.sync_focus(&mut Chosen { open, ..Default::default() }));
    }
}

#[test]
fn nothing_is_opened_over_a_cover_and_the_choice_is_dropped() {
    for cover in [SAVER, lichen_home::platform::Cover { locked: true, ..Default::default() }] {
        let mut h = in_notices();
        let mut f = Chosen { open: Some("app0"), ..Default::default() };
        end_notices(&mut h);
        h.on_focus(true);
        h.platform().lock = cover;
        h.sync_focus(&mut f);
        assert!(h.covered() && f.raised.is_empty() && f.open.is_none());
        h.platform().lock = Default::default();
        h.poll_cover();
        h.sync_focus(&mut f);
        assert!(h.visible() && f.raised.is_empty());
    }
}

#[test]
fn home_asks_only_after_notices_and_stays_when_nothing_was_chosen() {
    let mut h = in_notices();
    let mut f = Chosen::default();
    end_notices(&mut h);
    h.on_focus(true);
    h.sync_focus(&mut f);
    assert_eq!((f.asked, h.visible(), h.notice()), (1, true, "Notices ended."));
    // another app that ends
    let mut h = with_child_in_front(false);
    h.on_focus(false);
    h.platform().child = Child::Exited;
    h.on_focus(true);
    let mut f = Chosen { open: Some("app1"), ..Default::default() };
    h.sync_focus(&mut f);
    assert_eq!(f.asked, 0);
}

/// #964's watch holds for an app Home opens because of a notice as well, raised or started.
#[test]
fn an_app_chosen_in_notices_that_shows_nothing_gives_the_keys_back() {
    for (name, said) in [
        ("app0", "app0 has no screen. It keeps running behind Home."),
        ("other", "other has no screen. Press Back to stop it."),
    ] {
        let mut h = in_notices();
        let mut f = Chosen { open: Some(name), ..Default::default() };
        end_notices(&mut h);
        h.on_focus(true);
        h.sync_focus(&mut f);
        h.finish_launch();
        h.sync_focus(&mut f);
        assert!(!h.visible() && f.raised.len() == 1);
        h.poll_unseen(1_000_000);
        h.poll_unseen(LATE);
        assert_eq!((h.visible(), h.notice()), (true, said));
    }
}

// ---- another app over one that has to end for it (#880) ----

/// `app0` (pid 41) runs in front of Home, which has the keys back, and `app1` was chosen.
fn asked(background: bool) -> Home<Fake> {
    let mut h = with_child_in_front(background);
    h.on_focus(false);
    h.on_focus(true);
    run(&mut h, &mut buf(), &[Key::Right, Key::Enter]);
    h
}

#[test]
fn another_app_asks_first_and_esc_changes_nothing() {
    let mut h = asked(false);
    let notice = h.notice().to_string();
    assert!(h.asking() && h.visible());
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Right, Key::Down, Key::Back]);
    assert!(!h.asking());
    assert_eq!((h.child(), h.notice(), h.focused()), (Some("app0"), notice.as_str(), Some(1)));
    assert!(h.platform().stopped.is_empty());
    assert_eq!(h.platform().launched, ["app0"]);
}

#[test]
fn enter_stops_the_app_in_front_and_opens_the_chosen_one() {
    let mut h = asked(false);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.platform().stopped, [41]);
    assert_eq!(h.platform().launched, ["app0", "app1"]);
    assert_eq!((h.child(), h.asking(), h.visible(), h.stopped()), (Some("app1"), false, false, None));
    assert_eq!(raised_after(&mut h), [42]);
}

#[test]
fn the_question_is_a_page_of_its_own_drawn_once() {
    let mut h = asked(false);
    let mut px = buf();
    let mut s = Surface::new(&mut px, N, N, N as usize).unwrap();
    assert!(h.frame(&mut s, None).damage.is_none(), "already on the surface");
    let mut h = asked(false);
    h.on_focus(false);
    assert!(!h.asking(), "a question nobody sees is not answered");
}

#[test]
fn a_core_app_asks_like_a_card_app() {
    let mut f = Fake::new(1);
    f.apps.push("Settings".into());
    let mut h = Home::new(f);
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Right, Key::Enter]);
    assert!(h.asking());
    run(&mut h, &mut px, &[Key::Enter]);
    assert_eq!(h.platform().stopped, [41]);
    assert_eq!(h.child(), Some("Settings"));
    // and the other way round: a card app over the core app
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Left, Key::Enter]);
    assert!(h.asking());
}

#[test]
fn a_stop_that_fails_keeps_the_app_and_says_so() {
    let mut h = asked(false);
    h.platform().stop_result = Err(LaunchError::Other);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!((h.child(), h.asking(), h.notice()), (Some("app0"), false, "app0 did not stop. Try again."));
    assert_eq!(h.platform().launched, ["app0"]);
}

#[test]
fn a_start_that_fails_after_the_stop_says_both() {
    let mut h = asked(false);
    h.platform().fail = Some(LaunchError::NoMemory);
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    assert_eq!((h.child(), h.stopped(), h.visible()), (None, Some("app0"), true));
    assert_eq!(h.notice(), "app1: not enough memory. Close an app, try again.");
    run(&mut h, &mut px, &[Key::Right]);
    assert_eq!(h.stopped(), None, "said until a key is pressed");
}

#[test]
fn what_cannot_start_costs_no_app_its_life() {
    let mut h = with_child_in_front(false);
    h.on_focus(false);
    h.on_focus(true);
    h.platform().broken = vec!["app1".into()];
    run(&mut h, &mut buf(), &[Key::Right, Key::Enter]);
    assert!(!h.asking());
    assert_eq!((h.child(), h.notice()), (Some("app0"), "app1 did not start: it is gone. Check the SD card."));
    assert!(h.platform().stopped.is_empty());
}

#[test]
fn an_app_that_ends_while_asked_about_is_not_stopped_and_the_chosen_one_opens() {
    for gone_by_the_answer in [false, true] {
        let mut h = asked(false);
        let mut px = buf();
        if gone_by_the_answer {
            h.platform().stop_result = Err(LaunchError::NotFound);
            run(&mut h, &mut px, &[Key::Enter]);
        } else {
            h.platform().ended.insert(41, Child::Exited);
            h.poll_child();
            assert!(!h.asking() && h.launch_waits());
            h.finish_launch();
            assert!(h.platform().stopped.is_empty());
        }
        assert_eq!((h.child(), h.stopped()), (Some("app1"), None));
    }
}

#[derive(Default)]
struct Taken {
    raised: Vec<u32>,
    focus_asked: usize,
}
impl Focus for Taken {
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error> {
        self.focus_asked += 1;
        Ok(true)
    }
    fn raise(&mut self, pid: u32) -> Result<(), lichen_sdk::Error> {
        self.raised.push(pid);
        Ok(())
    }
}

#[test]
fn a_core_app_opened_because_the_asked_one_ended_keeps_the_keys() {
    let mut f = Fake::new(1);
    f.apps.push("Settings".into());
    let mut h = Home::new(f);
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Right, Key::Enter]);
    h.platform().ended.insert(41, Child::Exited);
    h.poll_child();
    let mut f = Taken::default();
    h.sync_focus(&mut f);
    assert_eq!((f.raised.as_slice(), f.focus_asked), (&[42][..], 0), "Home does not take the keys back");
}

#[test]
fn a_cover_drops_the_question_and_nothing_opens() {
    for cover in [SAVER, lichen_home::platform::Cover { locked: true, ..Default::default() }] {
        let mut h = asked(false);
        h.platform().lock = cover;
        h.poll_cover();
        assert!(!h.asking());
        h.platform().lock = Default::default();
        h.poll_cover();
        run(&mut h, &mut buf(), &[]);
        assert_eq!((h.child(), h.asking()), (Some("app0"), false));
        assert_eq!(h.platform().launched, ["app0"]);
        assert!(h.platform().stopped.is_empty());
    }
}

/// `app0` parked (pid 41) and `app1` (pid 42) in front, Home with the keys and the focus on `app0`.
fn parked_and_front(front_waits: bool) -> Home<Fake> {
    let mut h = bg_home(3);
    if front_waits {
        h.platform().background.push("app1".into());
    }
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Right, Key::Enter]);
    h.on_focus(true);
    run(&mut h, &mut px, &[Key::Left]);
    h
}

#[test]
fn the_parked_app_swaps_places_with_one_that_can_wait() {
    let mut h = parked_and_front(true);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert!(!h.asking());
    assert_eq!((h.child(), h.parked()), (Some("app0"), Some(("app1", 0))));
    assert_eq!(h.platform().launched.len(), 2);
    assert!(h.platform().stopped.is_empty());
    assert_eq!(raised_after(&mut h), [41]);
}

#[test]
fn the_parked_app_over_one_that_cannot_wait_asks_and_then_comes_forward() {
    let mut h = parked_and_front(false);
    // nothing about its files matters: it runs already
    h.platform().broken = vec!["app0".into()];
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Enter]);
    assert!(h.asking());
    run(&mut h, &mut px, &[Key::Enter]);
    assert_eq!(h.platform().stopped, [42]);
    assert_eq!((h.child(), h.parked(), h.stopped()), (Some("app0"), None, None));
    assert_eq!(h.platform().launched.len(), 2, "raised, not started again");
}

#[test]
fn the_parked_app_ending_while_asked_frees_its_place() {
    let mut h = parked_and_front(true);
    let mut px = buf();
    run(&mut h, &mut px, &[Key::Right, Key::Down]);
    run(&mut h, &mut px, &[Key::Enter]);
    assert!(h.asking(), "a third app");
    h.platform().ended.insert(41, Child::Exited);
    h.poll_parked();
    assert!(!h.asking() && h.launch_waits());
    h.finish_launch();
    assert_eq!((h.child(), h.parked()), (Some("app2"), Some(("app1", 0))));
    assert!(h.platform().stopped.is_empty());
}

/// #956: a notice of the parked app, read while another app that can wait was in front: no question.
#[test]
fn a_notice_of_the_parked_app_brings_it_forward_without_a_question() {
    let mut h = in_notices();
    let mut f = Chosen { open: Some("app0"), ..Default::default() };
    end_notices(&mut h);
    h.on_focus(true);
    h.sync_focus(&mut f);
    assert!(!h.asking());
    assert_eq!((h.child(), f.raised.as_slice()), (Some("app0"), &[41][..]));
}
