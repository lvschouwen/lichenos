//! Home's behaviour on a scripted platform: grid, paging, focus across a refresh, launch and its failure, SD missing.
use lichen_home::apps::AppList;
use lichen_home::home::{hint, launch_failure, strip, Focus, PER_PAGE, SEP};
use lichen_home::platform::{Child, LaunchError, Sd, Status};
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
    child: Child,
}

impl Fake {
    fn new(n: usize) -> Self {
        Fake {
            apps: (0..n).map(|i| format!("app{i}")).collect(),
            status: Status { sd: Sd::Ready, battery_pct: Some(80), clock: None },
            launched: vec![],
            fail: None,
            stopped: vec![],
            stop_result: Ok(()),
            list_calls: 0,
            child: Child::Running,
        }
    }
}

impl Platform for Fake {
    fn list_apps(&mut self, out: &mut AppList) {
        self.list_calls += 1;
        out.clear();
        for a in &self.apps {
            out.push(a);
        }
    }
    fn status(&mut self) -> Status {
        self.status
    }
    fn launch(&mut self, name: &str) -> Result<u32, LaunchError> {
        self.launched.push(name.into());
        self.fail.map_or(Ok(40 + self.launched.len() as u32), Err)
    }
    fn poll(&mut self, _: u32) -> Child {
        self.child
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
    assert_eq!(h.notice(), "app0 did not start: not enough memory. Close an app and try again.");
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
    f.status = Status { sd: Sd::Missing, battery_pct: None, clock: None };
    let mut h = Home::new(f);
    run(&mut h, &mut buf(), &[Key::Enter]);
    assert_eq!(h.platform().launched, ["app0"]);
    let s = strip(&Status { sd: Sd::Missing, battery_pct: None, clock: None }, 0, 1);
    assert_eq!(s.as_str(), "No SD card: insert one to add apps");
}

#[test]
fn the_strip_names_card_battery_and_page() {
    let s = strip(&Status { sd: Sd::Ready, battery_pct: Some(82), clock: None }, 1, 3);
    assert_eq!(s.as_str(), format!("SD card ready {SEP} Battery 82% {SEP} Page 2 of 3"));
    let s = strip(&Status { sd: Sd::Unreadable, battery_pct: None, clock: None }, 0, 1);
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
    assert!(h.apps().full);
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
    run(&mut h, &mut b, &[Key::Enter]);
    assert_eq!(h.platform().launched.len(), 1);
    assert_eq!(h.notice(), "app0 is still running. Press Back to stop it first.");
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

#[test]
fn card_states_are_told_apart_and_an_empty_list_explains_itself() {
    let words = |sd| strip(&Status { sd, battery_pct: None, clock: None }, 0, 1).as_str().to_string();
    assert!(words(Sd::Missing).starts_with("No SD card"));
    assert!(words(Sd::Unreadable).contains("blank, damaged or from another device"));
    assert!(words(Sd::Unavailable).starts_with("Storage is not answering"));
    assert!(lichen_home::home::empty_note(true, 0).unwrap().contains("in Apps"));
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
    let s = |clock| strip(&Status { sd: Sd::Ready, battery_pct: None, clock }, 0, 1).as_str().to_string();
    assert_eq!(s(Some(cet)), "SD card ready \u{2022} 14:05 CET");
    assert_eq!(s(None), "SD card ready");
}
