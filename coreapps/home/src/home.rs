//! The Home screen (#635): a poster-wall grid of the installed apps, a status strip and one pinned hint line
//! (docs/ui-standard.md R1 heading, R5 status lines that end, R6 hint and focus by key, R11 empty states).
use crate::apps::{AppList, AppName, NAME_MAX};
use crate::ask;
use crate::clock;
use crate::platform::{Child, LaunchError, LoraBar, Platform, Radio, Sd, Status, WifiBar, NOTICES};
use core::fmt::Write;
use lichen_ui::{Grid, Hue, Key, Mask, Output, Rect, Sprite, State, Surface, TextSize, Ui, NONE};

pub const COLS: usize = 2;
pub const ROWS: usize = 3;
pub const PER_PAGE: usize = COLS * ROWS;
const MARGIN: i32 = 36;
const GAP: i32 = 12;
const LINE: usize = 96;
/// Between the parts of the strip and the hint (ui-standard R6). The 10x20 font is ASCII only, so the drawer
/// splits on it and paints a small dot between the parts instead.
pub const SEP: char = '\u{2022}';
const DOT: u32 = 8;
const DOT_GAP: i32 = 12;
/// The dot's pixels (the dim ink, raw RGB565) and a round 1-bit mask.
const DOT_PIX: [u16; 64] = [(11 << 11) | (22 << 5) | 13; 64];
const DOT_MASK: [u8; 8] = [0x3C, 0x7E, 0xFF, 0xFF, 0xFF, 0xFF, 0x7E, 0x3C];

/// A fixed text line that cuts instead of failing (no allocation, and a long name must not break the screen).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Line {
    buf: [u8; LINE],
    len: usize,
}

impl Line {
    pub const fn new() -> Self {
        Line { buf: [0; LINE], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = LINE - self.len;
        let s = lichen_sdk::system::clip(s, room);
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

/// The status strip: what is true now, in plain words.
pub fn strip(status: &Status, page: usize, pages: usize) -> Line {
    strip_with(status, page, pages, None)
}

/// The radios on the strip (#863): the Wi-Fi station and LoRa in a few words each; airplane mode says so once. A radio
/// the service did not report is left out rather than guessed.
fn radio_parts(l: &mut Line, status: &Status, level: u8) {
    if status.radio.lora == Some(LoraBar::Airplane) {
        if level < 2 {
            let _ = write!(l, " {SEP} Airplane mode");
        }
        return;
    }
    let _ = match status.radio.wifi.filter(|_| level < 2) {
        Some(WifiBar::Off) => write!(l, " {SEP} Wi-Fi off"),
        Some(WifiBar::Searching) => write!(l, " {SEP} Wi-Fi searching"),
        Some(WifiBar::Connecting) => write!(l, " {SEP} Wi-Fi connecting"),
        Some(WifiBar::Connected(rssi)) => write!(l, " {SEP} Wi-Fi {rssi} dBm"),
        None => Ok(()),
    };
    let _ = match status.radio.lora.filter(|_| level < 1) {
        Some(LoraBar::Off) => write!(l, " {SEP} LoRa off"),
        Some(LoraBar::On) => write!(l, " {SEP} LoRa on"),
        Some(LoraBar::Fault) => write!(l, " {SEP} LoRa fault"),
        Some(LoraBar::Airplane) | None => Ok(()),
    };
}

/// The strip with the app running behind (#880): its name and, when it left a count, how many things wait.
pub fn strip_with(status: &Status, page: usize, pages: usize, parked: Option<(&str, u16)>) -> Line {
    build(status, page, pages, parked, 0)
}

/// The strip of `level` shortening: 1 drops LoRa, 2 the Wi-Fi state, 3 the clock, 4 the battery, 5 shortens the card's
/// sentence. The page marker and the app running behind stay.
fn build(status: &Status, page: usize, pages: usize, parked: Option<(&str, u16)>, level: u8) -> Line {
    let mut l = Line::new();
    let short = level >= 5;
    let _ = match (status.sd, short) {
        (Sd::Ready, _) => l.write_str("SD card ready"),
        (Sd::Missing, false) => l.write_str("No SD card: insert one to add apps"),
        (Sd::Missing, true) => l.write_str("No SD card"),
        (Sd::Unreadable, false) => l.write_str("SD card not readable: Settings, Storage"),
        (Sd::Unreadable, true) => l.write_str("SD card not readable"),
        (Sd::Unprepared, false) => l.write_str("SD card not prepared for apps: Settings, Storage"),
        (Sd::Unprepared, true) => l.write_str("SD card not prepared"),
        // also while a card is formatted, longer than a call waits: a restart then would cut the format
        (Sd::Unavailable, false) => l.write_str("Storage is busy: wait, restart if it stays"),
        (Sd::Unavailable, true) => l.write_str("Storage is busy: wait"),
    };
    if let (Some(p), true) = (status.battery_pct, level < 4) {
        let _ = write!(l, " {SEP} Battery {p}%");
    }
    if let (Some(c), true) = (status.clock, level < 3) {
        let _ = write!(l, " {SEP} {:02}:{:02} {}", c.hour, c.minute, c.abbr.as_str());
    }
    radio_parts(&mut l, status, level);
    match parked {
        Some((name, 0)) => {
            let _ = write!(l, " {SEP} {name} runs behind");
        }
        Some((name, n)) => {
            let _ = write!(l, " {SEP} {name}: {n} new");
        }
        None => {}
    }
    if pages > 1 {
        let _ = write!(l, " {SEP} Page {} of {}", page + 1, pages);
    }
    l
}

/// The pixels the strip takes when `parts` draws it: each part's text and a dot with its gaps between parts.
fn strip_width(text: &str) -> i32 {
    text.split(SEP)
        .enumerate()
        .map(|(i, p)| {
            Surface::text_width(p.trim_matches(' '), TextSize::Body) + if i > 0 { 2 * DOT_GAP + DOT as i32 } else { 0 }
        })
        .sum()
}

/// The strip that fits `max_w` pixels: the most it can say, the least important part dropped first (LoRa, Wi-Fi, clock,
/// battery, then the card's sentence cut short), so the page marker is never cut off (docs/ui-standard.md).
pub fn strip_fit(status: &Status, page: usize, pages: usize, parked: Option<(&str, u16)>, max_w: i32) -> Line {
    let mut l = build(status, page, pages, parked, 0);
    for level in 1..=5 {
        if strip_width(l.as_str()) <= max_w {
            break;
        }
        l = build(status, page, pages, parked, level);
    }
    l
}

/// What an empty list of card apps says (R11): only with a readable card, since every other card state has its own strip.
pub fn empty_note(card_ready: bool, installed: usize) -> Option<&'static str> {
    (card_ready && installed == 0).then_some("No apps yet: copy one to packages on the card, install in Apps.")
}

/// A failed launch: why, and what next (R3).
pub fn launch_failure(name: &str, why: LaunchError) -> Line {
    let mut l = Line::new();
    let _ = match why {
        LaunchError::NoMemory => write!(l, "{name}: not enough memory. Close an app, try again."),
        LaunchError::NotFound => write!(l, "{name} did not start: it is gone. Check the SD card."),
        LaunchError::Denied => write!(l, "{name} did not start: it is not allowed to run."),
        LaunchError::Busy | LaunchError::PlaceTaken => {
            // the action first: a long name is what the line's end may cut
            write!(l, "Stop the other card app (Back), then open {name}.")
        }
        LaunchError::Other => write!(l, "{name} did not start. Try again."),
    };
    l
}

/// `name` runs at one place only, and the parked app `other` has it (#756).
pub fn place_taken(name: &str, other: &str) -> Line {
    let mut l = Line::new();
    let _ = write!(l, "Stop {other} (Back). A newer {name} runs beside it.");
    l
}

/// The hint line, pinned at the bottom (R6): keys and what they do.
pub fn hint(pages: usize, child: Option<&str>) -> Line {
    let mut l = Line::new();
    let _ = l.write_str("Arrows: move");
    let _ = write!(l, " {SEP} Enter: open");
    if pages > 1 {
        let _ = write!(l, " {SEP} Up and Down: more apps");
    }
    if child.is_some() {
        let _ = write!(l, " {SEP} Back: stop it");
    }
    l
}

/// The keyboard focus as Home sees it (the input service). A seam so the hand-over is host-tested.
pub trait Focus {
    /// Asks for the focus; true when granted now (else FocusGained follows).
    fn focus(&mut self) -> Result<bool, lichen_sdk::Error>;
    /// The shell raises process `pid`'s surface and gives it the screen's focus (gfx FOCUS). Needs the shell
    /// capability; the default does nothing, for a seam without a compositor.
    fn raise(&mut self, _pid: u32) -> Result<(), lichen_sdk::Error> {
        Ok(())
    }
    /// The app the person chose in Notices (#956). Asking takes it away.
    fn take_open(&mut self) -> Option<AppName> {
        None
    }
}

/// What Home draws over everything else.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shade {
    /// The pocket lock's cover, with the unlocking hold's progress (#863). It goes over the clock.
    Lock(u8),
    /// The clock screensaver (#948).
    Clock,
}

/// The open question (#880): may the app in front end, so that another one opens?
struct Question {
    /// The process the question names: no other is stopped by its answer.
    pid: u32,
    next: AppName,
    /// The page is on the surface.
    drawn: bool,
}

pub struct Home<P: Platform> {
    platform: P,
    ui: State,
    apps: AppList,
    status: Status,
    page: usize,
    notice: Line,
    /// The app Home started and has not seen end: its process id and name.
    child: Option<(u32, AppName)>,
    /// Home owns the keys and the screen. False while the child runs: Home neither draws nor presents.
    visible: bool,
    /// The child just started: ask the compositor to give it the screen (kept until a request got through).
    raise: Option<u32>,
    /// The app last raised, until it takes the focus: it has shown nothing yet, so Home still gets the keys (#964).
    unseen: Option<u32>,
    /// Since when Home has waited for `unseen` (`poll_unseen`'s clock).
    unseen_since: Option<u64>,
    /// The focus as the input service's events tell it.
    focused: bool,
    /// Notices ended: ask which app to open once Home has the focus (`sync_focus`).
    ask_open: bool,
    /// The child ended: ask for the focus back (kept until a request got through).
    regain: bool,
    poll_noted: bool,
    /// The lock's cover or the clock is up.
    cover: Option<Shade>,
    /// The app that was in front when the cover went up: it gets the screen back when the cover goes.
    resume: Option<u32>,
    unread: u16,
    /// The clock as the surface holds it; None while it holds anything else.
    drawn: Option<clock::Scene>,
    /// An app that holds `cap::BACKGROUND`, left running while another was launched or opened (#880): one at a time. Its
    /// count on the strip is `parked_count`.
    parked: Option<(u32, AppName)>,
    parked_count: u16,
    /// Timer ticks since the app list was last read (`tick`).
    since_list: u32,
    /// The last read of the list came to its end. Only then does an empty list mean that no app is installed.
    whole_list: bool,
    /// A card app was chosen: its start reads and checks the package from the card, which takes seconds, during which Home
    /// reads no key and draws nothing. The frame that chose it only says "Starting" (`starting`); the loop presents that frame
    /// and then calls `finish_launch`, so the person sees that the press worked.
    starting: Option<AppName>,
    question: Option<Question>,
    /// The app just stopped for another one, said until that one is up or a key is pressed.
    stopped: Option<AppName>,
}

/// Ticks between full re-reads of the app list while nothing else asks for one: reading 24 installed apps takes about a
/// second, during which Home reads no key (bench 12-20). The timer ticks every 2 s, so this is 30 s.
pub const RELIST_TICKS: u32 = 15;
/// Ticks after which a list that broke off is read again: 10 s, so a card that keeps failing does not leave Home deaf.
pub const RETRY_TICKS: u32 = 5;
/// How long a raised app may show nothing before Home takes its screen and keys back (#964). It counts from the launch's
/// answer, so a card app's slow start is not in it; an app that shows itself later still gets the screen.
pub const UNSEEN_US: u64 = 3_000_000;

impl<P: Platform> Home<P> {
    pub fn new(platform: P) -> Self {
        let mut h = Home {
            platform,
            ui: State::new(),
            apps: AppList::new(),
            status: Status { sd: Sd::Unavailable, battery_pct: None, clock: None, radio: Radio::default() },
            page: 0,
            notice: Line::new(),
            child: None,
            visible: true,
            raise: None,
            unseen: None,
            unseen_since: None,
            focused: false,
            ask_open: false,
            regain: false,
            poll_noted: false,
            cover: None,
            resume: None,
            unread: 0,
            drawn: None,
            parked: None,
            parked_count: 0,
            since_list: 0,
            whole_list: false,
            starting: None,
            question: None,
            stopped: None,
        };
        h.refresh();
        h
    }

    pub fn apps(&self) -> &AppList {
        &self.apps
    }
    /// The app running behind Home and the count it left for the strip.
    pub fn parked(&self) -> Option<(&str, u16)> {
        self.parked.as_ref().map(|(_, n)| (n.as_str(), self.parked_count))
    }
    pub fn page(&self) -> usize {
        self.page
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }
    pub fn visible(&self) -> bool {
        self.visible
    }
    /// The running child's name.
    pub fn child(&self) -> Option<&str> {
        self.child.as_ref().map(|(_, n)| n.as_str())
    }
    /// Home's first look at the focus, right after it asked for it. Not granted is not "lost": the compositor gives the
    /// shell the focus only once its surface shows (#633), so a Home that stayed hidden until FocusGained would never
    /// present and never get it (#817: black panel). Only a grant acts; the first frame is drawn either way.
    pub fn started(&mut self, granted: bool) {
        if granted {
            self.on_focus(true);
        }
    }

    /// The input service's focus events: Home draws only while it has the focus. Regaining it repaints everything
    /// (the child drew over the screen) and says what still runs; a child that ended meanwhile is not "running".
    pub fn on_focus(&mut self, gained: bool) {
        self.focused = gained;
        // first, while `visible` still tells who was in front: the focus may be the raise for a cover
        if gained {
            let covered = self.cover.is_some();
            self.poll_cover();
            // the cover went in this very poll: this focus is the raise for it, already answered by raising what was in
            // front, so it must not park or announce anything
            if covered && self.cover.is_none() && self.raise.is_some() {
                return;
            }
        }
        self.visible = gained;
        if !gained {
            self.close_question();
            self.app_shows();
            return;
        }
        self.ui.invalidate();
        self.drawn = None;
        // raised for a cover: what runs in front gets the screen back after it, so nothing is parked or announced
        if self.cover.is_some() {
            return;
        }
        // back on screen: an install may have finished meanwhile, so the next tick reads the list
        self.since_list = RELIST_TICKS;
        self.poll_child();
        self.poll_parked();
        self.park_child();
        if let Some((_, n)) = self.child {
            self.notice = Line::new();
            // still the child although it may run behind: the parked app has the one place (#880)
            let taken = self.parked.is_some() && self.platform.background_ok(n.as_str());
            // the name last, where the line may cut it
            let _ = match taken {
                true => write!(self.notice, "Only one app waits behind Home. Running: {}", n.as_str()),
                false => write!(self.notice, "{} is still running.", n.as_str()),
            };
        }
    }

    /// Home has the screen back while the child still runs (hold-Esc): a child that holds `cap::BACKGROUND` is parked at
    /// once, so the strip shows its count now and not only after another app is opened (#880). One app is parked at a
    /// time; a child that cannot run behind, or a second one, stays the child ("still running": Back stops it, and so
    /// does the answer to the question that opening another app asks).
    fn park_child(&mut self) {
        let Some((pid, name)) = self.child else { return };
        if self.parked.is_some() || !self.platform.background_ok(name.as_str()) {
            return;
        }
        self.parked = Some((pid, name));
        self.parked_count = self.platform.notice(pid);
        self.child = None;
        self.raise = None;
        self.notice = Line::new();
        let _ = write!(self.notice, "{} keeps running behind Home.", name.as_str());
    }

    /// Whether the cover is up.
    pub fn covered(&self) -> bool {
        self.cover.is_some()
    }

    /// Asks the platform what covers the screen. The kernel raised Home's surface when the lock or the clock came on, so
    /// Home only draws it; when it goes, the app that was in front is raised again.
    pub fn poll_cover(&mut self) {
        let c = self.platform.cover();
        let want = match (c.locked, c.saver) {
            (true, _) => Some(Shade::Lock(c.progress)),
            (false, true) => Some(Shade::Clock),
            (false, false) => None,
        };
        if want == self.cover {
            return;
        }
        if self.cover.is_none() {
            self.resume = self.child.filter(|_| !self.visible).map(|(pid, _)| pid);
            self.unread = self.platform.unread();
        }
        self.cover = want;
        self.drawn = None;
        self.ui.invalidate();
        if want.is_some() {
            // nothing is asked and nothing opens under a cover
            self.question = None;
            self.visible = true;
            // a raise not sent yet would put the app over the cover: `resume` sends it afterwards
            self.raise = None;
        } else if let Some(pid) = self.resume.take() {
            self.give_screen(pid);
        }
    }

    /// Looks, without blocking, whether the started app has ended (exit, kill or fault). If so Home forgets it,
    /// says so, shows itself again and will ask for the focus back (`sync_focus`).
    pub fn poll_child(&mut self) {
        let Some((pid, name)) = self.child else { return };
        let ended = match self.platform.poll(pid) {
            Child::Running | Child::Unknown => return,
            Child::Broken => {
                // once per child: a manager that answers nonsense must not fill the notice line every tick
                if !self.poll_noted {
                    self.poll_noted = true;
                    self.notice = Line::new();
                    let _ = write!(self.notice, "Cannot tell whether {} is still running.", name.as_str());
                    self.ui.invalidate();
                }
                return;
            }
            Child::Exited => " ended.",
            Child::Failed => " stopped with an error.",
        };
        if name.as_str() == NOTICES {
            self.ask_open = true;
            // it never got the keys as far as Home read: that it did, and that they are back, is still in the queue
            self.focused &= self.unseen != Some(pid);
        }
        self.child = None;
        self.raise = None;
        self.resume = None;
        self.notice = Line::new();
        let _ = write!(self.notice, "{}{ended}", name.as_str());
        self.visible = true;
        self.ui.invalidate();
        // With the question up Home has the keys already, and asking for them now could take them back from the app
        // that opens: there is nothing left to ask about, so it opens as if chosen now.
        match self.close_question() {
            Some(next) => self.choose(next),
            None => self.regain = true,
        }
    }

    /// Carries out the hand-over requests: raise a launched child, ask for the focus again after it ended. Home never
    /// gives its focus request up (`Unfocus` would make the OS's hold-Esc raise unable to hand the keys back): the
    /// compositor moving the screen's focus to the child is what takes the keys from Home (FOCUS_LOST), and moving it
    /// back (the child ended, or hold-Esc) is FOCUS_GAINED. A `focus` that fails is tried again on the next call.
    ///
    /// True when it took up the app chosen in Notices (#956): keys read together with the focus were pressed at Notices, so
    /// the app loop calls this before it hands them over, and then drops them. The grid would act on them: it still has
    /// Notices selected.
    pub fn sync_focus(&mut self, f: &mut impl Focus) -> bool {
        // Not before Home has read that the focus is back: that event, read after the raise, would look like a held Esc.
        // `focus()` below answers "granted" with the event still in the queue, so its word is not enough.
        let chosen = self.focused && core::mem::take(&mut self.ask_open) && self.open_chosen(f);
        // the cover may have come on during a launch, which blocks for seconds
        if self.raise.is_some() {
            self.poll_cover();
        }
        // a failed raise is tried again on the next call: the child's keys depend on it
        if let Some(pid) = self.raise
            && f.raise(pid).is_ok()
        {
            self.raise = None;
        }
        if self.regain {
            // Ok(false) is "not granted yet": FocusGained follows
            self.regain = f.focus().is_err();
        }
        chosen
    }
    /// A hand-over request is still pending (`sync_focus` kept it: the raise was refused, or the focus is not back yet): the
    /// app loop asks again soon instead of waiting for its slow refresh.
    pub fn needs_retry(&self) -> bool {
        self.raise.is_some() || self.regain
    }
    pub fn platform(&mut self) -> &mut P {
        &mut self.platform
    }
    pub fn pages(&self) -> usize {
        self.apps.len().div_ceil(PER_PAGE).max(1)
    }
    /// The app under focus, by position in the list.
    pub fn focused(&self) -> Option<usize> {
        let f = self.ui.focus();
        (f != NONE).then(|| self.page * PER_PAGE + f as usize).filter(|&i| i < self.apps.len())
    }

    /// The periodic wake: the strip is read every time (cheap), the app list only when the card's state changed, when Home
    /// has just got the screen back (an install may have finished) or after `RELIST_TICKS` ticks. A full `refresh` on every
    /// tick left Home deaf for about a second of each two (reading every app's record), so keys waited that long.
    pub fn tick(&mut self) {
        self.since_list = self.since_list.saturating_add(1);
        if self.cover == Some(Shade::Clock) {
            self.unread = self.platform.unread();
        }
        let status = self.platform.status();
        if status.sd != self.status.sd || self.since_list >= RELIST_TICKS {
            return self.refresh();
        }
        if status != self.status {
            self.status = status;
            self.ui.invalidate();
        }
    }

    /// Re-reads the list and the strip (an SD card came or went). Nothing changed: nothing repaints (L1). Focus
    /// follows the app, not the index (R6). A list that broke off takes no app away: the shown one stays when it is the
    /// longer of the two, so the grid and the focus do not jump while the storage service is busy (#958).
    pub fn refresh(&mut self) {
        let mut apps = AppList::new();
        let whole = self.platform.list_apps(&mut apps);
        self.since_list = if whole { 0 } else { RELIST_TICKS - RETRY_TICKS };
        let keep_list = !whole && apps.len() < self.apps.len();
        let status = self.platform.status();
        if (keep_list || apps == self.apps) && status == self.status && whole == self.whole_list {
            return;
        }
        self.whole_list = whole;
        let mut keep = [0u8; NAME_MAX];
        let kept = self.focused().and_then(|i| self.apps.get(i)).map(|n| {
            keep[..n.len()].copy_from_slice(n.as_bytes());
            n.len()
        });
        if !keep_list {
            self.apps = apps;
        }
        self.status = status;
        let at = kept.and_then(|n| core::str::from_utf8(&keep[..n]).ok()).and_then(|n| self.apps.position(n));
        let at = at.unwrap_or(0);
        self.page = (at / PER_PAGE).min(self.pages() - 1);
        self.ui.set_focus((at % PER_PAGE) as u16);
        self.ui.invalidate();
    }

    /// Page switches: Down on the last occupied row goes to the next page, Up on the first row to the previous.
    /// True when the key was used.
    fn page_key(&mut self, key: Option<Key>) -> bool {
        let f = self.ui.focus();
        if f == NONE {
            return false;
        }
        let (row, col) = (f as usize / COLS, f as usize % COLS);
        let on_page = (self.apps.len() - self.page * PER_PAGE).min(PER_PAGE);
        let to = match key {
            Some(Key::Down) if row == (on_page - 1) / COLS && self.page + 1 < self.pages() => {
                let next = (self.apps.len() - (self.page + 1) * PER_PAGE).min(PER_PAGE);
                self.page += 1;
                col.min(next - 1)
            }
            Some(Key::Up) if row == 0 && self.page > 0 => {
                self.page -= 1;
                (ROWS - 1) * COLS + col
            }
            _ => return false,
        };
        self.ui.set_focus(to as u16);
        self.ui.invalidate();
        true
    }

    /// One frame: applies `key`, draws what changed, launches on Enter. The returned damage is for the compositor.
    pub fn frame(&mut self, s: &mut Surface, mut key: Option<Key>) -> Output {
        // The app shows nothing yet, so its Esc comes here and no focus change will: this press brings Home back, and
        // is not also the Back that stops the app (#964).
        if !self.visible && self.unseen.is_some() && key == Some(Key::Back) {
            self.on_focus(true);
            key = None;
        }
        if !self.visible {
            return Output { activated: None, back: false, damage: None, overflow: false };
        }
        match self.cover {
            Some(Shade::Lock(progress)) => return self.cover_frame(s, progress),
            Some(Shade::Clock) => return self.clock_frame(s),
            None => {}
        }
        if self.question.is_some() {
            if let Some(out) = self.question_frame(s, key) {
                return out;
            }
            // answered or dropped by this key: the grid comes back in the same frame, unless the screen is the app's
            key = None;
            if !self.visible {
                return Output { activated: None, back: false, damage: None, overflow: false };
            }
        }
        if key.is_some() {
            self.stopped = None;
        }
        let key = if self.page_key(key) { None } else { key };
        let b = s.bounds();
        let grid = Grid::new(
            // the gap under the lowest row too: its focus shadow would reach into the strip
            Rect::new(MARGIN, 130, b.w - 2 * MARGIN, (b.h - 130 - 150 - GAP).max(0)),
            COLS as i32,
            ROWS as i32,
            GAP,
        );
        let strip_line = strip_fit(
            &self.status,
            self.page,
            self.pages(),
            self.parked.as_ref().map(|(_, n)| (n.as_str(), self.parked_count)),
            b.w - 2 * MARGIN,
        );
        let hint_line = hint(self.pages(), self.child().or_else(|| self.parked.as_ref().map(|(_, n)| n.as_str())));
        let (apps, page) = (&self.apps, self.page);
        // after a stop the notice says first what ended, then how the other app fared
        let mut said = Line::new();
        let (notice, then) = match self.stopped {
            Some(name) => {
                let _ = write!(said, "Stopped {}.", name.as_str());
                (said, self.notice)
            }
            None => (self.notice, Line::new()),
        };
        let ready = self.status.sd == Sd::Ready && self.whole_list;
        let installed = apps.len().saturating_sub(crate::platform::CORE_APPS.len());
        let line = |row: i32| Rect::new(MARGIN, b.h - 150 + row * 30, b.w - 2 * MARGIN, 20);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Home");
            let first = page * PER_PAGE;
            for slot in 0..PER_PAGE {
                let Some(name) = apps.get(first + slot) else { break };
                ui.card(slot as u16, grid.cell(slot), name, hue(first + slot));
            }
            // the core apps are always there: an empty list means no card app is installed (R11 says how to get one)
            if let Some(text) = empty_note(ready, installed).filter(|_| notice.as_str().is_empty()) {
                ui.label(line(2), text, TextSize::Body, true);
            }
            let mut more = Line::new();
            if apps.over != 0 && notice.as_str().is_empty() {
                let all = apps.len() + usize::from(apps.over);
                let _ = write!(more, "{} of {all} apps shown.", apps.len());
                ui.label(line(2), more.as_str(), TextSize::Body, true);
            }
            parts(ui, line(0), strip_line.as_str(), 0);
            ui.label(line(1), notice.as_str(), TextSize::Body, false);
            if !then.as_str().is_empty() {
                ui.label(line(2), then.as_str(), TextSize::Body, false);
            }
            parts(ui, line(3), hint_line.as_str(), 8);
        });
        if let Some(name) = out.activated.and_then(|slot| self.apps.get(self.page * PER_PAGE + slot as usize)) {
            self.choose(AppName::new(name));
            // the question shows in the frame of the key that asked for it
            if self.question.is_some()
                && let Some(page) = self.question_frame(s, None)
            {
                return page;
            }
        }
        if out.back {
            self.stop_child();
        }
        out
    }

    /// An app was chosen. A slow start (a card app that is not running yet) is announced first and done by `finish_launch`
    /// after the announcement was presented; everything else (a core app, an app that only needs raising) goes at once.
    fn choose(&mut self, app: AppName) {
        if let Some((pid, front)) = self.child.filter(|(_, n)| *n != app)
            && !self.stays(front, app)
        {
            return self.ask(pid, app);
        }
        let name = app.as_str();
        let running = self.child().is_some_and(|n| n == name) || self.parked().is_some_and(|(n, _)| n == name);
        if running || crate::platform::CORE_APPS.contains(&name) {
            return self.launch(app);
        }
        self.notice = Line::new();
        let _ = write!(self.notice, "Starting {name}: a card app takes a few seconds.");
        self.starting = Some(app);
        self.ui.invalidate();
    }

    /// Whether `front` goes on when `next` is opened: it waits behind, in the free place or in the one `next` leaves.
    fn stays(&mut self, front: AppName, next: AppName) -> bool {
        self.parked.is_none_or(|(_, n)| n == next) && self.platform.background_ok(front.as_str())
    }

    /// Something has to end for `next`: ask first. What can be seen to fail is said now, and costs no app its life.
    fn ask(&mut self, pid: u32, next: AppName) {
        let waits = self.parked.is_some_and(|(_, n)| n == next);
        if waits || self.platform.can_start(next.as_str()) {
            self.question = Some(Question { pid, next, drawn: false });
        } else {
            self.notice = launch_failure(next.as_str(), LaunchError::NotFound);
        }
        self.ui.invalidate();
    }

    /// The app that was stopped for another one, while the screen still says so.
    pub fn stopped(&self) -> Option<&str> {
        self.stopped.as_ref().map(AppName::as_str)
    }

    /// Whether the question is up. The app loop drops the keys that came with the one that opened it.
    pub fn asking(&self) -> bool {
        self.question.is_some()
    }

    /// The app the question was about to open, if there was one.
    fn close_question(&mut self) -> Option<AppName> {
        let q = self.question.take()?;
        self.ui.invalidate();
        Some(q.next)
    }

    /// The question's frame for `key`; None when the question is over, and the grid is to be drawn instead.
    fn question_frame(&mut self, s: &mut Surface, key: Option<Key>) -> Option<Output> {
        match key {
            Some(Key::Enter) => self.answer(),
            Some(Key::Back) => {
                self.close_question();
            }
            _ => {}
        }
        let (q, (_, running)) = (self.question.as_mut()?, self.child?);
        let mut out = Output { activated: None, back: false, damage: None, overflow: false };
        if !q.drawn {
            q.drawn = true;
            let waiting = self.parked.as_ref().filter(|(_, n)| *n != q.next).map(|(_, n)| n.as_str());
            let page = ask::Question { running: running.as_str(), next: q.next.as_str(), waiting };
            out.damage = Some(ask::draw(s, &page));
        }
        Some(out)
    }

    /// Enter on the question: stop the app it named, then open the other as if it was chosen now.
    fn answer(&mut self) {
        let Some(q) = self.question.take() else { return };
        self.ui.invalidate();
        self.notice = Line::new();
        if let Some((pid, name)) = self.child.filter(|c| c.0 == q.pid) {
            match self.platform.stop(pid) {
                Ok(()) => self.stopped = Some(name),
                Err(LaunchError::NotFound) => {}
                Err(_) => {
                    let _ = write!(self.notice, "{} did not stop. Try again.", name.as_str());
                    return;
                }
            }
            self.forget(false);
        }
        self.choose(q.next);
    }

    /// The start `choose` announced is waiting: present the announcement, then call `finish_launch`.
    pub fn launch_waits(&self) -> bool {
        self.starting.is_some()
    }

    /// Does the announced start (blocks until the app is up or refused).
    pub fn finish_launch(&mut self) {
        if let Some(name) = self.starting.take() {
            self.launch(name);
        }
    }

    /// The cover (#863): nothing else on the screen, and what to do. Keys do not arrive while it is up.
    fn cover_frame(&mut self, s: &mut Surface, progress: u8) -> Output {
        let b = s.bounds();
        let mut bar = Line::new();
        let _ = if progress == 0 {
            bar.write_str("Hold both keys for a moment.")
        } else {
            write!(bar, "Unlocking: {progress}%")
        };
        Ui::frame(s, &mut self.ui, None, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Locked");
            ui.label(
                Rect::new(MARGIN, b.h / 2 - 40, b.w - 2 * MARGIN, 20),
                "Hold Esc and Backspace together to unlock.",
                TextSize::Body,
                true,
            );
            ui.label(Rect::new(MARGIN, b.h / 2, b.w - 2 * MARGIN, 20), bar.as_str(), TextSize::Body, false);
        })
    }

    /// The clock screensaver (#948): drawn again only where it changed. Keys do not arrive while it is up.
    fn clock_frame(&mut self, s: &mut Surface) -> Output {
        let now = clock::Scene { time: self.status.clock, unread: self.unread };
        let damage = clock::draw(s, self.drawn.as_ref(), &now);
        self.drawn = Some(now);
        Output { activated: None, back: false, damage, overflow: false }
    }

    /// The launch request. A failure is shown, never fatal. A success hands the screen and the keys to the child:
    /// Home stops drawing until the input service gives the focus back.
    ///
    /// An app that is already running is raised, not started again. One that holds `cap::BACKGROUND` (a mesh app listening
    /// for messages) is parked when another app is opened: it keeps running behind at the background share and its count
    /// shows on the strip (#880). One app is parked at a time; `choose` asks before any other running app is stopped.
    fn launch(&mut self, name: AppName) {
        if self.reopen(name) {
            self.ui.invalidate();
            return;
        }
        self.park_front();
        match self.platform.launch(name.as_str()) {
            Ok(pid) => {
                self.child = Some((pid, name));
                self.poll_noted = false;
                self.notice = Line::new();
                self.stopped = None;
                self.give_screen(pid);
            }
            Err(e) => {
                self.notice = match self.parked {
                    Some((_, other)) if e == LaunchError::PlaceTaken => place_taken(name.as_str(), other.as_str()),
                    _ => launch_failure(name.as_str(), e),
                }
            }
        }
        self.ui.invalidate();
    }

    /// `name` is already running (the child, or the parked app): give it the screen again. True when it was.
    fn reopen(&mut self, name: AppName) -> bool {
        let running = match (self.child, self.parked) {
            (Some((pid, n)), _) if n == name => Some(pid),
            (_, Some((pid, n))) if n == name => {
                // the parked app comes to the front, and one in front of it takes its place (`choose` saw that it can)
                let parked = self.parked.take();
                self.parked_count = 0;
                self.park_front();
                self.child = parked;
                Some(pid)
            }
            _ => None,
        };
        let Some(pid) = running else { return false };
        self.notice = Line::new();
        self.stopped = None;
        self.give_screen(pid);
        true
    }

    /// The app in front, if any, waits behind from now on: `choose` has let only one through that can.
    fn park_front(&mut self) {
        let Some((pid, name)) = self.child.take() else { return };
        self.parked = Some((pid, name));
        self.parked_count = self.platform.notice(pid);
    }

    /// Back while a child runs: kill it. "Already gone" is as good as stopped.
    fn stop_child(&mut self) {
        let Some((pid, name)) = self.child.or(self.parked) else { return };
        let was_parked = self.child.is_none();
        self.notice = Line::new();
        match self.platform.stop(pid) {
            Ok(()) => {
                let _ = write!(self.notice, "Stopped {}.", name.as_str());
                self.forget(was_parked);
            }
            Err(LaunchError::NotFound) => self.forget(was_parked),
            Err(_) => {
                let _ = write!(self.notice, "{} did not stop. Try again.", name.as_str());
            }
        }
        self.ui.invalidate();
    }
}

impl<P: Platform> Home<P> {
    /// Home steps back for app `pid`: it is raised, and takes the focus with the first thing it shows.
    fn give_screen(&mut self, pid: u32) {
        self.visible = false;
        self.raise = Some(pid);
        self.unseen = Some(pid);
        self.unseen_since = None;
        self.ask_open = false;
    }

    /// Opens the app the person chose in Notices (#956) as if it was picked in the grid; it may be one the grid does not
    /// hold any more, and then the refused start says so. Under a cover the choice is dropped: nothing goes over a lock.
    /// True when it was taken up.
    fn open_chosen(&mut self, f: &mut impl Focus) -> bool {
        let Some(name) = f.take_open() else { return false };
        self.poll_cover();
        if self.cover.is_some() {
            return false;
        }
        self.choose(name);
        true
    }

    /// The raised app took the focus. When Home had parked it meanwhile, it is the child in front again.
    fn app_shows(&mut self) {
        let shown = self.unseen.take();
        if self.child.is_none() && self.parked.is_some_and(|(pid, _)| Some(pid) == shown) {
            self.child = self.parked.take();
            self.parked_count = 0;
        }
    }

    /// Looks whether the app Home stepped back for has shown nothing for `UNSEEN_US`: then Home is back as after a held
    /// Esc, the app parked or still the child, and says why (#964). `now_us` is any clock that only goes forward.
    pub fn poll_unseen(&mut self, now_us: u64) {
        let Some(pid) = self.unseen.filter(|_| !self.visible) else { return };
        let since = *self.unseen_since.get_or_insert(now_us);
        if now_us.saturating_sub(since) < UNSEEN_US {
            return;
        }
        self.on_focus(true);
        if self.cover.is_some() {
            return;
        }
        // gone in this very look: "ended" stands
        let (name, then) = match (self.child, self.parked) {
            (Some((p, n)), _) if p == pid => (n, "Press Back to stop it."),
            (_, Some((p, n))) if p == pid => (n, "It keeps running behind Home."),
            _ => return,
        };
        self.notice = Line::new();
        let _ = write!(self.notice, "{} has no screen. {then}", name.as_str());
    }

    /// The process just stopped (or found gone) was the parked app or the child.
    fn forget(&mut self, parked: bool) {
        if parked {
            (self.parked, self.parked_count) = (None, 0);
        } else {
            (self.child, self.raise) = (None, None);
        }
    }

    /// Looks at the parked app without blocking: ended (exit, kill, fault) is forgotten and said once; alive, its count is
    /// read again (the strip repaints only when the count changed).
    pub fn poll_parked(&mut self) {
        let Some((pid, name)) = self.parked else { return };
        let ended = match self.platform.poll(pid) {
            Child::Running | Child::Unknown | Child::Broken => None,
            Child::Exited => Some(" ended."),
            Child::Failed => Some(" stopped with an error."),
        };
        if let Some(how) = ended {
            (self.parked, self.parked_count) = (None, 0);
            self.notice = Line::new();
            let _ = write!(self.notice, "{}{how}", name.as_str());
            self.ui.invalidate();
            // the place behind is free now: perhaps nothing has to end
            if let Some(next) = self.close_question() {
                self.choose(next);
            }
            return;
        }
        let count = self.platform.notice(pid);
        if count != self.parked_count {
            self.parked_count = count;
            self.ui.invalidate();
        }
    }
}

/// `text` as dim labels left to right, a dot where `SEP` stands. `tag0` numbers the dots' pictures so two lines
/// never share one (an icon is skipped as unchanged by its tag).
fn parts(ui: &mut Ui, row: Rect, text: &str, tag0: u32) {
    let size = TextSize::Body;
    let dot = Sprite::new(DOT, DOT, &DOT_PIX, Mask::Bits(&DOT_MASK)).unwrap();
    let mut x = row.x;
    for (i, part) in text.split(SEP).enumerate() {
        let part = part.trim_matches(' ');
        if i > 0 {
            ui.icon(x + DOT_GAP, row.y + (size.height() - DOT as i32) / 2, &dot, tag0 + i as u32);
            x += 2 * DOT_GAP + DOT as i32;
        }
        let w = Surface::text_width(part, size);
        ui.label(Rect::new(x, row.y, (row.right() - x).max(0), row.h), part, size, true);
        x += w;
    }
}

/// The three hues in turn: one meaning each is for the apps to assign (ui-standard 8), Home only varies them.
fn hue(i: usize) -> Hue {
    [Hue::Sky, Hue::Sun, Hue::Coral][i % 3]
}
