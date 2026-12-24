//! The notices (#953, `svc::notice`): what apps left for the person, kept by the gfx service, and which one is up as a
//! banner now. Pure: the machine is behind `Desk` (the kernel's system service and the clock).
//!
//! - **Who:** the caller's pid and capabilities are the kernel's, per message; the name is the kernel's answer for that
//!   pid, taken when it posts. A process the kernel has no name for (a child of a card app) posts nothing; when the kernel does
//!   not answer in time the notice is kept as from an unknown app, and shows no banner.
//! - **Taking back** (#957) goes by the pid that posted, which the kernel never gives to another process while the badge runs.
//!   It needs no answer of the kernel, and only one that takes something away tells it anything: a flood costs a look at
//!   `KEEP` notices per message.
//! - **Bounds:** `KEEP` notices of fixed size and `BUDGET` posts per process in `WINDOW_US`. A full book gives up the oldest
//!   notice of the app that has the most (the poster's own when it is level), so a flood ends up pushing out itself: an
//!   app with half of the book or less never loses one to another.
//! - **Opening the sender** (#956): the list names a notice, never an app; the name kept with it waits `OPEN_US` for the
//!   shell, which takes it once. An app from the card can hold neither capability, so posting brings nobody to the front.
//! - **The banner** is the newest notice for `BANNER_US`, while the kernel says the screen is free. It is only a picture
//!   (`banner`): no surface, no focus, no keys.
//! - **The tone** (#874) comes when the notice is taken, not with its banner: on a dark or locked screen or behind a game it
//!   is the only sign there is. The owner's switches and the notice's own level are weighed here, the volume in the
//!   audio service.
use crate::words::Words;
use lichen_abi::svc::notice::{Item, Level, Reply, Request, KEEP, TEXT_MAX, TITLE_MAX};
use lichen_abi::svc::proc::NAME_MAX;
use lichen_abi::svc::{id, notice};
use lichen_abi::{err, manifest};

/// How long a banner stays.
pub const BANNER_US: u64 = 5_000_000;
/// Posts one process may make in a window.
pub const BUDGET: u8 = 5;
pub const WINDOW_US: u64 = 10_000_000;
/// How long the app to open waits for the shell: the list has to end and the shell to get the screen back first.
pub const OPEN_US: u64 = 5_000_000;
/// Posting processes the rate limit tells apart: more than can hold a name and `cap::BACKGROUND` at once (two apps
/// from the card).
const SENDERS: usize = 4;
/// The sender of a notice posted while the kernel did not answer.
const UNKNOWN: &str = "Unknown app";
/// The owner's switches (Settings): off only when they hold `0`.
pub const KEY_ALERTS: &str = "ui.alerts";
pub const KEY_TEXT: &str = "ui.alert_text";
pub const KEY_SOUND: &str = "ui.alert_sound";

pub type Name = Words<NAME_MAX>;

/// What the keeper needs of the machine.
pub trait Desk {
    /// Tell the kernel whether a notice is unread and ask whether a banner may show, and the name of `pid` (0: nobody's).
    /// Errno when the kernel does not answer.
    fn alert_state(&mut self, pid: u32, unread: bool) -> Result<(bool, Name), isize>;
    /// Whether the setting `key` holds `value`; errno when the kernel does not answer.
    fn setting_is(&mut self, key: &str, value: &str) -> Result<bool, isize>;
    /// Ask for the tone of a notice of `level`. Whether that comes to anything is not known here.
    fn sound(&mut self, level: Level);
    fn now_us(&self) -> u64;
}

/// The banner's content. Without the text (the owner hides it) `title` and `text` are empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub id: u32,
    pub light: bool,
    pub app: Name,
    pub title: Words<TITLE_MAX>,
    pub text: Words<TEXT_MAX>,
}

#[derive(Clone, Copy)]
struct Kept {
    /// 0: a free place.
    id: u32,
    at_us: u64,
    read: bool,
    /// Who posted it and under which of its own numbers (0: none).
    pid: u32,
    tag: u32,
    app: Name,
    title: Words<TITLE_MAX>,
    text: Words<TEXT_MAX>,
}

const FREE: Kept =
    Kept { id: 0, at_us: 0, read: true, pid: 0, tag: 0, app: Name::EMPTY, title: Words::EMPTY, text: Words::EMPTY };

#[derive(Clone, Copy)]
struct Sender {
    pid: u32,
    since: u64,
    posts: u8,
}

const NOBODY: Sender = Sender { pid: 0, since: 0, posts: 0 };

#[derive(Clone, Copy)]
struct Up {
    id: u32,
    until: u64,
    hide: bool,
    light: bool,
}

pub struct Notices<D: Desk> {
    pub desk: D,
    kept: [Kept; KEEP],
    last_id: u32,
    senders: [Sender; SENDERS],
    up: Option<Up>,
    /// The app the person wants opened, and until when.
    open: Option<(Name, u64)>,
    /// The kernel's last word on whether a banner may show.
    clear: bool,
    /// What the kernel was last told about unread notices; None: nothing yet in this life of the service.
    told: Option<bool>,
}
const _: () = assert!(core::mem::size_of::<[Kept; KEEP]>() + core::mem::size_of::<[Sender; SENDERS]>() < 2048);

impl<D: Desk> Notices<D> {
    pub const fn new(desk: D) -> Self {
        Notices {
            desk,
            kept: [FREE; KEEP],
            last_id: 0,
            senders: [NOBODY; SENDERS],
            up: None,
            open: None,
            clear: false,
            told: None,
        }
    }

    /// Answer one request of process `pid`, whose capabilities are `caps` (both the kernel's).
    pub fn call(&mut self, pid: u32, caps: u32, req: Request<'_>) -> Result<Reply<'_>, isize> {
        let op = match req {
            Request::Post { .. } => notice::op::POST,
            Request::Read { .. } => notice::op::READ,
            Request::Remove { .. } => notice::op::REMOVE,
            Request::TakeBack { .. } => notice::op::TAKE_BACK,
            Request::Open { .. } => notice::op::OPEN,
        };
        manifest::permits(caps, id::GFX, op, None)?;
        match req {
            Request::Post { title, text, tag, level } => {
                self.post(pid, title, text, tag, level).map(|()| Reply::Posted)
            }
            Request::Read { before, seen } => self.read(before, seen).map(Reply::Item),
            Request::Remove { id } => self.remove(id).map(|()| Reply::Removed),
            Request::Open { id } => self.open(id).map(|()| Reply::Opening),
            Request::TakeBack { tag } => {
                self.take_back(pid, tag);
                Ok(Reply::TakenBack)
            }
        }
    }

    fn post(&mut self, pid: u32, title: &str, text: &str, tag: u32, level: Level) -> Result<(), isize> {
        let (title, text) = (Words::clean(title), Words::clean(text));
        if title.as_str().is_empty() {
            return Err(err::EINVAL);
        }
        let now = self.desk.now_us();
        if !self.may_post(pid, now) {
            return Err(err::EAGAIN);
        }
        let answer = self.desk.alert_state(pid, self.unread());
        // the sender's start is not booked yet: it is named in a moment, and this one does not count (#957)
        if matches!(answer, Err(err::EAGAIN)) {
            self.give_back(pid);
            return Err(err::EAGAIN);
        }
        let (clear, app) = answer.unwrap_or_else(|_| (false, Name::clean(UNKNOWN)));
        if app.as_str().is_empty() {
            return Err(err::EPERM);
        }
        self.clear = clear;
        self.last_id = self.last_id.checked_add(1).unwrap_or(1);
        let at = self.place_for(&app);
        if let Some(k) = self.kept.get_mut(at) {
            *k = Kept { id: self.last_id, at_us: now, read: false, pid, tag, app, title, text };
        }
        // a kernel that was silent once is not asked again now: the screen waits for this
        if answer.is_ok() {
            self.up = self.raise(now, level).unwrap_or(None);
            self.tell();
        }
        Ok(())
    }

    /// The newest notice as a banner, and its tone, as far as the owner wants them. No answer about that counts as no.
    fn raise(&mut self, now: u64, level: Level) -> Result<Option<Up>, isize> {
        if self.desk.setting_is(KEY_ALERTS, "0")? {
            return Ok(None);
        }
        if level.sounds() && !self.desk.setting_is(KEY_SOUND, "0")? {
            self.desk.sound(level);
        }
        let hide = self.desk.setting_is(KEY_TEXT, "0")?;
        let light = self.desk.setting_is(crate::SETTING_KEY, "light")?;
        Ok(Some(Up { id: self.last_id, until: now.saturating_add(BANNER_US), hide, light }))
    }

    /// Count a post of `pid`: false when it has used up its window.
    fn may_post(&mut self, pid: u32, now: u64) -> bool {
        let known = self.senders.iter().position(|s| s.pid == pid && s.posts > 0);
        // a newcomer takes the place of whoever started its window first
        let at =
            known.unwrap_or_else(|| (0..SENDERS).min_by_key(|&i| self.senders.get(i).map(|s| s.since)).unwrap_or(0));
        let Some(s) = self.senders.get_mut(at) else { return false };
        if known.is_none() || now.saturating_sub(s.since) >= WINDOW_US {
            *s = Sender { pid, since: now, posts: 0 };
        }
        let ok = s.posts < BUDGET;
        s.posts += u8::from(ok);
        ok
    }

    /// Undo the count of a post that was not taken for the kernel's reasons, not the sender's.
    fn give_back(&mut self, pid: u32) {
        if let Some(s) = self.senders.iter_mut().find(|s| s.pid == pid && s.posts > 0) {
            s.posts -= 1;
            if s.posts == 0 {
                *s = NOBODY;
            }
        }
    }

    /// Where a new notice of `app` goes: a free place, or that of the one to give up.
    fn place_for(&self, app: &Name) -> usize {
        let of = |a: &Name| self.kept.iter().filter(|k| k.id != 0 && k.app == *a).count();
        let worth = |k: &Kept| (k.id == 0, of(&k.app), k.app == *app, core::cmp::Reverse(k.id));
        (0..KEEP).max_by_key(|&i| self.kept.get(i).map(worth)).unwrap_or(0)
    }

    fn read(&mut self, before: u32, seen: bool) -> Result<Item<'_>, isize> {
        let older = |k: &Kept| k.id != 0 && (before == 0 || k.id < before);
        let k = self.kept.iter().filter(|k| older(k)).max_by_key(|k| k.id).ok_or(err::ENOENT)?;
        let (id, new) = (k.id, !k.read);
        if seen {
            self.mark_read(id);
        }
        let k = self.kept.iter().find(|k| k.id == id).ok_or(err::ENOENT)?;
        let age_s = (self.desk.now_us().saturating_sub(k.at_us) / 1_000_000).min(u64::from(u32::MAX)) as u32;
        Ok(Item { id: k.id, age_s, new, app: k.app.as_str(), title: k.title.as_str(), text: k.text.as_str() })
    }

    /// The person has seen notice `id`: it is no news any more, and its banner goes.
    fn mark_read(&mut self, id: u32) {
        for k in self.kept.iter_mut().filter(|k| k.id == id) {
            k.read = true;
        }
        self.up = self.up.filter(|u| u.id != id);
        self.tell();
    }

    /// Keep the sender of notice `id` for the shell; the last one asked for counts.
    fn open(&mut self, id: u32) -> Result<(), isize> {
        // no app has UNKNOWN's name: the kernel starts none with a space in it
        let known = |k: &&Kept| k.id != 0 && k.id == id && k.app.as_str() != UNKNOWN;
        let app = self.kept.iter().find(known).ok_or(err::ENOENT)?.app;
        self.open = Some((app, self.desk.now_us().saturating_add(OPEN_US)));
        self.mark_read(id);
        Ok(())
    }

    /// NOTICE_TAKE_OPEN of a process with capabilities `caps`: the app to open, forgotten with this answer.
    pub fn take_open(&mut self, caps: u32) -> Result<Name, isize> {
        manifest::permits(caps, id::GFX, notice::op::TAKE_OPEN, None)?;
        let (app, until) = self.open.take().ok_or(err::ENOENT)?;
        if self.desk.now_us() < until {
            Ok(app)
        } else {
            Err(err::ENOENT)
        }
    }

    fn remove(&mut self, id: u32) -> Result<(), isize> {
        let mut found = id == 0;
        for k in self.kept.iter_mut().filter(|k| k.id != 0 && (id == 0 || k.id == id)) {
            *k = FREE;
            found = true;
        }
        self.tell();
        found.then_some(()).ok_or(err::ENOENT)
    }

    /// Take away what `pid` posted, all of it or what carries `tag`.
    fn take_back(&mut self, pid: u32, tag: u32) {
        let mut found = false;
        for k in self.kept.iter_mut().filter(|k| k.id != 0 && k.pid == pid && (tag == 0 || k.tag == tag)) {
            *k = FREE;
            found = true;
        }
        // nothing went: nothing to tell, so no flood reaches the kernel through here (`tell` tries again while it is deaf)
        if found {
            self.up = self.up.filter(|u| self.kept.iter().any(|k| k.id == u.id));
            self.tell();
        }
    }

    fn unread(&self) -> bool {
        self.kept.iter().any(|k| !k.read)
    }

    /// The kernel's status LED follows the unread notices: said when it changed, and again until it got through.
    fn tell(&mut self) {
        let unread = self.unread();
        if self.told != Some(unread) {
            self.told = self.desk.alert_state(0, unread).ok().map(|_| unread);
        }
    }

    /// The periodic look, a few times a banner's life and before the shell is raised over everything: ends a banner whose
    /// time is up and asks whether something covers the screen now. Without a banner it asks nothing.
    pub fn poll(&mut self) {
        self.tell();
        let Some(up) = self.up else { return };
        if self.desk.now_us() >= up.until {
            self.up = None;
            return;
        }
        // no answer: nothing is known to be free
        self.clear = self.desk.alert_state(0, self.unread()).is_ok_and(|(clear, _)| clear);
    }

    /// What is on the screen as a banner now.
    pub fn banner(&self) -> Option<Card> {
        let up = self.up.filter(|_| self.clear)?;
        let k = self.kept.iter().find(|k| k.id == up.id)?;
        let (title, text) = if up.hide { (Words::EMPTY, Words::EMPTY) } else { (k.title, k.text) };
        Some(Card { id: k.id, light: up.light, app: k.app, title, text })
    }
}

#[cfg(test)]
mod tests;
