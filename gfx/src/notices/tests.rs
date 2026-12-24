//! The keeper of the notices against a scripted kernel (#953).
use super::*;
use lichen_abi::manifest::{cap, effective_caps, Origin};
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

struct Kernel {
    now: u64,
    clear: bool,
    down: bool,
    /// Only the settings do not answer.
    mute: bool,
    /// Pid 10 is another app now.
    reused: bool,
    settings: Vec<(&'static str, &'static str)>,
    /// What it was told about unread notices, in order.
    unread: Vec<bool>,
    /// How often it was asked anything about the screen or a name.
    asked: usize,
    /// Pid 98 has started.
    started: bool,
    /// The tones it was asked for.
    sounds: Vec<Level>,
}

impl Desk for Kernel {
    fn alert_state(&mut self, pid: u32, unread: bool) -> Result<(bool, Name), isize> {
        self.asked += 1;
        if self.down {
            return Err(err::ENODEV);
        }
        if self.unread.last() != Some(&unread) {
            self.unread.push(unread);
        }
        if pid == 98 && !self.started {
            return Err(err::EAGAIN);
        }
        let name = match pid {
            10 if self.reused => "poster",
            10 => "meshcore",
            11 => "poster",
            12 | 98 => "clock",
            _ => "",
        };
        Ok((self.clear, Name::clean(name)))
    }
    fn setting_is(&mut self, key: &str, value: &str) -> Result<bool, isize> {
        if self.down || self.mute {
            return Err(err::ETIMEDOUT);
        }
        Ok(self.settings.contains(&(key, value)))
    }
    fn sound(&mut self, level: Level) {
        self.sounds.push(level);
    }
    fn now_us(&self) -> u64 {
        self.now
    }
}

const BG: u32 = effective_caps(cap::BACKGROUND, Origin::Sd);
const LIST: u32 = effective_caps(cap::NOTICES, Origin::System);

fn keeper() -> Notices<Kernel> {
    Notices::new(Kernel {
        now: 1_000_000,
        clear: true,
        down: false,
        mute: false,
        reused: false,
        settings: vec![],
        unread: vec![],
        asked: 0,
        started: false,
        sounds: vec![],
    })
}

fn post(n: &mut Notices<Kernel>, pid: u32, title: &str, text: &str) -> Result<(), isize> {
    post_as(n, pid, title, text, 0)
}

fn post_as(n: &mut Notices<Kernel>, pid: u32, title: &str, text: &str, tag: u32) -> Result<(), isize> {
    n.call(pid, BG, Request::Post { title, text, tag, level: Level::NORMAL }).map(|r| assert_eq!(r, Reply::Posted))
}

fn post_level(n: &mut Notices<Kernel>, level: Level) {
    n.desk.now += WINDOW_US;
    assert_eq!(n.call(10, BG, Request::Post { title: "Ada", text: "tea?", tag: 0, level }), Ok(Reply::Posted));
}

fn take_back(n: &mut Notices<Kernel>, pid: u32, tag: u32) {
    assert_eq!(n.call(pid, BG, Request::TakeBack { tag }), Ok(Reply::TakenBack));
}

/// Post as often as asked, waiting out the rate limit.
fn post_many(n: &mut Notices<Kernel>, pid: u32, count: usize) {
    for i in 0..count {
        n.desk.now += WINDOW_US;
        post(n, pid, &format!("{pid}/{i}"), "").unwrap();
    }
}

/// `(app, title, new)` of all, newest first, as the Notices app walks them.
fn all(n: &mut Notices<Kernel>) -> Vec<(String, String, bool)> {
    let (mut out, mut before) = (vec![], 0);
    while let Ok(Reply::Item(i)) = n.call(2, LIST, Request::Read { before, seen: true }) {
        assert!(before == 0 || i.id < before);
        before = i.id;
        out.push((i.app.to_string(), i.title.to_string(), i.new));
    }
    out
}

fn titles(n: &mut Notices<Kernel>) -> Vec<String> {
    all(n).into_iter().map(|x| x.1).collect()
}

#[test]
fn a_notice_carries_the_kernels_name_and_comes_back_newest_first_with_its_age() {
    let mut n = keeper();
    post(&mut n, 10, "Town square", "Ada: tea").unwrap();
    n.desk.now += 61_000_000;
    // a sender that calls itself something else is still named by the kernel
    post(&mut n, 11, "meshcore", "I am MeshCore").unwrap();
    let Reply::Item(i) = n.call(2, LIST, Request::Read { before: 0, seen: true }).unwrap() else { panic!() };
    assert_eq!((i.app, i.title, i.text, i.age_s, i.new), ("poster", "meshcore", "I am MeshCore", 0, true));
    let first = i.id;
    let Reply::Item(i) = n.call(2, LIST, Request::Read { before: first, seen: true }).unwrap() else { panic!() };
    assert_eq!((i.app, i.title, i.text, i.age_s), ("meshcore", "Town square", "Ada: tea", 61));
    let last = i.id;
    assert_eq!(n.call(2, LIST, Request::Read { before: last, seen: true }), Err(err::ENOENT));
}

#[test]
fn only_a_background_app_posts_and_only_the_list_reads_and_removes() {
    let mut n = keeper();
    let sd_all = effective_caps(u32::MAX, Origin::Sd);
    let post_x = || Request::Post { title: "x", text: "", tag: 0, level: Level::NORMAL };
    for caps in [0, LIST, effective_caps(cap::SHELL, Origin::System)] {
        assert_eq!(n.call(10, caps, post_x()), Err(err::EPERM), "{caps:#x}");
        assert_eq!(n.call(10, caps, Request::TakeBack { tag: 0 }), Err(err::EPERM), "{caps:#x}");
    }
    post(&mut n, 10, "mine", "").unwrap();
    // not even the sender's own, whatever an app from the card asks for
    for caps in [0, BG, sd_all] {
        assert_eq!(n.call(10, caps, Request::Read { before: 0, seen: true }), Err(err::EPERM));
        assert_eq!(n.call(10, caps, Request::Remove { id: 0 }), Err(err::EPERM));
    }
    assert_eq!(titles(&mut n), ["mine"]);
    // one that is still starting is to try again
    assert_eq!(post(&mut n, 98, "early", ""), Err(err::EAGAIN));
    // a process the kernel cannot name leaves nothing
    assert_eq!(post(&mut n, 99, "who?", ""), Err(err::EPERM));
    assert_eq!(titles(&mut n), ["mine"]);
}

#[test]
fn a_silent_kernel_costs_the_name_and_the_banner_but_not_the_notice() {
    let mut n = keeper();
    n.desk.down = true;
    post(&mut n, 10, "kept", "").unwrap();
    n.desk.down = false;
    n.poll();
    assert!(n.banner().is_none());
    assert_eq!(all(&mut n), [("Unknown app".to_string(), "kept".to_string(), true)]);
    // not knowing whether the owner hides the text is no reason to show it
    n.desk.mute = true;
    post(&mut n, 10, "secret", "").unwrap();
    n.poll();
    assert!(n.banner().is_none());
    assert_eq!(titles(&mut n)[0], "secret");
}

#[test]
fn a_name_is_taken_when_it_is_posted() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    // the pid is somebody else's by the time the list is read
    n.desk.reused = true;
    assert_eq!(all(&mut n)[0].0, "meshcore");
}

#[test]
fn any_posts_reads_and_removals_keep_the_book_bounded() {
    let mut r = crate::words::tests::Noise(0xA076_1D64_78BD_642F);
    let mut n = keeper();
    for _ in 0..20_000 {
        n.desk.now += r.next(4_000_000) as u64;
        (n.desk.clear, n.desk.down) = (r.next(4) > 0, r.next(8) == 0);
        let (title, text) = (r.text(64), r.text(160));
        let tag = r.next(3) as u32;
        let req = match r.next(9) {
            8 => Request::TakeBack { tag },
            0 => Request::Remove { id: r.next(40) as u32 },
            1 | 2 => Request::Read { before: r.next(1 << 14) as u32, seen: r.next(2) == 0 },
            _ => Request::Post { title: &title, text: &text, tag, level: Level(r.next(3) as u8) },
        };
        let _ = n.call(10 + r.next(6) as u32, BG | LIST, req);
        n.poll();
        assert!(all_unseen(&mut n) <= KEEP);
        assert!(n.desk.clear && !n.desk.down || n.banner().is_none());
    }
}

/// How many are kept, looking without marking.
fn all_unseen(n: &mut Notices<Kernel>) -> usize {
    let (mut count, mut before) = (0, 0);
    while let Ok(Reply::Item(i)) = n.call(2, LIST, Request::Read { before, seen: false }) {
        (count, before) = (count + 1, i.id);
    }
    count
}

#[test]
fn hostile_text_is_harmless_and_an_empty_title_is_refused() {
    let mut n = keeper();
    post(&mut n, 10, "a\u{202E}b\nc", &"x".repeat(notice::TEXT_WIRE)).unwrap();
    let Reply::Item(i) = n.call(2, LIST, Request::Read { before: 0, seen: true }).unwrap() else { panic!() };
    assert_eq!((i.title, i.text.len()), ("ab c", TEXT_MAX));
    assert!(i.text.ends_with("x..."));
    assert_eq!(post(&mut n, 10, "\u{200B}\n", "text"), Err(err::EINVAL));
}

#[test]
fn a_process_posts_a_few_in_a_window_and_others_are_not_held_back() {
    let mut n = keeper();
    for _ in 0..BUDGET {
        post(&mut n, 10, "ok", "").unwrap();
    }
    for _ in 0..1000 {
        assert_eq!(post(&mut n, 10, "flood", ""), Err(err::EAGAIN));
    }
    post(&mut n, 11, "other", "").unwrap();
    n.desk.now += WINDOW_US;
    post(&mut n, 10, "later", "").unwrap();
    assert_eq!(all(&mut n).len(), BUDGET as usize + 2);
}

#[test]
fn a_full_book_gives_up_the_oldest_of_the_app_that_has_the_most() {
    let mut n = keeper();
    post_many(&mut n, 11, 2);
    post_many(&mut n, 10, 3 * KEEP);
    let t = titles(&mut n);
    assert_eq!(t.len(), KEEP);
    assert_eq!(t[KEEP - 2..], ["11/1", "11/0"], "the flood pushed out only itself");
    assert_eq!(t[0], format!("10/{}", 3 * KEEP - 1), "the newest is kept");
    // the newcomer gets its share of a book another app filled
    post_many(&mut n, 12, KEEP);
    let apps = all(&mut n);
    let of = |a: &str| apps.iter().filter(|x| x.0 == a).count();
    assert_eq!((of("poster"), of("meshcore"), of("clock")), (2, 4, 4));
}

#[test]
fn one_is_removed_or_all_and_reading_clears_new() {
    let mut n = keeper();
    post_many(&mut n, 10, 3);
    assert!(all(&mut n).iter().all(|x| x.2));
    assert!(all(&mut n).iter().all(|x| !x.2), "read once is read");
    let Reply::Item(i) = n.call(2, LIST, Request::Read { before: 0, seen: true }).unwrap() else { panic!() };
    let id = i.id;
    assert_eq!(n.call(2, LIST, Request::Remove { id }), Ok(Reply::Removed));
    assert_eq!(n.call(2, LIST, Request::Remove { id }), Err(err::ENOENT));
    assert_eq!(titles(&mut n), ["10/1", "10/0"]);
    n.call(2, LIST, Request::Remove { id: 0 }).unwrap();
    assert!(titles(&mut n).is_empty());
    assert_eq!(n.call(2, LIST, Request::Remove { id: 0 }), Ok(Reply::Removed), "clearing nothing is done");
    post_many(&mut n, 10, 1);
    let Reply::Item(i) = n.call(2, LIST, Request::Read { before: 0, seen: true }).unwrap() else { panic!() };
    assert!(i.id > id, "an id is never used again");
}

#[test]
fn the_kernel_hears_about_unread_once_per_change_and_again_when_it_was_deaf() {
    let mut n = keeper();
    n.poll();
    assert_eq!(n.desk.unread, [false], "a new life of the service takes back what the last one said");
    post(&mut n, 10, "a", "").unwrap();
    assert_eq!(n.desk.unread, [false, true]);
    n.desk.down = true;
    all(&mut n);
    assert_eq!(n.desk.unread, [false, true]);
    n.desk.down = false;
    n.poll();
    assert_eq!(n.desk.unread, [false, true, false]);
    // removing the last unread one ends it too
    post(&mut n, 10, "b", "").unwrap();
    n.call(2, LIST, Request::Remove { id: 0 }).unwrap();
    assert_eq!(n.desk.unread, [false, true, false, true, false]);
}

#[test]
fn the_newest_is_the_banner_for_a_few_seconds() {
    let mut n = keeper();
    assert!(n.banner().is_none());
    post(&mut n, 10, "one", "1").unwrap();
    n.desk.now += BANNER_US - 1;
    n.poll();
    assert_eq!(n.banner().unwrap().title.as_str(), "one");
    post(&mut n, 10, "two", "2").unwrap();
    n.desk.now += BANNER_US - 1;
    n.poll();
    let b = n.banner().unwrap();
    assert_eq!((b.app.as_str(), b.title.as_str(), b.text.as_str()), ("meshcore", "two", "2"));
    n.desk.now += 1;
    n.poll();
    assert!(n.banner().is_none());
    assert_eq!(titles(&mut n), ["two", "one"], "both are in the list");
}

#[test]
fn nothing_shows_while_the_screen_is_covered_and_a_silent_kernel_counts_as_covered() {
    let mut n = keeper();
    n.desk.clear = false;
    post(&mut n, 10, "locked", "").unwrap();
    assert!(n.banner().is_none(), "posted under the cover");
    n.desk.clear = true;
    n.poll();
    assert!(n.banner().is_some(), "the cover went within its time");
    n.desk.clear = false;
    n.poll();
    assert!(n.banner().is_none(), "a cover came up");
    (n.desk.clear, n.desk.down) = (true, true);
    n.poll();
    assert!(n.banner().is_none());
}

#[test]
fn a_banner_goes_when_its_notice_is_read_or_removed() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    all(&mut n);
    assert!(n.banner().is_none(), "the list shows it now");
    post(&mut n, 10, "b", "").unwrap();
    n.call(2, LIST, Request::Remove { id: 0 }).unwrap();
    assert!(n.banner().is_none());
}

#[test]
fn the_owner_turns_the_banner_or_its_text_off_and_the_list_keeps_everything() {
    let mut n = keeper();
    n.desk.settings = vec![(KEY_TEXT, "0"), (crate::SETTING_KEY, "light")];
    post(&mut n, 10, "Ada", "a secret").unwrap();
    let b = n.banner().unwrap();
    assert_eq!((b.app.as_str(), b.title.as_str(), b.text.as_str()), ("meshcore", "", ""));
    assert!(b.light);
    n.desk.settings = vec![(KEY_ALERTS, "0")];
    n.desk.now += BANNER_US;
    n.poll();
    post(&mut n, 10, "Bob", "").unwrap();
    assert!(n.banner().is_none());
    assert_eq!(titles(&mut n), ["Bob", "Ada"]);
}

#[test]
fn a_notice_sounds_when_it_is_taken_even_where_its_banner_cannot_show() {
    let mut n = keeper();
    // the screen is dark, locked or a game's: the tone is the only sign
    n.desk.clear = false;
    post_level(&mut n, Level::NORMAL);
    assert_eq!((n.banner(), &n.desk.sounds[..]), (None, &[Level::NORMAL][..]));
    n.desk.clear = true;
    n.poll();
    assert!(n.banner().is_some());
    assert_eq!(n.desk.sounds.len(), 1, "not again with the banner");
    post_level(&mut n, Level(9));
    assert_eq!(n.desk.sounds.len(), 2, "a level from later is a normal one");
    // refused posts make no sound
    n.desk.sounds.clear();
    assert_eq!(post(&mut n, 10, "", "x"), Err(err::EINVAL));
    assert_eq!(post(&mut n, 99, "x", ""), Err(err::EPERM), "nobody's");
    assert_eq!(post(&mut n, 98, "x", ""), Err(err::EAGAIN), "it only starts");
    assert_eq!(n.desk.sounds, []);
}

#[test]
fn a_quiet_notice_and_the_owners_switches_keep_it_silent() {
    let mut n = keeper();
    post_level(&mut n, Level::QUIET);
    assert!(n.banner().is_some(), "quiet is only about the sound");
    n.desk.settings = vec![(KEY_SOUND, "0")];
    post_level(&mut n, Level::NORMAL);
    assert!(n.banner().is_some());
    n.desk.settings = vec![(KEY_ALERTS, "0")];
    post_level(&mut n, Level::NORMAL);
    assert!(n.banner().is_none());
    // what the switches say is not known: silent
    n.desk.settings = vec![];
    n.desk.mute = true;
    post_level(&mut n, Level::NORMAL);
    (n.desk.mute, n.desk.down) = (false, true);
    post_level(&mut n, Level::NORMAL);
    assert_eq!(n.desk.sounds, []);
    n.desk.down = false;
    n.desk.settings = vec![(KEY_SOUND, "1"), (KEY_TEXT, "0")];
    post_level(&mut n, Level::NORMAL);
    assert_eq!(n.desk.sounds, [Level::NORMAL]);
}

#[test]
fn a_look_without_the_person_marks_nothing_read() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    for _ in 0..2 {
        let Reply::Item(i) = n.call(2, LIST, Request::Read { before: 0, seen: false }).unwrap() else { panic!() };
        assert!(i.new);
    }
    assert!(n.banner().is_some());
    assert_eq!(n.desk.unread.last(), Some(&true), "the LED goes on waiting");
}

#[test]
fn an_app_takes_back_its_own_by_tag_or_all_and_never_anothers() {
    let mut n = keeper();
    // pid 11 uses the same tag and, once the name is taken over, the same name
    n.desk.reused = true;
    for (pid, title, tag) in [(10, "a1", 1), (10, "a2", 2), (11, "b1", 1), (10, "a1b", 1), (10, "a0", 0)] {
        post_as(&mut n, pid, title, "", tag).unwrap();
    }
    take_back(&mut n, 10, 1);
    assert_eq!(titles(&mut n), ["a0", "b1", "a2"]);
    take_back(&mut n, 10, 7);
    take_back(&mut n, 12, 0);
    assert_eq!(titles(&mut n), ["a0", "b1", "a2"], "no such tag, and an app that posted nothing");
    take_back(&mut n, 10, 0);
    assert_eq!(titles(&mut n), ["b1"]);
    take_back(&mut n, 10, 0);
    assert_eq!(titles(&mut n), ["b1"], "again is fine");
}

#[test]
fn the_count_the_led_and_the_banner_follow_a_take_back_in_the_same_step() {
    let mut n = keeper();
    post_as(&mut n, 10, "one", "", 1).unwrap();
    post_as(&mut n, 10, "two", "", 2).unwrap();
    // the older one goes: the banner is the other one's, and one is still unread
    take_back(&mut n, 10, 1);
    assert_eq!(n.banner().unwrap().title.as_str(), "two");
    assert_eq!(n.desk.unread.last(), Some(&true));
    take_back(&mut n, 10, 2);
    assert!(n.banner().is_none());
    assert_eq!(n.desk.unread.last(), Some(&false));
    assert_eq!(all_unseen(&mut n), 0);
    // told while the kernel was deaf: said again at the next look
    post_as(&mut n, 10, "three", "", 3).unwrap();
    n.desk.down = true;
    take_back(&mut n, 10, 3);
    n.desk.down = false;
    n.poll();
    assert_eq!(n.desk.unread.last(), Some(&false));
}

#[test]
fn a_flood_of_take_backs_asks_the_kernel_nothing_and_costs_no_posts() {
    let mut n = keeper();
    post(&mut n, 11, "other", "").unwrap();
    // also while the kernel is deaf, when every question would hold up the screen for its whole wait
    n.desk.down = true;
    n.poll();
    let asked = n.desk.asked;
    for i in 0..10_000 {
        take_back(&mut n, 10, i % 3);
    }
    assert_eq!(n.desk.asked, asked);
    n.desk.down = false;
    for _ in 0..BUDGET {
        post(&mut n, 10, "ok", "").unwrap();
    }
    take_back(&mut n, 10, 0);
    assert_eq!(post(&mut n, 10, "more", ""), Err(err::EAGAIN), "taking back gives no new posts either");
    assert_eq!(titles(&mut n), ["other"]);
}

#[test]
fn posts_that_came_too_early_do_not_use_up_the_window() {
    let mut n = keeper();
    for _ in 0..BUDGET {
        assert_eq!(post(&mut n, 98, "early", ""), Err(err::EAGAIN));
    }
    n.desk.started = true;
    for _ in 0..BUDGET {
        post(&mut n, 98, "now", "").unwrap();
    }
    assert_eq!(post(&mut n, 98, "flood", ""), Err(err::EAGAIN), "the limit itself holds");
    assert_eq!(all(&mut n).len(), BUDGET as usize);
}

const HOME: u32 = effective_caps(cap::SHELL, Origin::System);

/// What the shell is told to open.
fn to_open(n: &mut Notices<Kernel>) -> Result<String, isize> {
    n.take_open(HOME).map(|a| a.as_str().to_string())
}

#[test]
fn the_sender_of_a_chosen_notice_is_told_to_the_shell_once() {
    let mut n = keeper();
    post(&mut n, 11, "meshcore", "open me").unwrap();
    post(&mut n, 10, "newer", "").unwrap();
    assert_eq!(to_open(&mut n), Err(err::ENOENT), "nothing was chosen");
    // the name is the kernel's from the post, also when that app is long gone, never the title
    assert_eq!(n.call(2, LIST, Request::Open { id: 1 }), Ok(Reply::Opening));
    assert_eq!(to_open(&mut n).as_deref(), Ok("poster"));
    assert_eq!(to_open(&mut n), Err(err::ENOENT), "one reading");
    // the last choice counts
    n.call(2, LIST, Request::Open { id: 1 }).unwrap();
    n.call(2, LIST, Request::Open { id: 2 }).unwrap();
    assert_eq!(to_open(&mut n).as_deref(), Ok("meshcore"));
}

#[test]
fn opening_marks_that_one_read_and_takes_its_banner() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    post(&mut n, 10, "b", "").unwrap();
    assert!(n.banner().is_some());
    n.call(2, LIST, Request::Open { id: 2 }).unwrap();
    assert!(n.banner().is_none());
    assert_eq!(n.desk.unread.last(), Some(&true), "the other one is still news");
    n.call(2, LIST, Request::Open { id: 1 }).unwrap();
    assert_eq!(n.desk.unread.last(), Some(&false));
}

#[test]
fn what_to_open_is_forgotten_after_a_few_seconds() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    n.call(2, LIST, Request::Open { id: 1 }).unwrap();
    n.desk.now += OPEN_US - 1;
    assert_eq!(to_open(&mut n).as_deref(), Ok("meshcore"));
    n.call(2, LIST, Request::Open { id: 1 }).unwrap();
    n.desk.now += OPEN_US;
    assert_eq!(to_open(&mut n), Err(err::ENOENT));
}

#[test]
fn a_notice_that_is_gone_or_from_nobody_known_opens_nothing() {
    let mut n = keeper();
    // 0 is what a free place holds
    for id in [0, 1] {
        assert_eq!(n.call(2, LIST, Request::Open { id }), Err(err::ENOENT));
    }
    n.desk.down = true;
    post(&mut n, 10, "a", "").unwrap();
    n.desk.down = false;
    assert_eq!(n.call(2, LIST, Request::Open { id: 1 }), Err(err::ENOENT), "Unknown app is no app");
    assert_eq!(to_open(&mut n), Err(err::ENOENT));
}

#[test]
fn only_the_list_chooses_and_only_the_shell_hears_it() {
    let mut n = keeper();
    post(&mut n, 10, "a", "").unwrap();
    let sd_all = effective_caps(u32::MAX, Origin::Sd);
    for caps in [0, BG, sd_all, HOME] {
        assert_eq!(n.call(10, caps, Request::Open { id: 1 }), Err(err::EPERM), "{caps:#x}");
    }
    n.call(2, LIST, Request::Open { id: 1 }).unwrap();
    for caps in [0, BG, sd_all, LIST] {
        assert_eq!(n.take_open(caps), Err(err::EPERM), "{caps:#x}");
    }
    assert_eq!(to_open(&mut n).as_deref(), Ok("meshcore"), "a refused look takes nothing away");
}
