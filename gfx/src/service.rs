//! The gfx system service's core (#790): the protocol (`lichen-abi` `svc::gfx` v2) over the compositor, with the
//! machine behind two small traits so every rule here runs on the host. The U-mode process (`apps/gfx-svc`) only
//! implements `SurfMem` (SHM syscalls) and `Scanout` (the kernel's flip call) and loops on IPC.
//!
//! - **Surfaces are shm the service creates.** The client gets a handle without REVOKE; the service keeps the
//!   creating one and revokes on release or when the connection ends, so a client can never pull the mapping gfx
//!   reads. A surface's size is the shm object's (`SurfMem::create(bytes)`), with no assumption about any pool.
//! - **Two mappings at a time.** The PMP view has two shm windows (the framebuffer pair takes the other two), so a
//!   compose maps the surfaces it needs two at a time and paints in passes (`Compositor::compose_pass`).
//! - **Each change is painted once** (#876): a compose needs something new (`Compositor::unshown`). What the other buffer
//!   missed stays booked and is painted together with the next change.
//! - **The back buffer only.** `Scanout::back` is None while a flip is pending (its window is off). A flip names the
//!   physical rows drawn; the kernel writes them back and points scan-out at the buffer. Nothing here waits.
//! - **Validation at the boundary:** format must be the panel one, sizes within the screen, damage inside the
//!   surface (refused, not clipped), ids are the caller's own.
//! - **Room for everybody (#968):** a process (its attested pid, whatever its connections) holds at most `PER_APP`
//!   surfaces, a system one `PER_CONN`, all apps from the card together `APP_SLOTS`, and the last free slot waits for the
//!   shell's surface when that is not there.
use crate::banner;
use crate::compose::{Compositor, Layout, Rect, SURFACES};
use crate::frame::{Frame, HEIGHT, WIDTH};
use crate::notices::Card;
use lichen_abi::err;
use lichen_abi::svc::gfx::{
    surface_bytes, DisplayInfo, Event, PixelFormat, Reply, Request, Rotation, SurfaceInfo, DIM_MAX,
};

/// Surfaces the service holds: the shm objects it may create at once (`kcore::shm::PER_PROC_OBJECTS`).
pub const SLOTS: usize = 4;
/// Surfaces one system process may hold, counted by its kernel-attested pid across all its connections, so one app
/// cannot take the service's room (rev-632 L3, rev-790 M5).
pub const PER_CONN: usize = 2;
/// Surfaces an app from the card may hold (#968), counted the same way. Two such apps can be alive, one of them parked, so
/// one each, Home's and a core app's fill the slots exactly. More slots would cost little here, but a screen's surface is a
/// 1 MiB block that its guard pages keep 2 MiB from the next one: the PSRAM holds ten, which six surfaces, the two apps'
/// own shared memory and their heaps would use up.
pub const PER_APP: usize = 1;
/// Surfaces all apps from the card hold together, their children (SPAWN) included: the others are the shell's and a core
/// app's (#968).
pub const APP_SLOTS: usize = SLOTS - 2;
/// Surfaces mapped at once (the view's shm windows beside the framebuffer pair).
pub const MAPPED: usize = 2;
/// Events queued per service; the oldest is dropped when full.
const EVENTS: usize = 8;
/// The panel's refresh in mHz (62.45 Hz, #322).
pub const REFRESH_MHZ: u32 = 62_450;
const _: () = assert!(SLOTS <= SURFACES);

/// The memory behind surfaces (SHM syscalls in the process).
pub trait SurfMem {
    /// A new shm object of `bytes`; its key. Errno on failure (ENOMEM, ENOSPC, ...).
    fn create(&mut self, bytes: u32) -> Result<u32, isize>;
    /// A handle for the client to take (rights READ | WRITE | MAP, no REVOKE); its value in the service's table.
    fn client_handle(&mut self, key: u32) -> Result<u32, isize>;
    /// Map the object for reading (one of `MAPPED` windows); ENOSPC when none is free.
    fn map(&mut self, key: u32) -> Result<(), isize>;
    fn unmap(&mut self, key: u32);
    /// Close a client handle from `client_handle` that never reached the client.
    fn close_handle(&mut self, handle: u32);
    /// The mapped pixels, None when not mapped.
    fn pixels(&self, key: u32) -> Option<&[u16]>;
    /// Revoke every client mapping and free the object.
    fn destroy(&mut self, key: u32);
}

/// The kernel's display side.
pub trait Scanout {
    /// The buffer gfx may draw now (0 or 1) and its pixels (physical order, 720 per row); None while a flip is
    /// pending.
    fn back(&mut self) -> Option<(usize, &mut [u16])>;
    /// Queue the flip to the buffer drawn: physical rows `first..first + rows` changed. Errno on refusal.
    fn flip(&mut self, first: u32, rows: u32) -> Result<(), isize>;
}

/// Who is calling: the connection (kernel-assigned badge), its process id, whether it holds the shell capability and
/// whether it came from the flash image (a core app) and not from the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    pub conn: u32,
    pub pid: u32,
    pub shell: bool,
    pub system: bool,
}

impl Caller {
    /// A caller as the kernel attests it: the connection's badge, the sender's pid and its effective capabilities
    /// (`IpcDesc::out_badge`, `out_pid`, `out_caps`), and `out_flags` for where it came from. The shell is whoever holds `cap::SHELL`; no message field can
    /// say it, and an SD app's ceiling excludes it.
    pub fn attested(conn: u32, pid: u32, caps: u32, flags: u32) -> Caller {
        let shell = caps & lichen_abi::manifest::cap::SHELL != 0;
        Caller { conn, pid, shell, system: flags & lichen_abi::kobj::recv::SYSTEM != 0 }
    }
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    /// The id the client uses.
    id: u32,
    conn: u32,
    pid: u32,
    /// The shell's surface.
    shell: bool,
    /// Its process came from the flash image, not from the card.
    system: bool,
    key: u32,
    /// The client's handle, from `create` until `delivered` says it reached the client: still ours until then, so
    /// whatever ends the surface (release, peer close, an undelivered reply) closes it.
    client: Option<u32>,
    /// The compositor's id for it.
    comp: u32,
    w: u16,
    h: u16,
    /// The client asked for `Event::PresentDone` (SUBSCRIBE).
    notify: bool,
    /// The newest frame presented and not yet reported done.
    pending: Option<u32>,
    /// When a present that nobody could see was last reported (`tick`), microseconds.
    unseen_us: u64,
    /// An event of this surface was queued and its client not yet told (`signal`).
    signal: bool,
}

/// How often an app that nobody can see hears that its picture is done, microseconds.
pub const UNSEEN_US: u64 = 1_000_000;

/// What a compose step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do: nothing new to show, or no back buffer (a flip is pending).
    Idle,
    /// Composed and queued a flip over this many physical rows.
    Flipped { rows: u32 },
    /// A mapping or the flip was refused (errno); the damage stays and the next step retries.
    Retry(isize),
}

pub struct Service<M: SurfMem, S: Scanout> {
    comp: Compositor,
    slots: [Option<Slot>; SLOTS],
    next_id: u32,
    /// The process the shell asked to focus that has no shown surface yet: it gets focus at its first present.
    want_focus: Option<u32>,
    /// The focus pid last handed to `take_focus_change`: None until the first.
    sent_focus: Option<u32>,
    events: [Option<(u32, Event)>; EVENTS],
    /// Drawn over every surface (#953); no surface itself, so focus, stacking and the slots know nothing of it.
    banner: Option<Card>,
    pub mem: M,
    pub out: S,
}

impl<M: SurfMem, S: Scanout> Service<M, S> {
    pub fn new(mem: M, out: S) -> Self {
        Service {
            comp: Compositor::new().with_layout(Layout::Panel),
            slots: [None; SLOTS],
            next_id: 1,
            want_focus: None,
            sent_focus: None,
            events: [None; EVENTS],
            banner: None,
            mem,
            out,
        }
    }

    fn find(&self, conn: u32, id: u32) -> Option<usize> {
        self.slots.iter().position(|s| s.is_some_and(|s| s.conn == conn && s.id == id))
    }

    /// Answer one request: the reply and the client handle that travels with it (SURFACE_CREATE only), or an errno.
    pub fn call(&mut self, who: Caller, req: Request) -> Result<(Reply, Option<u32>), isize> {
        match req {
            Request::DisplayInfo => Ok((
                Reply::Display(DisplayInfo {
                    width: WIDTH as u16,
                    height: HEIGHT as u16,
                    format: PixelFormat::Rgb565Panel,
                    rotation: Rotation::R270,
                    refresh_mhz: REFRESH_MHZ,
                }),
                None,
            )),
            Request::SurfaceCreate { width, height, format } => self.create(who, width, height, format),
            Request::SurfaceRelease { surface } => {
                let i = self.find(who.conn, surface).ok_or(err::ENOENT)?;
                self.drop_slot(i);
                Ok((Reply::Released, None))
            }
            Request::Damage { surface, rect } => {
                let s = self.find(who.conn, surface).and_then(|i| self.slots[i]).ok_or(err::ENOENT)?;
                if !rect.inside(s.w, s.h) {
                    return Err(err::EINVAL);
                }
                let r = Rect::new(rect.x as i32, rect.y as i32, rect.w as u32, rect.h as u32);
                self.comp.damage(s.comp, s.conn, r).map_err(|_| err::ENOENT)?;
                Ok((Reply::Damaged, None))
            }
            Request::Present { surface } => {
                let s = self.find(who.conn, surface).and_then(|i| self.slots[i]).ok_or(err::ENOENT)?;
                let frame = self.comp.present(s.comp, s.conn).map_err(|_| err::ENOENT)?;
                if s.notify {
                    self.slots
                        .iter_mut()
                        .flatten()
                        .filter(|t| t.id == s.id && t.conn == s.conn)
                        .for_each(|t| t.pending = Some(frame));
                }
                self.apply_want();
                Ok((Reply::Presented { frame }, None))
            }
            Request::Subscribe { surface, done } => {
                let i = self.find(who.conn, surface).ok_or(err::ENOENT)?;
                if let Some(s) = self.slots[i].as_mut() {
                    s.notify = done;
                    s.pending = None;
                }
                Ok((Reply::Subscribed, None))
            }
            Request::EventPoll => Ok((Reply::Event(self.pop_event(who.conn)), None)),
            Request::Focus { pid } => {
                // `shell` is the kernel-attested `cap::SHELL` of this message, never a claim in it
                if !who.shell {
                    return Err(err::EPERM);
                }
                self.want_focus = (pid != 0).then_some(pid);
                self.apply_want();
                Ok((Reply::Focused, None))
            }
        }
    }

    /// The reply to `call` could not be delivered (IPC_REPLY failed, or the message could not be encoded): the client
    /// handle that was to travel with it is closed, and a surface the reply announced is released, so a client that
    /// disconnects mid-create cannot exhaust the handle table or the surface slots.
    pub fn undelivered(&mut self, who: Caller, reply: &Reply, handle: Option<u32>) {
        let mut closed = false;
        if let Reply::Surface(info) = reply
            && let Some(i) = self.find(who.conn, info.surface)
        {
            // `drop_slot` closes the slot's client handle
            closed = self.slots[i].is_some_and(|s| s.client == handle);
            self.drop_slot(i);
        }
        if let (Some(h), false) = (handle, closed) {
            self.mem.close_handle(h);
        }
    }

    /// The reply with a surface's client handle reached the client (the handle left this process): the handle is no
    /// longer the service's to close. Until this is called, ending the surface closes it.
    pub fn delivered(&mut self, who: Caller, reply: &Reply) {
        if let Reply::Surface(info) = reply
            && let Some(s) = self.find(who.conn, info.surface).and_then(|i| self.slots[i].as_mut())
        {
            s.client = None;
        }
    }

    /// The slot a new surface of `who` goes to; None when it has its share or nothing is left for it.
    fn room(&self, who: Caller) -> Option<usize> {
        let held = || self.slots.iter().flatten();
        let most = if who.system { PER_CONN } else { PER_APP };
        let full = held().filter(|s| s.pid == who.pid).count() >= most;
        let apps = !who.system && held().filter(|s| !s.system).count() >= APP_SLOTS;
        // the last one waits for the shell
        let last = !who.shell && held().count() + 1 == SLOTS && !held().any(|s| s.shell);
        if full || apps || last {
            return None;
        }
        self.slots.iter().position(Option::is_none)
    }

    fn create(&mut self, who: Caller, w: u16, h: u16, format: PixelFormat) -> Result<(Reply, Option<u32>), isize> {
        // only the compositor's layout; the upright formats wait for a per-surface layout
        if format != PixelFormat::Rgb565Panel || w as u32 > WIDTH || h as u32 > HEIGHT || w > DIM_MAX {
            return Err(err::EINVAL);
        }
        let (stride, bytes) = surface_bytes(w, h, format).ok_or(err::EINVAL)?;
        let slot = self.room(who).ok_or(err::ENOSPC)?;
        let key = self.mem.create(bytes)?;
        let handle = match self.mem.client_handle(key) {
            Ok(h) => h,
            Err(e) => {
                self.mem.destroy(key);
                return Err(e);
            }
        };
        let made = if who.shell {
            self.comp.create_shell(who.conn, w as u32, h as u32)
        } else {
            self.comp.create(who.conn, w as u32, h as u32)
        };
        let Ok(comp) = made else {
            self.mem.destroy(key);
            return Err(err::ENOSPC);
        };
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        self.slots[slot] = Some(Slot {
            id,
            conn: who.conn,
            pid: who.pid,
            shell: who.shell,
            system: who.system,
            key,
            client: Some(handle),
            comp,
            w,
            h,
            notify: false,
            pending: None,
            unseen_us: 0,
            signal: false,
        });
        Ok((Reply::Surface(SurfaceInfo { surface: id, stride, bytes }), Some(handle)))
    }

    fn drop_slot(&mut self, i: usize) {
        if let Some(s) = self.slots[i].take() {
            let _ = self.comp.release(s.comp, s.conn);
            if let Some(h) = s.client {
                self.mem.close_handle(h);
            }
            self.mem.destroy(s.key);
            self.events.iter_mut().for_each(|e| {
                if e.is_some_and(|(c, ev)| c == s.conn && event_surface(&ev) == s.id) {
                    *e = None;
                }
            });
        }
    }

    /// The connection `conn` ended (PEER_CLOSED): its surfaces go, and their memory is revoked.
    pub fn peer_closed(&mut self, conn: u32) {
        if self.slots.iter().flatten().any(|s| s.conn == conn && Some(s.pid) == self.want_focus) {
            self.want_focus = None;
        }
        for i in 0..SLOTS {
            if self.slots[i].is_some_and(|s| s.conn == conn) {
                self.drop_slot(i);
            }
        }
        self.events.iter_mut().for_each(|e| {
            if e.is_some_and(|(c, _)| c == conn) {
                *e = None;
            }
        });
    }

    /// Some PEER_CLOSED notices were lost (PEER_LOST): drop the surfaces of every connection `alive` does not vouch for.
    pub fn peer_lost(&mut self, mut alive: impl FnMut(u32) -> bool) {
        for i in 0..SLOTS {
            if let Some(s) = self.slots[i].filter(|s| !alive(s.conn)) {
                self.peer_closed(s.conn);
            }
        }
    }

    /// Queue an event for the client holding surface `surface` (the shell's side: place or close it); `signal` tells it.
    /// False when the connection has no such surface.
    pub fn push_event(&mut self, conn: u32, ev: Event) -> bool {
        let Some(slot) = self.find(conn, event_surface(&ev)).and_then(|i| self.slots[i].as_mut()) else { return false };
        slot.signal = true;
        let at = self.events.iter().position(Option::is_none).unwrap_or(0);
        self.events[at] = Some((conn, ev));
        true
    }

    /// Tell every client an event was queued for since the last call, once each: `send` raises the notify bit of a
    /// connection (EP_SIGNAL) and says whether that is done; one it could not do now comes again at the next call.
    /// What is owed is kept with the surface, so it ends with it and a client that is gone is never signalled.
    pub fn signal(&mut self, mut send: impl FnMut(u32) -> bool) {
        for i in 0..SLOTS {
            let Some(conn) = self.slots[i].filter(|s| s.signal).map(|s| s.conn) else { continue };
            if send(conn) {
                self.slots.iter_mut().flatten().filter(|s| s.conn == conn).for_each(|s| s.signal = false);
            }
        }
    }

    fn pop_event(&mut self, conn: u32) -> Option<Event> {
        let e = self.events.iter_mut().find(|e| e.is_some_and(|(c, _)| c == conn))?;
        e.take().map(|(_, ev)| ev)
    }

    /// Give the waiting process (`want_focus`) focus once it has a shown surface: its topmost one.
    fn apply_want(&mut self) {
        use crate::compose::Caps;
        let Some(pid) = self.want_focus else { return };
        let target = self.comp.shown_top(|owner| self.slots.iter().flatten().any(|s| s.conn == owner && s.pid == pid));
        if let Some(id) = target
            && self.comp.focus_to(id, Caps::SHELL).is_ok()
        {
            self.want_focus = None;
        }
    }

    /// The process that has input focus (#633): the owner of the focused surface.
    pub fn focus_pid(&self) -> Option<u32> {
        let conn = self.comp.focus()?;
        self.slots.iter().flatten().find(|s| s.conn == conn).map(|s| s.pid)
    }

    /// The shell moves focus to surface `surface` of connection `conn`, with the shell capability.
    pub fn focus_to(&mut self, shell: bool, conn: u32, surface: u32) -> Result<(), isize> {
        use crate::compose::{Caps, Error};
        let s = self.find(conn, surface).and_then(|i| self.slots[i]).ok_or(err::ENOENT)?;
        let caps = if shell { Caps::SHELL } else { Caps::NONE };
        self.comp.focus_to(s.comp, caps).map_err(|e| match e {
            Error::NotPermitted => err::EPERM,
            _ => err::EINVAL,
        })
    }

    /// The system raise (hold-Esc, #633): the OS puts the shell's surface on top and gives it focus, whoever holds it
    /// now. A hung app cannot trap the user. Err when the shell has no shown surface (nothing to raise to).
    pub fn system_raise(&mut self) -> Result<(), isize> {
        let id = self.comp.shell_top().ok_or(err::ENOENT)?;
        self.want_focus = None;
        self.comp.user_focus(id).map_err(|_| err::EINVAL)
    }

    /// The banner over the screen from the next step on, or none. What the old one covered is composed again from the
    /// surfaces. True when it changed.
    pub fn set_banner(&mut self, card: Option<Card>) -> bool {
        if card == self.banner {
            return false;
        }
        for c in [self.banner, card].iter().flatten() {
            self.comp.repaint(banner::rect(c));
        }
        self.banner = card;
        true
    }

    /// The input focus changed since the last call: the pid that now has it (0: nobody). The glue sends it to the
    /// kernel's display service (FOCUS), which routes keys to it; `refocus` re-arms it after a failed send.
    pub fn take_focus_change(&mut self) -> Option<u32> {
        let now = self.focus_pid().unwrap_or(0);
        (self.sent_focus != Some(now)).then(|| {
            self.sent_focus = Some(now);
            now
        })
    }

    /// The kernel did not take the last focus sent: send it again.
    pub fn refocus(&mut self) {
        self.sent_focus = None;
    }

    /// Queue `PresentDone` for every subscribed surface with a present waiting: the frame is composed and queued to the
    /// panel (it shows one refresh later). One pending event per surface, updated in place, and never in place of
    /// another client's event: a client that does not poll costs one slot per surface, and when the queue is full the
    /// notice is dropped (the next present reports a newer frame). A surface that is covered waits for `tick`, or for the
    /// frame that shows it again.
    fn report_presents(&mut self) {
        for i in 0..SLOTS {
            if self.slots[i].is_some_and(|s| s.pending.is_some() && !self.comp.covered(s.comp)) {
                self.report_present(i);
            }
        }
    }

    /// The presents that nobody can see (#987): an app that waits for its picture before it draws the next one draws one
    /// every [`UNSEEN_US`] while another surface covers it, not one after the other. It is never left without an answer: it
    /// may have other work in the same loop. `now` is the monotonic clock in microseconds; called a few times a second.
    pub fn tick(&mut self, now: u64) {
        for i in 0..SLOTS {
            let Some(s) = self.slots[i].filter(|s| s.notify && s.pending.is_some()) else { continue };
            if self.comp.covered(s.comp) && now.saturating_sub(s.unseen_us) >= UNSEEN_US {
                self.report_present(i);
                if let Some(t) = self.slots[i].as_mut() {
                    t.unseen_us = now;
                }
            }
        }
    }

    fn report_present(&mut self, i: usize) {
        let Some(s) = self.slots[i] else { return };
        let Some(frame) = s.pending.filter(|_| s.notify) else { return };
        let ev = Event::PresentDone { surface: s.id, frame };
        let same = |e: &Option<(u32, Event)>| {
            e.is_some_and(|(c, old)| {
                c == s.conn && matches!(old, Event::PresentDone { surface, .. } if surface == s.id)
            })
        };
        let at = self.events.iter().position(same).or_else(|| self.events.iter().position(Option::is_none));
        if let Some(at) = at {
            self.events[at] = Some((s.conn, ev));
        }
        if let Some(t) = self.slots[i].as_mut() {
            t.pending = None;
            t.signal |= at.is_some();
        }
    }

    /// One serve round: when something new is to be shown, compose what the back buffer has not seen (that and what it
    /// missed before) and queue the flip.
    pub fn step(&mut self) -> Step {
        let Service { comp, slots, mem, out, banner, .. } = self;
        if !comp.unshown() {
            // every present so far is on the glass or queued
            self.report_presents();
            return Step::Idle;
        }
        let Some((b, back)) = out.back() else { return Step::Idle };
        let Some(rows) = damage_rows(comp.damage_of(b)) else {
            comp.finish(b);
            self.report_presents();
            return Step::Idle;
        };
        let mut vis = [0u32; SURFACES];
        let n = comp.visible_in_damage(b, &mut vis);
        let key_of = |comp_id: u32| slots.iter().flatten().find(|s| s.comp == comp_id).map(|s| s.key);
        let Some(mut frame) = Frame::new(back, WIDTH as usize) else { return Step::Retry(err::EINVAL) };
        // the background goes in the first pass (also when no surface shows)
        let mut first = true;
        let mut chunks = vis[..n].chunks(MAPPED);
        loop {
            let chunk = chunks.next().unwrap_or(&[]);
            let mut mapped = [None; MAPPED];
            for (m, id) in mapped.iter_mut().zip(chunk) {
                let Some(key) = key_of(*id) else { continue };
                if let Err(e) = mem.map(key) {
                    mapped.iter().flatten().for_each(|k| mem.unmap(*k));
                    return Step::Retry(e);
                }
                *m = Some(key);
            }
            let mem_ref = &*mem;
            comp.compose_pass(
                b,
                &mut frame,
                |id| chunk.contains(&id),
                first,
                |id| key_of(id).and_then(|k| mem_ref.pixels(k)),
            );
            mapped.iter().flatten().for_each(|k| mem.unmap(*k));
            first = false;
            if chunks.len() == 0 {
                break;
            }
        }
        if let Some(card) = banner {
            // only the damaged part of it: the rest is in this buffer since the banner came
            for r in comp.damage_of(b).rects() {
                banner::draw(frame.raw_pixels(), card, *r);
            }
        }
        match out.flip(rows.0, rows.1) {
            Ok(()) => {
                comp.finish(b);
                self.report_presents();
                Step::Flipped { rows: rows.1 }
            }
            Err(e) => Step::Retry(e),
        }
    }
}

fn event_surface(e: &Event) -> u32 {
    match *e {
        Event::Configure { surface, .. } | Event::Close { surface } | Event::PresentDone { surface, .. } => surface,
    }
}

/// The physical rows `(first, count)` a damage list touches: logical column x is physical row `WIDTH - 1 - x`
/// (`to_phys`), so the rows are the columns' mirror. None for no damage.
fn damage_rows(d: &crate::compose::Damage) -> Option<(u32, u32)> {
    let (mut lo, mut hi) = (u32::MAX, 0u32);
    for r in d.rects().iter().filter(|r| !r.is_empty()) {
        let (x0, x1) = (r.x.max(0) as u32, ((r.x as i64 + r.w as i64).clamp(0, WIDTH as i64)) as u32);
        if x0 >= x1 {
            continue;
        }
        lo = lo.min(WIDTH - x1);
        hi = hi.max(WIDTH - x0);
    }
    (hi > lo).then(|| (lo, hi - lo))
}

#[cfg(test)]
mod tests;
