//! The input event service core (#633): raw key edges from the keyboard driver (#629) routed to the focused app only,
//! with focus owned by the compositor. Pure: no hardware and no IPC, so it is tested on the host. The kernel glue binds
//! it to the service protocol (`lichen_abi::svc::input`, #624) once #625's IPC lands: one `request` per IPC_CALL, a
//! signal of the client's notification bit for every id `take_ready` yields (signal then pull).
//!
//! The seam to the compositor (#632) is one query, `focus_owner`, passed into `feed` and `poll`: the client that owns
//! the screen's focus, in the same id space as the connection (`ConnInfo`). An app asks for focus (`Request::Focus`)
//! and gets it only while the compositor names it; it learns of gains and losses as events. The service never changes
//! the owner: hold-Esc is reported in `Outcome::reclaim` for the glue to hand to the compositor.
//!
//! Rules carried over from v2 (#563, #525, #516, #391):
//! - an unfocused app gets no key, and a key pressed before an app gained focus never reaches it (nor its release);
//! - raw-key consumers get press AND release: every key an app saw go down is released before it loses focus, on
//!   every kind of reclaim, and after an overflow of its own queue;
//! - Esc held `HOLD_ESC_MS` is the OS's, so a hung app cannot trap the user, and no app sees anything of such a hold:
//!   the press waits here until the key is let go (#880: an app that acts on the press closed or lost its input when the
//!   user only wanted it behind Home). A short Esc reaches the app as press and release together, at the release; an Esc
//!   within `ESC_QUIET_MS` of the app gaining focus is dropped;
//! - the key's origin stays below this layer: the wire `Key` has none, so no app can tell (or forge) a hand.
//!
//! **A held key repeats** (#881): a key that types, an arrow or Backspace, after `REPEAT_AFTER_MS` and then every
//! `REPEAT_EVERY_MS`, the newest one only. One REPEAT waits at a time: an app that is slower than that gets as many as
//! it takes, and nothing runs on after the release. Never Enter, Esc, Tab, a modifier or a badge key: a key that decides
//! something decides once. After `REPEAT_FOR_MS` it ends, so a key held down in a pocket does not keep an app busy.
//! While the kernel was held up nobody looked at the keyboard: that time does not count, or a tap would come twice.
//!
//! **AltGr and accents** (#881, `accents`): with the right Alt key a key types another character, and the app sees that as
//! `text` without `mods::ALT`, or the key would count as a shortcut. An accent types nothing: it waits for the app's next
//! key and goes onto that letter. A letter that does not take it comes as it is; any other key but a modifier, and the
//! loss of the focus, drops the accent. A key without a character of its own there is with Alt what it always was.
//!
//! The key layout (matrix code to HID usage and text) is data the badge hardware defines; `Keymap` is its seam and
//! `PassThrough` the placeholder that names keys `0xF000 + code` until that table exists.
use crate::accents::{is_accent, with_accent};
use crate::input::{KeyEvent, Raw};
use lichen_abi::svc::input::{mods, Event, Key, KeyAction, Reply, Request};

/// Esc held this long is reclaimed by the OS.
pub const HOLD_ESC_MS: u32 = 2000;
/// An Esc this soon after an app gained focus is dropped (the press that opened the app).
pub const ESC_QUIET_MS: u32 = 700;
/// A key held this long repeats...
pub const REPEAT_AFTER_MS: u32 = 500;
/// ...this often, when the app keeps up...
pub const REPEAT_EVERY_MS: u32 = 50;
/// ...for this long: less than the shortest screen timeout that Settings has (15 s), so nothing goes on in the dark.
pub const REPEAT_FOR_MS: u32 = 14_000;
/// Two polls further apart than this: the kernel was held up.
const STALL_MS: u32 = 100;
/// The right Alt key in `Mapped::modifier`, beside `mods::ALT`. Never on the wire, whose decoder refuses bits it does not know.
pub const ALTGR: u16 = 1 << 15;
const _: () = assert!(ALTGR & mods::ALL == 0);
/// HID usage of Escape (page 7).
pub const HID_ESC: u16 = 0x29;
const HID_BACKSPACE: u16 = 0x2A;
/// Right, Left, Down, Up.
const HID_ARROWS: core::ops::RangeInclusive<u16> = 0x4F..=0x52;

/// What a matrix key means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapped {
    /// HID usage id, or 0xF000 and up for a badge key without one.
    pub code: u16,
    /// The Unicode scalar the key types, 0 for none.
    pub text: u32,
    /// What it types under Shift, 0 for the same as `text`.
    pub shifted: u32,
    /// The `mods` bit this key holds while down (and `ALTGR`), 0 for a plain key.
    pub modifier: u16,
}

impl Mapped {
    /// What it types with `held` modifiers down.
    fn typed(&self, held: u16) -> u32 {
        if held & mods::SHIFT != 0 && self.shifted != 0 {
            self.shifted
        } else {
            self.text
        }
    }
    fn repeats(&self) -> bool {
        self.text != 0 || self.code == HID_BACKSPACE || HID_ARROWS.contains(&self.code)
    }
}

pub trait Keymap {
    /// `code` is the chip's key number 1..=80.
    fn map(&self, code: u8) -> Mapped;
    /// What the key that types `plain` types with AltGr (`shift`: and Shift), if it has a character there. A combining one
    /// is an accent for the letter that follows.
    fn third(&self, _plain: char, _shift: bool) -> Option<char> {
        None
    }
}

/// The placeholder layout: key `n` is usage `0xF000 + n`, typing nothing.
pub struct PassThrough;
impl Keymap for PassThrough {
    fn map(&self, code: u8) -> Mapped {
        Mapped { code: 0xF000 + code as u16, text: 0, shifted: 0, modifier: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The client table is full.
    Full,
    /// That id is connected already.
    Exists,
    /// No such connection.
    NoClient,
}

/// A client id: the connection's, as the compositor names it.
pub type ClientId = u32;

struct Client {
    id: ClientId,
    /// The app asked for focus (and has not given it up).
    wants: bool,
    focused: bool,
    /// The focus state the client has been told (a FOCUS_GAINED / FOCUS_LOST queued for it, or a granted reply). Differs
    /// from `focused` while an event is owed because the queue was full: `next_event` pays it once the queue drains.
    announced: bool,
    gained_ms: u32,
    q: [Option<Event>; QUEUE],
    head: usize,
    len: usize,
    /// Chip codes whose press this client has been queued and whose release it has not.
    down: u128,
    /// The press of an Esc that is still down: the client's only when it is let go before `HOLD_ESC_MS`.
    esc: Option<Key>,
    /// The accent typed last, which waits for its letter.
    accent: Option<char>,
    /// The queue lost an event: when it drains, every key still down is released.
    resync: bool,
    /// Events waited since the last signal.
    signal: bool,
    /// What the glue attached (the IPC connection's number), handed back with `take_ready_tagged`.
    tag: u8,
    dropped: u32,
}

/// Events held per client. Focus events and keys share it.
pub const QUEUE: usize = 16;

impl Client {
    fn new(id: ClientId) -> Client {
        Client {
            id,
            wants: false,
            focused: false,
            announced: false,
            gained_ms: 0,
            q: [None; QUEUE],
            head: 0,
            len: 0,
            down: 0,
            esc: None,
            accent: None,
            resync: false,
            signal: false,
            tag: 0,
            dropped: 0,
        }
    }
    /// False when the queue was full: the event is lost and the client resynchronises when it drains.
    fn push(&mut self, e: Event) -> bool {
        if self.len == QUEUE {
            self.dropped = self.dropped.saturating_add(1);
            self.resync = true;
            return false;
        }
        self.q[(self.head + self.len) % QUEUE] = Some(e);
        self.len += 1;
        self.signal = true;
        true
    }
    /// Tell the client its focus changed, if it has not been told; a full queue leaves it owed (sticky, not droppable).
    fn tell_focus(&mut self) {
        if self.announced == self.focused {
            return;
        }
        let e = if self.focused { Event::FocusGained } else { Event::FocusLost };
        if self.push(e) {
            self.announced = self.focused;
        } else {
            self.signal = true;
        }
    }
    /// What a press of `m` types with `held` modifiers down, and the modifiers the app is told of.
    fn types(&mut self, keymap: &impl Keymap, m: &Mapped, held: u16) -> (u32, u16) {
        let mods = held & mods::ALL;
        if m.modifier != 0 {
            // Shift between an accent and its letter
            return (0, mods);
        }
        let accent = self.accent.take();
        let own = if held & ALTGR != 0 { char::from_u32(m.text) } else { None };
        let Some(third) = own.and_then(|c| keymap.third(c, held & mods::SHIFT != 0)) else {
            let plain = m.typed(held);
            let made = accent.and_then(|a| with_accent(char::from_u32(plain)?, a));
            return (made.map_or(plain, u32::from), mods);
        };
        // AltGr has chosen the character: for the app it is no Alt
        let mods = mods & !mods::ALT;
        if is_accent(third) {
            self.accent = Some(third);
            return (0, mods);
        }
        (third.into(), mods)
    }
    fn pop(&mut self) -> Option<Event> {
        if self.len == 0 {
            return None;
        }
        let e = self.q[self.head].take();
        self.head = (self.head + 1) % QUEUE;
        self.len -= 1;
        e
    }
}

/// What a `poll` asks of the glue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Esc has been held `HOLD_ESC_MS`: the compositor takes focus back to the shell. Once per hold.
    pub reclaim: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Keys with no focused client to take them.
    pub unfocused: u32,
    /// Touch events (the protocol has none yet).
    pub touch: u32,
    pub dropped: u32,
}

pub struct InputSvc<K: Keymap, const C: usize> {
    keymap: K,
    clients: [Option<Client>; C],
    /// Chip codes down now, as the keyboard reported them, for modifier state.
    held: u128,
    esc_since: Option<u32>,
    esc_fired: bool,
    again: Option<Again>,
    /// When somebody last looked at the keyboard for `again`.
    polled: u32,
    unfocused: u32,
    touch: u32,
}

/// The key that repeats while it is held: its chip code, when it was pressed and when the next REPEAT is due.
#[derive(Clone, Copy)]
struct Again {
    code: u8,
    since: u32,
    due: u32,
    /// The character that AltGr or an accent made of the press: it stays, whatever is let go meanwhile. 0: what the key
    /// types with the modifiers of the moment.
    made: u32,
}

impl<K: Keymap, const C: usize> InputSvc<K, C> {
    pub fn new(keymap: K) -> Self {
        Self {
            keymap,
            clients: [const { None }; C],
            held: 0,
            esc_since: None,
            esc_fired: false,
            again: None,
            polled: 0,
            unfocused: 0,
            touch: 0,
        }
    }

    pub fn connect(&mut self, id: ClientId) -> Result<(), Error> {
        self.connect_tagged(id, 0)
    }

    /// As `connect`, with a tag the glue wants back when the client is signalled (its connection number).
    pub fn connect_tagged(&mut self, id: ClientId, tag: u8) -> Result<(), Error> {
        if self.slot(id).is_some() {
            return Err(Error::Exists);
        }
        let free = self.clients.iter_mut().find(|c| c.is_none()).ok_or(Error::Full)?;
        let mut c = Client::new(id);
        c.tag = tag;
        *free = Some(c);
        Ok(())
    }

    /// Clients connected now: the glue runs the keyboard while there is at least one.
    pub fn clients(&self) -> usize {
        self.clients.iter().flatten().count()
    }

    /// Re-tag a connected client (a new connection of the same process).
    pub fn set_tag(&mut self, id: ClientId, tag: u8) {
        if let Some(c) = self.slot(id) {
            c.tag = tag;
        }
    }

    /// The connection ended (`Services::closed`): its queue and focus go with it.
    pub fn closed(&mut self, id: ClientId) {
        if let Some(c) = self.clients.iter_mut().find(|c| c.as_ref().is_some_and(|c| c.id == id)) {
            *c = None;
        }
    }

    /// The tag `connect_tagged` gave `id`, if it is connected.
    pub fn tag(&self, id: ClientId) -> Option<u8> {
        self.clients.iter().flatten().find(|c| c.id == id).map(|c| c.tag)
    }

    /// Forget the keyboard's state (keys down, a running Esc hold) after releases were lost (the keyboard stopped, or its
    /// event queue overflowed): every client is told its keys are up, so nothing stays held.
    pub fn reset_keys(&mut self) {
        for c in self.clients.iter_mut().flatten() {
            release_all(c, &self.keymap);
        }
        self.held = 0;
        self.esc_since = None;
        self.esc_fired = false;
        self.again = None;
    }

    pub fn stats(&self) -> Stats {
        let dropped = self.clients.iter().flatten().map(|c| c.dropped).fold(0u32, |a, b| a.saturating_add(b));
        Stats { unfocused: self.unfocused, touch: self.touch, dropped }
    }

    fn slot(&mut self, id: ClientId) -> Option<&mut Client> {
        self.clients.iter_mut().flatten().find(|c| c.id == id)
    }

    /// One IPC request from `id`.
    pub fn request(&mut self, id: ClientId, r: Request, now_ms: u32, owner: Option<ClientId>) -> Result<Reply, Error> {
        self.sync(now_ms, owner);
        let keymap = &self.keymap;
        let c = self.clients.iter_mut().flatten().find(|c| c.id == id).ok_or(Error::NoClient)?;
        Ok(match r {
            Request::Focus => {
                c.wants = true;
                if owner == Some(id) && !c.focused {
                    // Granted now: the reply says so, no FOCUS_GAINED follows.
                    c.focused = true;
                    c.announced = true;
                    c.gained_ms = now_ms;
                }
                Reply::Focus { granted: c.focused }
            }
            Request::Unfocus => {
                c.wants = false;
                c.focused = false;
                c.announced = false;
                release_all(c, keymap);
                Reply::Unfocused
            }
            Request::NextEvent => Reply::Next(next_event(c, keymap)),
        })
    }

    /// The next client whose queue went from empty to waiting: the glue signals its notification bit.
    pub fn take_ready(&mut self) -> Option<ClientId> {
        self.take_ready_tagged().map(|(id, _)| id)
    }

    /// As `take_ready`, with the client's tag.
    pub fn take_ready_tagged(&mut self) -> Option<(ClientId, u8)> {
        self.clients.iter_mut().flatten().find(|c| c.signal).map(|c| {
            c.signal = false;
            (c.id, c.tag)
        })
    }

    /// Focus changes, the hold-Esc timer and a held key, from the serve pass.
    pub fn poll(&mut self, now_ms: u32, owner: Option<ClientId>) -> Outcome {
        self.sync(now_ms, owner);
        self.repeat(now_ms);
        let held_long = self.esc_since.is_some_and(|t| now_ms.wrapping_sub(t) >= HOLD_ESC_MS);
        let reclaim = held_long && !self.esc_fired;
        self.esc_fired |= reclaim;
        if reclaim {
            // the hold is the OS's: Home itself, when it had the keys, gets no Esc at the release either
            self.clients.iter_mut().flatten().for_each(|c| c.esc = None);
        }
        Outcome { reclaim }
    }

    /// The next REPEAT of the held key when it is due and the app has taken everything before it.
    fn repeat(&mut self, now_ms: u32) {
        let gap = now_ms.wrapping_sub(core::mem::replace(&mut self.polled, now_ms));
        let Some(a) = &mut self.again else { return };
        if gap > STALL_MS {
            a.due = a.due.wrapping_add(gap);
        }
        let a = *a;
        if (now_ms.wrapping_sub(a.due) as i32) < 0 {
            return;
        }
        let (m, held, bit) = (self.keymap.map(a.code), self.modifiers(), 1u128 << (a.code - 1));
        // only who saw it go down; after a change of focus that is nobody
        let c = self.clients.iter_mut().flatten().find(|c| c.focused && c.announced && c.down & bit != 0);
        let Some(c) = c.filter(|_| now_ms.wrapping_sub(a.since) < REPEAT_FOR_MS) else {
            self.again = None;
            return;
        };
        if c.len == 0 && !c.resync {
            let time_us = now_ms as u64 * 1000;
            let mods = held & mods::ALL;
            let (text, mods) = if a.made != 0 { (a.made, mods & !mods::ALT) } else { (m.typed(held), mods) };
            c.push(Event::Key(Key { code: m.code, mods, action: KeyAction::Repeat, text, time_us }));
            self.again = Some(Again { due: now_ms.wrapping_add(REPEAT_EVERY_MS), ..a });
        }
    }

    /// One raw event from the keyboard driver.
    pub fn feed(&mut self, e: Raw, now_ms: u32, owner: Option<ClientId>) {
        match e {
            Raw::Key(k) => self.key(k, now_ms, owner),
            Raw::Touch(_) => self.touch = self.touch.saturating_add(1),
        }
    }

    /// An edge the kernel has used itself (the press that refuses at its question): the keys down and the Esc hold go on
    /// with it, so an Esc kept down from there still goes Home, but no client gets it, nor the release that follows.
    pub fn feed_used(&mut self, e: Raw, now_ms: u32, owner: Option<ClientId>) {
        self.sync(now_ms, owner);
        if let Raw::Key(k) = e {
            self.track(k);
        }
    }

    /// Losers first (they get their releases and FOCUS_LOST), then the gainer (FOCUS_GAINED).
    fn sync(&mut self, now_ms: u32, owner: Option<ClientId>) {
        for c in self.clients.iter_mut().flatten() {
            if c.focused && (!c.wants || owner != Some(c.id)) {
                release_all(c, &self.keymap);
                c.focused = false;
                c.tell_focus();
            }
        }
        for c in self.clients.iter_mut().flatten() {
            if !c.focused && c.wants && owner == Some(c.id) {
                c.focused = true;
                c.gained_ms = now_ms;
                c.tell_focus();
            }
        }
    }

    /// The modifiers that are down: `mods`, and `ALTGR`.
    fn modifiers(&self) -> u16 {
        (1..=80u8).filter(|c| self.held >> (c - 1) & 1 != 0).fold(0, |m, c| m | self.keymap.map(c).modifier)
    }

    /// What an edge does to the keyboard's own state: what the key means, its bit, and whether it was down already. None
    /// for a code the chip does not have.
    fn track(&mut self, k: KeyEvent) -> Option<(Mapped, u128, bool)> {
        if k.code == 0 || k.code > 80 {
            return None;
        }
        let bit = 1u128 << (k.code - 1);
        let was_down = self.held & bit != 0;
        self.held = if k.pressed { self.held | bit } else { self.held & !bit };
        let m = self.keymap.map(k.code);
        // the newest key repeats, a modifier changes only what it types
        if m.modifier == 0 && (k.pressed || self.again.is_some_and(|a| a.code == k.code)) {
            self.again = None;
        }
        if m.code == HID_ESC {
            self.esc_since = if k.pressed { self.esc_since.or(Some(k.t_ms)) } else { None };
            self.esc_fired &= k.pressed;
        }
        Some((m, bit, was_down))
    }

    fn key(&mut self, k: KeyEvent, now_ms: u32, owner: Option<ClientId>) {
        self.sync(now_ms, owner);
        let Some((m, bit, was_down)) = self.track(k) else { return };
        let held = self.modifiers();
        let mods = held & mods::ALL;
        let Some(c) = self.clients.iter_mut().flatten().find(|c| c.focused && c.announced) else {
            self.unfocused = self.unfocused.saturating_add(1);
            return;
        };
        if m.code == HID_ESC {
            c.accent = None;
            let edge = |action| Key { code: m.code, mods, action, text: 0, time_us: k.t_ms as u64 * 1000 };
            if k.pressed {
                // The press that opened the app is not the app's.
                // (A press stamped before the gain was fed late: it is the opening one too.)
                let opening = (k.t_ms.wrapping_sub(c.gained_ms) as i32) < ESC_QUIET_MS as i32;
                if !was_down && !opening {
                    c.esc = Some(edge(KeyAction::Down));
                }
            } else if let Some(press) = c.esc.take() {
                // As below: a press the queue lost was never seen, a release it lost stays owed.
                if c.push(Event::Key(press)) && !c.push(Event::Key(edge(KeyAction::Up))) {
                    c.down |= bit;
                }
            }
            return;
        }
        let action = match (k.pressed, c.down & bit != 0) {
            (true, true) => KeyAction::Repeat,
            (true, false) => KeyAction::Down,
            // A release for a key this app never saw go down (pressed before it gained focus, or dropped above).
            (false, false) => return,
            (false, true) => KeyAction::Up,
        };
        let (text, mods) = if k.pressed && !was_down { c.types(&self.keymap, &m, held) } else { (0, mods) };
        let queued = c.push(Event::Key(Key { code: m.code, mods, action, text, time_us: k.t_ms as u64 * 1000 }));
        // A press the queue lost was never seen (its release is dropped too); a release it lost stays owed, and the
        // resync at the next drain pays it.
        if queued {
            c.down = if k.pressed { c.down | bit } else { c.down & !bit };
            // an accent that is held stays one accent
            if k.pressed && m.repeats() && c.accent.is_none() {
                let (code, since) = (k.code, k.t_ms);
                let made = if text == m.typed(held) { 0 } else { text };
                self.again = Some(Again { code, since, due: since.wrapping_add(REPEAT_AFTER_MS), made });
                self.polled = now_ms;
            }
        }
    }
}

/// Every key the client saw go down is released, so no consumer keeps one held across a focus change. An Esc still down
/// was not seen and never will be.
fn release_all<K: Keymap>(c: &mut Client, keymap: &K) {
    (c.esc, c.accent) = (None, None);
    let mut d = c.down;
    while d != 0 {
        let n = d.trailing_zeros() as u8;
        d &= d - 1;
        let m = keymap.map(n + 1);
        // A release the full queue drops stays owed: the bit stays set and the resync pays it.
        if c.push(Event::Key(Key { code: m.code, mods: 0, action: KeyAction::Up, text: 0, time_us: 0 })) {
            c.down &= !(1u128 << n);
        }
    }
}

/// The queue's next event; once it is empty after an overflow, a release for each key still down.
fn next_event<K: Keymap>(c: &mut Client, keymap: &K) -> Option<Event> {
    if let Some(e) = c.pop() {
        return Some(e);
    }
    if c.resync && c.down == 0 {
        c.resync = false;
    }
    if !c.resync {
        // Releases first, then the focus change the full queue could not take.
        if c.announced == c.focused {
            return None;
        }
        c.announced = c.focused;
        return Some(if c.focused { Event::FocusGained } else { Event::FocusLost });
    }
    let n = c.down.trailing_zeros() as u8;
    c.down &= c.down - 1;
    let m = keymap.map(n + 1);
    Some(Event::Key(Key { code: m.code, mods: 0, action: KeyAction::Up, text: 0, time_us: 0 }))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::input::Origin;
    use std::vec::Vec;

    const A: ClientId = 1;
    const B: ClientId = 2;

    /// Key 1 is Esc, key 2 is Shift, key 3 types 'a', key 4 is Left.
    struct Map;
    impl Keymap for Map {
        fn map(&self, code: u8) -> Mapped {
            match code {
                1 => Mapped { code: HID_ESC, text: 0, shifted: 0, modifier: 0 },
                2 => Mapped { code: 0xE1, text: 0, shifted: 0, modifier: mods::SHIFT },
                3 => Mapped { code: 0x04, text: 'a' as u32, shifted: 'A' as u32, modifier: 0 },
                4 => Mapped { code: 0x50, text: 0, shifted: 0, modifier: 0 },
                n => Mapped { code: 0xF000 + n as u16, text: 0, shifted: 0, modifier: 0 },
            }
        }
    }

    fn k(code: u8, pressed: bool, t_ms: u32) -> Raw {
        Raw::Key(KeyEvent { code, pressed, origin: Origin::Hand, t_ms })
    }

    fn svc() -> InputSvc<Map, 4> {
        let mut s = InputSvc::new(Map);
        s.connect(A).unwrap();
        s.connect(B).unwrap();
        s
    }

    /// Everything waiting for `id`.
    fn pull(s: &mut InputSvc<Map, 4>, id: ClientId, owner: Option<ClientId>) -> Vec<Event> {
        let mut v = Vec::new();
        while let Ok(Reply::Next(Some(e))) = s.request(id, Request::NextEvent, 0, owner) {
            v.push(e);
        }
        v
    }

    fn keys(v: &[Event]) -> Vec<(u16, KeyAction)> {
        v.iter().filter_map(|e| if let Event::Key(k) = e { Some((k.code, k.action)) } else { None }).collect()
    }

    fn focus(s: &mut InputSvc<Map, 4>, id: ClientId, owner: Option<ClientId>) {
        s.request(id, Request::Focus, 0, owner).unwrap();
    }

    #[test]
    fn an_unfocused_app_receives_no_events() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        s.feed(k(3, false, 1010), 1010, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(0x04, KeyAction::Down), (0x04, KeyAction::Up)]);
        assert_eq!(pull(&mut s, B, Some(A)), []);
    }

    #[test]
    fn an_app_that_never_asked_for_focus_gets_nothing_even_as_owner() {
        let mut s = svc();
        s.feed(k(3, true, 1000), 1000, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), []);
        assert_eq!(s.stats().unfocused, 1);
    }

    #[test]
    fn no_owner_means_no_delivery() {
        let mut s = svc();
        focus(&mut s, A, None);
        s.feed(k(3, true, 1000), 1000, None);
        assert_eq!(pull(&mut s, A, None), []);
    }

    #[test]
    fn focus_is_granted_only_to_the_compositors_owner_and_gained_later_otherwise() {
        let mut s = svc();
        assert_eq!(s.request(A, Request::Focus, 0, Some(B)), Ok(Reply::Focus { granted: false }));
        assert_eq!(s.request(B, Request::Focus, 0, Some(B)), Ok(Reply::Focus { granted: true }));
        assert_eq!(pull(&mut s, B, Some(B)), [], "an immediate grant queues no FOCUS_GAINED");
        s.poll(50, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), [Event::FocusGained]);
        assert_eq!(pull(&mut s, B, Some(A)), [Event::FocusLost]);
    }

    #[test]
    fn a_focus_change_releases_what_the_loser_held_and_the_gainer_never_sees_it() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(3, true, 100), 100, Some(A));
        s.poll(200, Some(B));
        let a = pull(&mut s, A, Some(B));
        assert_eq!(keys(&a), [(0x04, KeyAction::Down), (0x04, KeyAction::Up)]);
        assert_eq!(a.last(), Some(&Event::FocusLost));
        // the key goes up later: B never saw it go down
        s.feed(k(3, false, 300), 300, Some(B));
        assert_eq!(pull(&mut s, B, Some(B)), [Event::FocusGained]);
    }

    #[test]
    fn modifiers_and_text_travel_with_the_key() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(2, true, 1000), 1000, Some(A));
        s.feed(k(3, true, 1010), 1010, Some(A));
        let v = pull(&mut s, A, Some(A));
        let Event::Key(last) = v[1] else { panic!("{v:?}") };
        assert_eq!((last.mods, last.text), (mods::SHIFT, 'A' as u32));
        assert_eq!(last.time_us, 1_010_000);
    }

    /// The REPEATs and other keys that come while the clock runs from `from` to `to` in steps of 10 ms, as (key, action,
    /// text, millisecond), with an app that takes its events every `every` ms.
    fn run(s: &mut InputSvc<Map, 4>, from: u32, to: u32, every: u32) -> Vec<(u16, KeyAction, u32, u32)> {
        let mut v = Vec::new();
        for now in (from..=to).step_by(10) {
            s.poll(now, Some(A));
            if (now - from).is_multiple_of(every) {
                for e in pull(s, A, Some(A)) {
                    let Event::Key(k) = e else { continue };
                    v.push((k.code, k.action, k.text, now));
                }
            }
        }
        v
    }

    #[test]
    fn a_held_key_repeats_what_it_types_until_it_is_let_go() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        assert_eq!(run(&mut s, 1000, 1490, 10), [(0x04, KeyAction::Down, 'a' as u32, 1000)]);
        let v = run(&mut s, 1500, 1600, 10);
        assert_eq!(v, [1500, 1550, 1600].map(|t| (0x04, KeyAction::Repeat, 'a' as u32, t)));
        // Shift changes what it types, not that it repeats
        s.feed(k(2, true, 1610), 1610, Some(A));
        assert_eq!(run(&mut s, 1610, 1650, 10).last(), Some(&(0x04, KeyAction::Repeat, 'A' as u32, 1650)));
        s.feed(k(3, false, 1660), 1660, Some(A));
        assert_eq!(run(&mut s, 1660, 3000, 10), [(0x04, KeyAction::Up, 0, 1660)]);
    }

    #[test]
    fn a_slow_app_gets_one_repeat_at_a_time_and_none_after_the_release() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        // it takes its events every 300 ms
        let v = run(&mut s, 1000, 2500, 300);
        assert_eq!(v.iter().map(|e| e.3).collect::<Vec<_>>(), [1000, 1600, 1900, 2200, 2500]);
        s.poll(2560, Some(A));
        s.feed(k(3, false, 2600), 2600, Some(A));
        s.poll(4000, Some(A));
        let v = keys(&pull(&mut s, A, Some(A)));
        assert_eq!(v, [(0x04, KeyAction::Repeat), (0x04, KeyAction::Up)]);
    }

    #[test]
    fn the_newest_key_repeats_and_an_older_one_does_not_come_back() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        let brief = |v: Vec<(u16, KeyAction, u32, u32)>| v.into_iter().map(|e| (e.0, e.1, e.3)).collect::<Vec<_>>();
        use KeyAction::{Down, Repeat, Up};
        s.feed(k(3, true, 1000), 1000, Some(A));
        run(&mut s, 1000, 1500, 10);
        s.feed(k(4, true, 1510), 1510, Some(A));
        assert_eq!(
            brief(run(&mut s, 1510, 2060, 10)),
            [(0x50, Down, 1510), (0x50, Repeat, 2010), (0x50, Repeat, 2060)]
        );
        s.feed(k(4, false, 2070), 2070, Some(A));
        assert_eq!(brief(run(&mut s, 2070, 3000, 10)), [(0x50, Up, 2070)], "key 3 is still down");
        // a key that does not repeat ends it as well, the release of another one does not
        s.feed(k(4, true, 3010), 3010, Some(A));
        run(&mut s, 3010, 3500, 10);
        s.feed(k(5, true, 3510), 3510, Some(A));
        assert_eq!(brief(run(&mut s, 3510, 5000, 10)), [(0xF005, Down, 3510)]);
        s.feed(k(4, false, 5010), 5010, Some(A));
        s.feed(k(4, true, 5020), 5020, Some(A));
        s.feed(k(5, false, 5100), 5100, Some(A));
        assert_eq!(brief(run(&mut s, 5110, 5520, 10)).last(), Some(&(0x50, Repeat, 5520)));
    }

    #[test]
    fn a_change_of_focus_and_lost_releases_end_the_repeats() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        run(&mut s, 1000, 1500, 10);
        for now in (1510..3000).step_by(10) {
            s.poll(now, Some(B));
        }
        assert_eq!(pull(&mut s, B, Some(B)), [Event::FocusGained]);
        assert_eq!(keys(&pull(&mut s, A, Some(B))), [(0x04, KeyAction::Up)]);
        // back at A, the key still down: it was let go there, so nothing repeats
        assert!(run(&mut s, 3000, 4000, 10).is_empty());
        s.feed(k(3, false, 4000), 4000, Some(A));
        s.feed(k(3, true, 4100), 4100, Some(A));
        run(&mut s, 4100, 4200, 10);
        s.reset_keys();
        assert!(run(&mut s, 4210, 5000, 10).iter().all(|e| e.1 == KeyAction::Up));
    }

    #[test]
    fn a_tap_during_a_long_pass_of_the_kernel_counts_once() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.poll(990, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        assert_eq!(run(&mut s, 1000, 1010, 10).len(), 1);
        // the next pass comes after 700 ms, and the driver has the release two passes later
        assert!(run(&mut s, 1710, 1730, 10).is_empty());
        s.feed(k(3, false, 1740), 1740, Some(A));
        assert_eq!(run(&mut s, 1740, 3000, 10), [(0x04, KeyAction::Up, 0, 1740)]);
        // a key that is really held goes on, later by what was lost
        s.feed(k(3, true, 4000), 4000, Some(A));
        run(&mut s, 4000, 4100, 10);
        assert_eq!(run(&mut s, 4800, 5300, 10).first().map(|e| (e.1, e.3)), Some((KeyAction::Repeat, 5200)));
    }

    #[test]
    fn a_key_that_stays_down_for_ever_stops_repeating() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        let v = run(&mut s, 1000, 1000 + 2 * REPEAT_FOR_MS, 10);
        assert_eq!(v.last().map(|e| e.3), Some(1000 + REPEAT_FOR_MS - REPEAT_EVERY_MS));
        assert_eq!(v.len() as u32, 1 + (REPEAT_FOR_MS - REPEAT_AFTER_MS) / REPEAT_EVERY_MS);
    }

    #[test]
    fn on_the_badge_letters_arrows_and_backspace_repeat_and_what_decides_does_not() {
        use crate::keymap::Badge;
        let yes = (1..=80u8).filter(|c| Badge.map(*c).repeats()).map(|c| Badge.map(c).code).collect::<Vec<_>>();
        assert!([0x2A, 0x2C, 0x04, 0x1D, 0x27, 0x4F, 0x50, 0x51, 0x52].iter().all(|c| yes.contains(c)), "{yes:x?}");
        // Enter, Esc, Tab, the modifiers, Fn and the shape keys, the positions without a key
        assert!(yes.iter().all(|c| ![0x28, 0x29, 0x2B].contains(c) && !(0xE0..=0xE7).contains(c) && *c < 0xF000));
        assert_eq!(
            yes.len(),
            26 + 10 + 11 + 3 + 4 + 1,
            "letters, digits, signs, the space bar's three, arrows, Backspace"
        );
    }

    #[test]
    fn a_key_the_kernel_used_does_not_repeat() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed_used(k(3, true, 1000), 1000, Some(A));
        assert!(run(&mut s, 1000, 3000, 10).is_empty());
    }

    #[test]
    fn unfocus_releases_the_held_keys_and_stops_delivery() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        assert_eq!(s.request(A, Request::Unfocus, 1001, Some(A)), Ok(Reply::Unfocused));
        s.feed(k(3, false, 1002), 1002, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(0x04, KeyAction::Down), (0x04, KeyAction::Up)]);
    }

    #[test]
    fn overflow_ends_with_a_release_for_every_key_still_down() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(5, true, 0), 0, Some(A));
        for i in 0..QUEUE as u32 + 4 {
            s.feed(k(6, i % 2 == 0, i), i, Some(A));
        }
        assert!(s.stats().dropped > 0);
        let v = keys(&pull(&mut s, A, Some(A)));
        let downs = v.iter().filter(|e| e.1 == KeyAction::Down).count();
        let ups = v.iter().filter(|e| e.1 == KeyAction::Up).count();
        assert_eq!(downs, ups, "balanced: {v:?}");
    }

    #[test]
    fn a_short_esc_reaches_the_app_and_a_long_one_is_reclaimed_once() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(1, true, 5000), 5000, Some(A));
        assert!(!s.poll(5100, Some(A)).reclaim);
        assert_eq!(pull(&mut s, A, Some(A)), [], "not yet: it may become a hold");
        assert_eq!(s.take_ready(), None, "and nothing to wake the app for");
        s.feed(k(1, false, 5200), 5200, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(HID_ESC, KeyAction::Down), (HID_ESC, KeyAction::Up)]);
        s.feed(k(1, true, 9000), 9000, Some(A));
        assert!(!s.poll(10_999, Some(A)).reclaim);
        assert!(s.poll(11_000, Some(A)).reclaim);
        assert!(!s.poll(11_500, Some(A)).reclaim, "once per hold");
        s.feed(k(1, false, 12_000), 12_000, Some(A));
        s.feed(k(1, true, 13_000), 13_000, Some(A));
        assert!(s.poll(15_000, Some(A)).reclaim, "a new hold");
    }

    #[test]
    fn an_esc_right_after_the_app_opened_is_dropped_with_its_release() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(1, true, 300), 300, Some(A));
        s.feed(k(1, false, 400), 400, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), []);
        s.feed(k(1, true, 800), 800, Some(A));
        s.feed(k(1, false, 900), 900, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(HID_ESC, KeyAction::Down), (HID_ESC, KeyAction::Up)]);
    }

    #[test]
    fn a_held_esc_never_reaches_the_app_that_goes_behind_nor_the_one_that_comes() {
        // #880, seen on the badge: the calculator took the press of the hold as "clear" or "quit"
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(1, true, 5000), 5000, Some(A));
        assert!(s.poll(7000, Some(A)).reclaim);
        s.poll(7001, Some(B)); // the shell has the screen
        s.feed(k(1, false, 7600), 7600, Some(B));
        assert_eq!(pull(&mut s, A, Some(B)), [Event::FocusLost]);
        assert_eq!(pull(&mut s, B, Some(B)), [Event::FocusGained]);
        // and Home, held with nothing in front of it, keeps the focus and sees nothing either
        s.feed(k(1, true, 9000), 9000, Some(B));
        assert!(s.poll(11_000, Some(B)).reclaim);
        s.feed(k(1, false, 11_500), 11_500, Some(B));
        assert_eq!(pull(&mut s, B, Some(B)), []);
    }

    #[test]
    fn an_esc_the_kernel_used_is_no_apps_but_still_goes_home_when_it_stays_down() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed_used(k(1, true, 5000), 5000, Some(A));
        s.feed(k(1, false, 5100), 5100, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), [], "neither the press nor the release");
        s.feed_used(k(1, true, 6000), 6000, Some(A));
        assert!(s.poll(8000, Some(A)).reclaim, "kept down: Home");
        s.feed(k(1, false, 8500), 8500, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), []);
        // the next one is the app's again
        s.feed(k(1, true, 20_000), 20_000, Some(A));
        s.feed(k(1, false, 20_100), 20_100, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(HID_ESC, KeyAction::Down), (HID_ESC, KeyAction::Up)]);
    }

    #[test]
    fn an_esc_that_was_down_over_a_focus_change_is_nobodys() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(1, true, 5000), 5000, Some(A));
        s.poll(5100, Some(B));
        s.poll(5200, Some(A)); // back again while the key is still down
        s.feed(k(1, false, 5300), 5300, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), []);
        assert_eq!(keys(&pull(&mut s, B, Some(A))), []);
    }

    #[test]
    fn a_short_esc_keeps_the_time_and_the_modifiers_of_its_press() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(2, true, 1000), 1000, Some(A));
        s.feed(k(1, true, 1010), 1010, Some(A));
        s.feed(k(2, false, 1020), 1020, Some(A));
        s.feed(k(1, false, 1090), 1090, Some(A));
        let v = pull(&mut s, A, Some(A));
        let esc: Vec<_> = v.iter().filter_map(|e| if let Event::Key(k) = e { Some(*k) } else { None }).collect();
        let esc: Vec<_> = esc.iter().filter(|k| k.code == HID_ESC).map(|k| (k.action, k.mods, k.time_us)).collect();
        assert_eq!(esc, [(KeyAction::Down, mods::SHIFT, 1_010_000), (KeyAction::Up, 0, 1_090_000)]);
    }

    #[test]
    fn an_esc_whose_release_finds_the_queue_full_is_paid_after_the_drain() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(1, true, 900), 900, Some(A));
        // all but one place taken, and nothing left held
        fill(&mut s, QUEUE - 4, Some(A));
        s.feed(k(6, true, 1990), 1990, Some(A));
        s.feed(k(6, true, 1991), 1991, Some(A));
        s.feed(k(6, false, 1992), 1992, Some(A));
        s.feed(k(1, false, 1995), 1995, Some(A));
        let v = keys(&pull(&mut s, A, Some(A)));
        assert_eq!(v[QUEUE - 1..], [(HID_ESC, KeyAction::Down), (HID_ESC, KeyAction::Up)], "{v:?}");
    }

    #[test]
    fn a_closed_connection_is_gone_and_its_slot_reusable() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.closed(A);
        assert_eq!(s.request(A, Request::NextEvent, 0, Some(A)), Err(Error::NoClient));
        s.feed(k(3, true, 1000), 1000, Some(A));
        assert_eq!(s.stats().unfocused, 1);
        for id in 10..13 {
            s.connect(id).unwrap();
        }
        assert_eq!(s.connect(99), Err(Error::Full));
        assert_eq!(s.connect(10), Err(Error::Exists));
    }

    #[test]
    fn a_waiting_queue_is_signalled_once() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(k(3, true, 1000), 1000, Some(A));
        s.feed(k(3, false, 1010), 1010, Some(A));
        assert_eq!(s.take_ready(), Some(A));
        assert_eq!(s.take_ready(), None);
    }

    #[test]
    fn touch_is_counted_and_not_delivered() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.feed(Raw::Touch(crate::input::TouchEvent { x: 1, y: 2, pressed: true, t_ms: 0 }), 0, Some(A));
        assert_eq!((s.stats().touch, pull(&mut s, A, Some(A))), (1, Vec::new()));
    }

    #[test]
    fn a_hold_esc_takes_the_keys_from_a_hung_app_back_to_the_shell_that_kept_asking() {
        // A is Home: it asked for focus and never gave the request up. B is the app Home launched.
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.poll(1000, Some(B)); // the compositor named B at the launch
        assert_eq!(pull(&mut s, A, Some(B)), [Event::FocusLost], "Home lost the keys to the child");
        // the user holds Esc; B (hung) never answers
        s.feed(k(1, true, 5000), 5000, Some(B));
        assert_eq!(s.poll(6900, Some(B)), Outcome { reclaim: false });
        assert_eq!(s.poll(7000, Some(B)), Outcome { reclaim: true }, "2 s: the OS acts, once");
        assert_eq!(s.poll(7100, Some(B)), Outcome { reclaim: false });
        // the glue asked the compositor; the owner is A now
        s.poll(7200, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), [Event::FocusGained]);
        s.feed(k(3, true, 7300), 7300, Some(A));
        s.feed(k(3, false, 7310), 7310, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(0x04, KeyAction::Down), (0x04, KeyAction::Up)]);
        let b = pull(&mut s, B, Some(A));
        assert!(b.contains(&Event::FocusLost) && !keys(&b).contains(&(0x04, KeyAction::Down)), "{b:?}");
        assert_eq!(keys(&b), [], "and B sees nothing of the hold");
    }

    #[test]
    fn a_shell_that_gave_its_focus_request_up_cannot_be_handed_the_keys() {
        // why Home keeps asking: Unfocus clears the request, and the owner moving back then reaches nobody
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.request(A, Request::Unfocus, 0, Some(A)).unwrap();
        s.poll(7200, Some(A));
        s.feed(k(3, true, 7300), 7300, Some(A));
        assert_eq!(pull(&mut s, A, Some(A)), []);
    }

    #[test]
    fn an_injected_key_reaches_the_app_but_is_not_a_hand() {
        assert!(Origin::Hand.is_hand() && !Origin::Injected.is_hand());
        let mut s = svc();
        focus(&mut s, A, Some(A));
        let e = KeyEvent { code: 3, pressed: true, origin: Origin::Injected, t_ms: 1000 };
        s.feed(Raw::Key(e), 1000, Some(A));
        assert_eq!(keys(&pull(&mut s, A, Some(A))), [(0x04, KeyAction::Down)]);
    }

    /// Alternating press and release of key 5 fills a client's queue.
    fn fill(s: &mut InputSvc<Map, 4>, n: usize, owner: Option<ClientId>) {
        for i in 0..n as u32 {
            s.feed(k(5, i % 2 == 0, 1000 + i), 1000 + i, owner);
        }
    }

    #[test]
    fn a_focus_loss_the_full_queue_could_not_take_is_paid_after_the_drain() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        fill(&mut s, QUEUE, Some(A));
        s.poll(2000, Some(B));
        let v = pull(&mut s, A, Some(B));
        assert_eq!(v.len(), QUEUE + 1);
        assert_eq!(v.last(), Some(&Event::FocusLost), "FOCUS_LOST arrives after the queued keys: {v:?}");
    }

    #[test]
    fn a_focus_gain_the_full_queue_could_not_take_is_paid_after_the_drain_and_keys_wait_for_it() {
        let mut s = svc();
        focus(&mut s, B, Some(B));
        focus(&mut s, A, Some(B));
        fill(&mut s, QUEUE - 4, Some(B));
        // Down, Repeat, Up: three more events and nothing left held, so B holds 15 and no release is owed at the loss
        s.feed(k(6, true, 1990), 1990, Some(B));
        s.feed(k(6, true, 1991), 1991, Some(B));
        s.feed(k(6, false, 1992), 1992, Some(B));
        s.poll(2000, Some(A)); // B's FOCUS_LOST takes the 16th place; A gains and is told
        s.poll(2001, Some(B)); // B gains again: its queue is full
        s.feed(k(5, true, 2002), 2002, Some(B));
        let v = pull(&mut s, B, Some(B));
        assert_eq!(v.last(), Some(&Event::FocusGained), "{v:?}");
        assert_eq!(v.iter().filter(|e| **e == Event::FocusLost).count(), 1);
        assert_eq!(keys(&v[QUEUE..]), [], "a key before the client was told it has focus is dropped");
        s.feed(k(5, false, 2003), 2003, Some(B));
        assert_eq!(pull(&mut s, B, Some(B)), [], "and its release is not owed");
    }

    #[test]
    fn a_loss_and_regain_while_the_queue_is_full_tells_the_client_nothing() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        fill(&mut s, QUEUE, Some(A));
        s.poll(2000, Some(B));
        s.poll(2001, Some(A));
        assert_eq!(
            pull(&mut s, A, Some(A)).iter().filter(|e| matches!(e, Event::FocusLost | Event::FocusGained)).count(),
            0
        );
    }

    #[test]
    fn an_opening_esc_fed_late_is_still_inside_the_quiet_window() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        s.poll(10_000, None);
        s.poll(10_100, Some(A)); // A gains at 10_100
        s.feed(k(1, true, 10_050), 10_200, Some(A)); // stamped before the gain, fed after it
        assert_eq!(keys(&pull(&mut s, A, Some(A))), []);
    }

    #[test]
    fn a_key_the_app_held_at_a_reclaim_is_released_and_the_next_owner_sees_nothing_of_it() {
        let mut s = svc();
        focus(&mut s, A, Some(A));
        focus(&mut s, B, Some(A));
        s.feed(k(3, true, 4900), 4900, Some(A));
        s.feed(k(1, true, 5000), 5000, Some(A));
        assert!(s.poll(7000, Some(A)).reclaim);
        s.poll(7001, Some(B));
        assert_eq!(keys(&pull(&mut s, A, Some(B))), [(0x04, KeyAction::Down), (0x04, KeyAction::Up)]);
        s.feed(k(3, false, 7050), 7050, Some(B));
        s.feed(k(1, false, 7100), 7100, Some(B));
        assert_eq!(pull(&mut s, B, Some(B)), [Event::FocusGained], "B never saw either go down");
    }

    #[test]
    fn with_the_badge_layout_hold_esc_reclaims_and_shift_types_capitals() {
        let mut s: InputSvc<crate::keymap::Badge, 2> = InputSvc::new(crate::keymap::Badge);
        s.connect(A).unwrap();
        s.request(A, Request::Focus, 0, Some(A)).unwrap();
        s.feed(k(0x01, true, 5000), 5000, Some(A));
        assert!(s.poll(7000, Some(A)).reclaim);
        s.feed(k(0x01, false, 7100), 7100, Some(A));
        s.feed(k(0x29, true, 8000), 8000, Some(A)); // left shift
        s.feed(k(0x16, true, 8010), 8010, Some(A)); // q
        let mut last = None;
        while let Ok(Reply::Next(Some(Event::Key(k)))) = s.request(A, Request::NextEvent, 0, Some(A)) {
            last = Some(k);
        }
        assert_eq!(last.map(|k| (k.text, k.mods)), Some(('Q' as u32, mods::SHIFT)));
    }

    /// The badge's own layout, with app A in front, and the chip's numbers of the keys these tests press.
    mod altgr {
        use super::*;
        use crate::keymap::Badge;

        const ALTGR_KEY: u8 = 0x44;
        const ALT: u8 = 0x3f;
        const SHIFT: u8 = 0x29;
        const QUOTE: u8 = 0x3a;
        const SLASH: u8 = 0x36;
        const E: u8 = 0x18;
        const N: u8 = 0x2f;

        struct Desk {
            s: InputSvc<Badge, 2>,
            t: u32,
            front: ClientId,
        }

        impl Desk {
            fn new() -> Desk {
                let mut s = InputSvc::new(Badge);
                for id in [A, B] {
                    s.connect(id).unwrap();
                    s.request(id, Request::Focus, 0, Some(A)).unwrap();
                }
                Desk { s, t: 1000, front: A }
            }
            fn edge(&mut self, code: u8, pressed: bool) {
                self.t += 10;
                self.s.feed(k(code, pressed, self.t), self.t, Some(self.front));
            }
            /// Press and let go, with `with` held around it.
            fn tap(&mut self, with: &[u8], code: u8) -> &mut Self {
                with.iter().for_each(|c| self.edge(*c, true));
                self.edge(code, true);
                self.edge(code, false);
                with.iter().rev().for_each(|c| self.edge(*c, false));
                self
            }
            fn events(&mut self) -> Vec<Key> {
                let mut v = Vec::new();
                while let Ok(Reply::Next(Some(e))) =
                    self.s.request(self.front, Request::NextEvent, self.t, Some(self.front))
                {
                    v.extend(if let Event::Key(k) = e { Some(k) } else { None });
                }
                v
            }
            /// What the app in front reads: the character and the modifiers of every press that types one.
            fn read(&mut self) -> Vec<(char, u16)> {
                let v = self.events();
                v.iter().filter(|k| k.text != 0).map(|k| (char::from_u32(k.text).unwrap(), k.mods)).collect()
            }
        }

        #[test]
        fn altgr_types_the_other_letter_and_is_no_alt_for_the_app() {
            let mut d = Desk::new();
            assert_eq!(d.tap(&[ALTGR_KEY], E).read(), [('é', 0)]);
            assert_eq!(d.tap(&[ALTGR_KEY, SHIFT], E).read(), [('É', mods::SHIFT)]);
            assert_eq!(d.tap(&[ALTGR_KEY], 0x10).read(), [('€', 0)]);
            // a key without a letter of its own there, and the left Alt key: as before
            assert_eq!(d.tap(&[ALTGR_KEY], 0x27).read(), [('k', mods::ALT)]);
            assert_eq!(d.tap(&[ALT], E).read(), [('e', mods::ALT)]);
            assert_eq!(d.tap(&[], E).read(), [('e', 0)]);
            // the key itself is what it was: an app that shows the keyboard sees it go down and up
            d.tap(&[], ALTGR_KEY);
            let v: Vec<_> = d.events().iter().map(|k| (k.code, k.action, k.mods, k.text)).collect();
            assert_eq!(v, [(0xE6, KeyAction::Down, mods::ALT, 0), (0xE6, KeyAction::Up, 0, 0)]);
        }

        #[test]
        fn an_accent_waits_for_its_letter() {
            let mut d = Desk::new();
            d.tap(&[ALTGR_KEY], QUOTE);
            let accent = d.events().into_iter().find(|k| k.code == 0x34 && k.action == KeyAction::Down).unwrap();
            assert_eq!((accent.text, accent.mods), (0, 0), "the app sees the key, and nothing to type");
            assert_eq!(d.tap(&[], N).tap(&[], N).read(), [('ń', 0), ('n', 0)], "it is for one letter");
            // Shift for the letter comes in between
            assert_eq!(d.tap(&[ALTGR_KEY], QUOTE).tap(&[SHIFT], N).read(), [('Ń', mods::SHIFT)]);
            assert_eq!(d.tap(&[ALTGR_KEY, SHIFT], SLASH).tap(&[], 0x28).read(), [('ł', 0)]);
            // the plain keys are no accents: an apostrophe is typed at once
            assert_eq!(d.tap(&[], QUOTE).tap(&[], N).read(), [('\'', 0), ('n', 0)]);
        }

        #[test]
        fn an_accent_that_finds_no_letter_is_gone() {
            let mut d = Desk::new();
            assert_eq!(d.tap(&[ALTGR_KEY], QUOTE).tap(&[], 0x16).tap(&[], E).read(), [('q', 0), ('e', 0)]);
            // the newest of two counts
            assert_eq!(d.tap(&[ALTGR_KEY], QUOTE).tap(&[ALTGR_KEY], 0x0b).tap(&[], E).read(), [('è', 0)]);
            for other in [0x33u8, 0x3b, 0x08, 0x01, 0x15] {
                let v = d.tap(&[ALTGR_KEY], QUOTE).tap(&[], other).tap(&[], E).read();
                assert_eq!(v, [('e', 0)], "after key {other:#x}");
            }
            d.tap(&[ALTGR_KEY], QUOTE).s.reset_keys();
            assert_eq!(d.tap(&[], E).read(), [('e', 0)], "the keyboard was read anew");
        }

        #[test]
        fn an_accent_is_for_the_app_it_was_typed_in() {
            let mut d = Desk::new();
            d.tap(&[ALTGR_KEY], QUOTE).front = B;
            assert_eq!(d.tap(&[], E).read(), [('e', 0)]);
            d.front = A;
            assert_eq!(d.tap(&[], E).read(), [('e', 0)], "nor does it come back later");
        }

        #[test]
        fn a_held_key_repeats_the_letter_it_typed_and_an_accent_does_not_repeat() {
            let mut d = Desk::new();
            let mut held = |with: &[u8], before: Option<u8>, code: u8| {
                if let Some(c) = before {
                    d.tap(&[ALTGR_KEY], c);
                }
                with.iter().for_each(|c| d.edge(*c, true));
                d.edge(code, true);
                with.iter().for_each(|c| d.edge(*c, false));
                d.events();
                let mut v = Vec::new();
                for _ in 0..70 {
                    d.t += 10;
                    d.s.poll(d.t, Some(A));
                    v.extend(d.events().iter().map(|k| (k.action, char::from_u32(k.text).unwrap(), k.mods)));
                }
                d.edge(code, false);
                d.events();
                v.dedup();
                v
            };
            // AltGr is let go before the letter, as hands do
            assert_eq!(held(&[ALTGR_KEY], None, E), [(KeyAction::Repeat, 'é', 0)]);
            assert_eq!(held(&[], Some(QUOTE), N), [(KeyAction::Repeat, 'ń', 0)]);
            assert_eq!(held(&[], None, N), [(KeyAction::Repeat, 'n', 0)]);
            assert_eq!(held(&[ALTGR_KEY], None, QUOTE), [], "not as the apostrophe either");
        }
    }

    mod props {
        use super::*;
        use proptest::prelude::*;
        use std::collections::BTreeMap;

        #[derive(Clone, Debug)]
        enum Op {
            Key(u8, bool),
            /// 20 edges with no pull in between: past one queue.
            Burst(u8),
            Wait(u32),
            Owner(Option<bool>),
            Pull(bool),
            Unfocus(bool),
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                (prop_oneof![Just(1u8), 4u8..9], any::<bool>()).prop_map(|(c, p)| Op::Key(c, p)),
                (4u8..9).prop_map(Op::Burst),
                (0u32..3000).prop_map(Op::Wait),
                proptest::option::of(any::<bool>()).prop_map(Op::Owner),
                any::<bool>().prop_map(Op::Pull),
                any::<bool>().prop_map(Op::Unfocus),
            ]
        }

        type Down = [BTreeMap<u16, bool>; 2];

        /// Pull everything waiting for client `who` and fold it into the harness's model of what that client knows.
        fn check(
            s: &mut InputSvc<Map, 4>,
            who: usize,
            owner: Option<ClientId>,
            down: &mut Down,
            view: &mut [bool; 2],
        ) -> Result<(), TestCaseError> {
            for e in pull(s, [A, B][who], owner) {
                match e {
                    Event::FocusGained => view[who] = true,
                    Event::FocusLost => view[who] = false,
                    Event::Key(k) => {
                        let d = down[who].entry(k.code).or_insert(false);
                        match k.action {
                            KeyAction::Down => {
                                prop_assert!(!*d);
                                *d = true;
                            }
                            KeyAction::Repeat => prop_assert!(*d),
                            KeyAction::Up => {
                                prop_assert!(*d);
                                *d = false;
                            }
                        }
                    }
                }
            }
            // Esc comes as press and release together (#880): once drained, nobody believes it is down
            prop_assert!(!down[who].get(&HID_ESC).copied().unwrap_or(false));
            Ok(())
        }

        proptest! {
            /// Whatever the focus does (changes, hold-Esc reclaims, a burst past one queue), each client's stream per key
            /// is Down (Repeat)* Up: never an Up with no Down, never a Down before the previous Up. Once drained nothing is
            /// left held, and the client's view of its focus (from FOCUS_GAINED / FOCUS_LOST) is the real one.
            #[test]
            fn every_clients_streams_are_balanced_and_its_focus_view_is_right(ops in proptest::collection::vec(op(), 0..200)) {
                let mut s = svc();
                let mut owner = None;
                let mut t = 0u32;
                let mut down: Down = Default::default();
                let mut view = [false; 2];
                focus(&mut s, A, owner);
                focus(&mut s, B, owner);
                for o in ops {
                    t += 10;
                    match o {
                        Op::Key(c, p) => s.feed(k(c, p, t), t, owner),
                        Op::Burst(c) => (0..20).for_each(|i| s.feed(k(c, i % 2 == 0, t), t, owner)),
                        Op::Wait(ms) => {
                            t += ms;
                            // the compositor hands focus back to the shell on a reclaim
                            if s.poll(t, owner).reclaim { owner = None; s.poll(t, owner); }
                        }
                        Op::Owner(w) => { owner = w.map(|b| if b { A } else { B }); s.poll(t, owner); }
                        Op::Pull(b) => check(&mut s, b as usize, owner, &mut down, &mut view)?,
                        Op::Unfocus(b) => {
                            let who = b as usize;
                            let _ = s.request([B, A][who], Request::Unfocus, t, owner);
                            check(&mut s, 1 - who, owner, &mut down, &mut view)?;
                            view[1 - who] = false;
                            if let Ok(Reply::Focus { granted }) = s.request([B, A][who], Request::Focus, t, owner) {
                                view[1 - who] = granted;
                            }
                        }
                    }
                }
                // end: nobody owns focus, everything is drained
                s.poll(t + 10, None);
                check(&mut s, 0, None, &mut down, &mut view)?;
                check(&mut s, 1, None, &mut down, &mut view)?;
                for w in 0..2 {
                    prop_assert!(down[w].values().all(|d| !d), "client {w} left a key held");
                    prop_assert!(!view[w], "client {w} still thinks it has focus");
                }
            }
        }
    }
}
