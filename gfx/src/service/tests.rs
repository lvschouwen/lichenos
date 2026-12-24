//! The service core against fakes of the two machine traits (#790).
use super::*;
use crate::frame::to_phys;
use lichen_abi::svc::gfx::Rect as WRect;
use std::collections::HashMap;
use std::vec;
use std::vec::Vec;

/// Each change is painted once, and the glass is always right (#876).
mod once;

#[derive(Default)]
struct Mem {
    objs: HashMap<u32, Vec<u16>>,
    mapped: Vec<u32>,
    next: u32,
    revoked: Vec<u32>,
    /// client handles handed out and not closed
    open_handles: Vec<u32>,
    /// every handle closed, in order
    closed: Vec<u32>,
    /// refuse creates past this many bytes (a pool of a fixed size)
    limit: usize,
    max_mapped: usize,
    /// Mappings that still work; the one after them is refused (once).
    maps_left: Option<usize>,
}

impl SurfMem for Mem {
    fn create(&mut self, bytes: u32) -> Result<u32, isize> {
        let used: usize = self.objs.values().map(|v| v.len() * 2).sum();
        if used + bytes as usize > self.limit {
            return Err(err::ENOMEM);
        }
        self.next += 1;
        self.objs.insert(self.next, vec![0; bytes as usize / 2]);
        Ok(self.next)
    }
    fn client_handle(&mut self, key: u32) -> Result<u32, isize> {
        self.open_handles.push(key + 1000);
        Ok(key + 1000)
    }
    fn close_handle(&mut self, handle: u32) {
        self.open_handles.retain(|h| *h != handle);
        self.closed.push(handle);
    }
    fn map(&mut self, key: u32) -> Result<(), isize> {
        if self.mapped.len() >= MAPPED {
            return Err(err::ENOSPC);
        }
        if let Some(n) = self.maps_left {
            self.maps_left = n.checked_sub(1);
            if n == 0 {
                return Err(err::ENOSPC);
            }
        }
        assert!(self.objs.contains_key(&key));
        self.mapped.push(key);
        self.max_mapped = self.max_mapped.max(self.mapped.len());
        Ok(())
    }
    fn unmap(&mut self, key: u32) {
        self.mapped.retain(|k| *k != key);
    }
    fn pixels(&self, key: u32) -> Option<&[u16]> {
        self.mapped.contains(&key).then(|| &self.objs[&key][..])
    }
    fn destroy(&mut self, key: u32) {
        self.mapped.retain(|k| *k != key);
        self.objs.remove(&key);
        self.revoked.push(key);
    }
}

/// How a flip is not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fail {
    /// Refused, scan-out unchanged.
    Refused,
    /// The kernel could not make certain which buffer the engine reads (`FlipError::Unsure`): an error for the service,
    /// and the flip lands all the same.
    LandsAnyway,
}

struct Out {
    bufs: [Vec<u16>; 2],
    /// What the panel's engine reads: only the rows a flip names are written back to it.
    glass: [Vec<u16>; 2],
    front: usize,
    pending: Option<usize>,
    flips: Vec<(u32, u32)>,
    fail: Option<Fail>,
}

impl Out {
    fn new() -> Out {
        let b = || vec![0xDEAD; (WIDTH * HEIGHT) as usize];
        Out { bufs: [b(), b()], glass: [b(), b()], front: 0, pending: None, flips: vec![], fail: None }
    }
    fn land(&mut self) {
        if let Some(b) = self.pending.take() {
            self.front = b;
        }
    }
}

impl Scanout for Out {
    fn back(&mut self) -> Option<(usize, &mut [u16])> {
        let b = self.front ^ 1;
        self.pending.is_none().then(|| (b, &mut self.bufs[b][..]))
    }
    fn flip(&mut self, first: u32, rows: u32) -> Result<(), isize> {
        assert!(self.pending.is_none(), "a flip while one is pending");
        assert!(rows > 0 && first + rows <= HEIGHT);
        if self.fail == Some(Fail::Refused) {
            return Err(err::EBUSY);
        }
        let b = self.front ^ 1;
        let span = (first * WIDTH) as usize..((first + rows) * WIDTH) as usize;
        self.glass[b][span.clone()].copy_from_slice(&self.bufs[b][span]);
        self.pending = Some(b);
        if self.fail == Some(Fail::LandsAnyway) {
            return Err(err::EIO);
        }
        self.flips.push((first, rows));
        Ok(())
    }
}

fn service() -> Service<Mem, Out> {
    Service::new(Mem { limit: 4 << 20, ..Mem::default() }, Out::new())
}

const A: Caller = Caller { conn: 1, pid: 10, shell: false, system: false };
/// Home: the same process as `A`, holding the shell capability (its surface is where focus falls back to).
const HOME: Caller = Caller { shell: true, system: true, ..A };
const B: Caller = Caller { conn: 2, pid: 20, shell: false, system: false };
/// A core app, which may hold `PER_CONN` surfaces: `A` from the flash image.
const CORE: Caller = Caller { system: true, ..A };

fn create(s: &mut Service<Mem, Out>, who: Caller, w: u16, h: u16) -> (u32, u32) {
    let (rep, handle) =
        s.call(who, Request::SurfaceCreate { width: w, height: h, format: PixelFormat::Rgb565Panel }).unwrap();
    let Reply::Surface(info) = rep else { panic!("{rep:?}") };
    (info.surface, handle.expect("a handle travels with the reply"))
}

/// Fill the whole surface (panel order) with `c`, damage and present it.
fn paint(s: &mut Service<Mem, Out>, who: Caller, id: u32, c: u16) {
    let slot = s.slots.iter().flatten().find(|x| x.id == id).copied().unwrap();
    s.mem.objs.get_mut(&slot.key).unwrap().fill(c);
    s.call(who, Request::Damage { surface: id, rect: WRect { x: 0, y: 0, w: slot.w, h: slot.h } }).unwrap();
    s.call(who, Request::Present { surface: id }).unwrap();
}

fn at(out: &Out, buf: usize, x: u32, y: u32) -> u16 {
    let (c, r) = to_phys(x, y);
    out.bufs[buf][(r * WIDTH + c) as usize]
}

#[test]
fn a_surface_is_composed_into_the_back_buffer_and_flipped() {
    let mut s = service();
    let (id, handle) = create(&mut s, A, 100, 80);
    assert_eq!(handle, 1001);
    paint(&mut s, A, id, 0x1234);
    // both buffers start damaged whole: the first compose paints the screen
    assert_eq!(s.step(), Step::Flipped { rows: 720 });
    assert_eq!(at(&s.out, 1, 0, 0), 0x1234);
    assert_eq!(at(&s.out, 1, 99, 79), 0x1234);
    assert_eq!(at(&s.out, 1, 100, 0), 0, "outside the surface: the background");
    // a flip is pending: the back buffer is off, nothing more is composed
    assert_eq!(s.step(), Step::Idle);
    s.out.land();
    assert_eq!(s.step(), Step::Idle, "it is on the glass: the other buffer waits for the next change");
    assert!(s.mem.mapped.is_empty(), "no mapping is kept between steps");
    paint(&mut s, A, id, 0x2222);
    assert_eq!(s.step(), Step::Flipped { rows: 720 }, "which brings what it missed along");
    assert_eq!((at(&s.out, 0, 50, 50), at(&s.out, 0, 100, 0)), (0x2222, 0));
    s.out.land();
    // now only the changed columns: logical x 0..100 are physical rows 620..720
    paint(&mut s, A, id, 0x4321);
    assert_eq!(s.step(), Step::Flipped { rows: 100 });
    assert_eq!(s.out.flips.last(), Some(&(WIDTH - 100, 100)));
    assert_eq!(at(&s.out, 1, 50, 50), 0x4321);
    s.out.land();
    assert_eq!(s.step(), Step::Idle);
}

#[test]
fn three_surfaces_compose_through_two_windows() {
    let mut s = service();
    let mut ids = vec![];
    for (who, c) in [(CORE, 0x1111u16), (CORE, 0x2222), (B, 0x3333)] {
        let (id, _) = create(&mut s, who, 200, 200);
        ids.push((who, id, c));
    }
    for &(who, id, c) in &ids {
        // each one offset so all three overlap and show
        paint(&mut s, who, id, c);
    }
    for (k, &(_, id, _)) in ids.iter().enumerate() {
        let slot = s.slots.iter().flatten().find(|x| x.id == id).copied().unwrap();
        s.comp.place(slot.comp, slot.conn, (k as i32) * 50, 0).unwrap();
    }
    assert!(matches!(s.step(), Step::Flipped { .. }));
    assert!(s.mem.max_mapped <= MAPPED, "never more than {MAPPED} mapped, saw {}", s.mem.max_mapped);
    // topmost (B's, at x 100..300) wins where it covers; below it the next
    assert_eq!(at(&s.out, 1, 150, 10), 0x3333);
    assert_eq!(at(&s.out, 1, 75, 10), 0x2222);
    assert_eq!(at(&s.out, 1, 10, 10), 0x1111);
}

#[test]
fn a_mapping_refusal_retries_and_keeps_the_damage() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 50, 50);
    paint(&mut s, A, id, 7);
    s.mem.mapped = vec![900, 901]; // both windows taken by someone else
    assert_eq!(s.step(), Step::Retry(err::ENOSPC));
    assert!(s.out.flips.is_empty());
    s.mem.mapped.clear();
    assert!(matches!(s.step(), Step::Flipped { .. }));
}

#[test]
fn a_refused_flip_keeps_the_damage_too() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 50, 50);
    paint(&mut s, A, id, 7);
    s.out.fail = Some(Fail::Refused);
    assert_eq!(s.step(), Step::Retry(err::EBUSY));
    s.out.fail = None;
    assert!(matches!(s.step(), Step::Flipped { .. }));
}

#[test]
fn requests_are_validated_at_the_boundary() {
    let mut s = service();
    let mk = |w, h, format| Request::SurfaceCreate { width: w, height: h, format };
    assert_eq!(s.call(A, mk(100, 100, PixelFormat::Rgb565)).unwrap_err(), err::EINVAL, "upright is refused");
    assert_eq!(s.call(A, mk(721, 10, PixelFormat::Rgb565Panel)).unwrap_err(), err::EINVAL);
    assert_eq!(s.call(A, mk(10, 721, PixelFormat::Rgb565Panel)).unwrap_err(), err::EINVAL);
    let (id, _) = create(&mut s, A, 100, 50);
    let dmg = |surface, x, y, w, h| Request::Damage { surface, rect: WRect { x, y, w, h } };
    assert!(s.call(A, dmg(id, 99, 49, 1, 1)).is_ok());
    for bad in [dmg(id, 0, 0, 101, 50), dmg(id, 0, 0, 100, 51), dmg(id, 100, 0, 1, 1)] {
        assert_eq!(s.call(A, bad).unwrap_err(), err::EINVAL, "{bad:?}");
    }
    // another connection's id is no id at all
    assert_eq!(s.call(B, dmg(id, 0, 0, 1, 1)).unwrap_err(), err::ENOENT);
    assert_eq!(s.call(B, Request::Present { surface: id }).unwrap_err(), err::ENOENT);
    assert_eq!(s.call(B, Request::SurfaceRelease { surface: id }).unwrap_err(), err::ENOENT);
    assert_eq!(s.call(A, Request::Present { surface: id + 99 }).unwrap_err(), err::ENOENT);
}

fn make(s: &mut Service<Mem, Out>, who: Caller) -> Result<(Reply, Option<u32>), isize> {
    s.call(who, Request::SurfaceCreate { width: 10, height: 10, format: PixelFormat::Rgb565Panel })
}

#[test]
fn a_process_holds_its_surfaces_however_many_connections_it_opens() {
    // one pid, three connections: so many in total, not per connection
    for (system, most) in [(true, PER_CONN), (false, PER_APP)] {
        let mut s = service();
        let on = |conn| Caller { conn, pid: 10, shell: false, system };
        for conn in 0..most as u32 {
            make(&mut s, on(1 + conn)).unwrap();
        }
        assert_eq!(make(&mut s, on(1)).unwrap_err(), err::ENOSPC);
        assert_eq!(make(&mut s, on(3)).unwrap_err(), err::ENOSPC, "a new connection does not reset the count");
        // another process is unaffected
        make(&mut s, B).unwrap();
    }
}

#[test]
fn the_last_free_slot_is_the_shells() {
    let home = Caller { conn: 9, pid: 90, shell: true, system: true };
    let core = |pid| Caller { conn: pid, pid, shell: false, system: true };
    let mut s = service();
    for pid in 100..110 {
        let _ = make(&mut s, core(pid));
    }
    assert_eq!(s.slots.iter().flatten().count(), SLOTS - 1, "without Home they stop one short");
    assert!(make(&mut s, home).is_ok(), "the shell still gets one");
    // apps from the card stop before that, however many processes they are
    let mut s = service();
    for pid in 100..110 {
        let _ = make(&mut s, Caller { system: false, ..core(pid) });
    }
    assert_eq!(s.slots.iter().flatten().count(), APP_SLOTS);
    assert!(make(&mut s, home).is_ok());
}

#[test]
fn a_focus_change_is_reported_once_and_rearmed_after_a_failed_send() {
    let mut s = service();
    assert_eq!(s.take_focus_change(), Some(0), "the first call reports the state (nobody)");
    assert_eq!(s.take_focus_change(), None);
    let (a, _) = create(&mut s, HOME, 100, 100);
    paint(&mut s, HOME, a, 1);
    assert_eq!(s.take_focus_change(), Some(A.pid), "the shell's first present gave it focus");
    assert_eq!(s.take_focus_change(), None);
    // the shell moves it
    let (b, _) = create(&mut s, B, 100, 100);
    paint(&mut s, B, b, 2);
    assert_eq!(s.take_focus_change(), None, "B did not take it");
    s.call(Caller { shell: true, system: true, ..A }, Request::Focus { pid: B.pid }).unwrap();
    assert_eq!(s.take_focus_change(), Some(B.pid));
    s.refocus();
    assert_eq!(s.take_focus_change(), Some(B.pid), "re-armed");
    // the focused process goes
    s.peer_closed(B.conn);
    assert_eq!(s.take_focus_change(), Some(A.pid));
    s.peer_closed(A.conn);
    assert_eq!(s.take_focus_change(), Some(0));
}

#[test]
fn the_size_comes_from_the_memory_not_from_an_assumed_pool() {
    let mut s = service();
    s.mem.limit = 16 * 1024; // the small SHM pool of today
    let r = s.call(A, Request::SurfaceCreate { width: 400, height: 400, format: PixelFormat::Rgb565Panel });
    assert_eq!(r.unwrap_err(), err::ENOMEM, "the memory says no and nothing is left half made");
    assert!(s.slots.iter().all(Option::is_none) && s.mem.objs.is_empty());
    assert!(s.call(A, Request::SurfaceCreate { width: 60, height: 60, format: PixelFormat::Rgb565Panel }).is_ok());
}

#[test]
fn release_and_peer_close_revoke_the_memory() {
    let mut s = service();
    let (a1, _) = create(&mut s, CORE, 10, 10);
    let (_, _) = create(&mut s, CORE, 10, 10);
    let (b1, _) = create(&mut s, B, 10, 10);
    s.call(CORE, Request::SurfaceRelease { surface: a1 }).unwrap();
    assert_eq!(s.mem.revoked.len(), 1);
    s.peer_closed(CORE.conn);
    assert_eq!(s.mem.revoked.len(), 2);
    assert!(s.slots.iter().flatten().all(|x| x.conn == B.conn));
    assert_eq!(s.call(B, Request::Present { surface: b1 }).map(|r| r.0), Ok(Reply::Presented { frame: 1 }));
    // lost notices: whoever is not vouched for goes
    s.peer_lost(|_| false);
    assert!(s.slots.iter().all(Option::is_none));
    assert!(s.mem.objs.is_empty(), "every object was destroyed");
}

#[test]
fn events_are_pulled_one_at_a_time_by_their_connection() {
    let mut s = service();
    let (id, _) = create(&mut s, A, 10, 10);
    assert_eq!(s.call(A, Request::EventPoll).unwrap().0, Reply::Event(None));
    let ev = Event::Configure { surface: id, width: 8, height: 8 };
    assert!(s.push_event(A.conn, ev));
    assert!(s.push_event(A.conn, Event::Close { surface: id }));
    assert_eq!(s.call(B, Request::EventPoll).unwrap().0, Reply::Event(None), "not B's");
    assert_eq!(s.call(A, Request::EventPoll).unwrap().0, Reply::Event(Some(ev)));
    assert_eq!(s.call(A, Request::EventPoll).unwrap().0, Reply::Event(Some(Event::Close { surface: id })));
    assert_eq!(s.call(A, Request::EventPoll).unwrap().0, Reply::Event(None));
    assert!(!s.push_event(A.conn, Event::Close { surface: 999 }), "no such surface");
}

/// The connections `signal` tells now, each of them told.
fn told(s: &mut Service<Mem, Out>) -> Vec<u32> {
    let mut to = vec![];
    s.signal(|conn| {
        to.push(conn);
        true
    });
    to
}

/// #876: whoever got an event is told once, with two surfaces too, and nobody else is.
#[test]
fn a_queued_event_is_one_signal_to_its_own_client() {
    let mut s = service();
    let (a, _) = create(&mut s, CORE, 10, 10);
    let (a2, _) = create(&mut s, CORE, 10, 10);
    let (b, _) = create(&mut s, B, 10, 10);
    assert_eq!(told(&mut s), [], "nothing queued");
    assert!(!s.push_event(CORE.conn, Event::Close { surface: b }), "not its surface");
    assert_eq!(told(&mut s), [], "and nobody is told");
    assert!(s.push_event(CORE.conn, Event::Close { surface: a }));
    assert!(s.push_event(CORE.conn, Event::Close { surface: a2 }));
    assert_eq!(told(&mut s), [CORE.conn]);
    assert_eq!(told(&mut s), [], "once");
    assert!(s.push_event(CORE.conn, Event::Close { surface: a }));
    assert!(s.push_event(B.conn, Event::Close { surface: b }));
    assert_eq!(told(&mut s), [CORE.conn, B.conn]);
}

#[test]
fn a_signal_that_could_not_go_out_comes_again_until_the_surface_ends() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 10, 10);
    let (b, _) = create(&mut s, B, 10, 10);
    assert!(s.push_event(A.conn, Event::Close { surface: a }));
    assert!(s.push_event(B.conn, Event::Close { surface: b }));
    s.signal(|conn| conn == B.conn);
    assert_eq!(told(&mut s), [A.conn], "A's was refused, B's went out");
    assert!(s.push_event(A.conn, Event::Close { surface: a }));
    assert!(s.push_event(B.conn, Event::Close { surface: b }));
    s.signal(|_| false);
    s.call(A, Request::SurfaceRelease { surface: a }).unwrap();
    s.peer_closed(B.conn);
    assert_eq!(told(&mut s), [], "both surfaces are gone, with their events");
}

#[test]
fn focus_falls_back_to_the_shell_and_only_the_shell_moves_it() {
    let mut s = service();
    let (a, _) = create(&mut s, HOME, 100, 100);
    paint(&mut s, HOME, a, 1);
    let (b, _) = create(&mut s, B, 100, 100);
    paint(&mut s, B, b, 2);
    assert_eq!(s.focus_pid(), Some(A.pid), "B created and presented later and did not take it");
    assert_eq!(s.focus_to(false, B.conn, b), Err(err::EPERM));
    assert_eq!(s.focus_pid(), Some(A.pid));
    s.focus_to(true, B.conn, b).unwrap();
    assert_eq!(s.focus_pid(), Some(B.pid));
    s.peer_closed(B.conn);
    assert_eq!(s.focus_pid(), Some(A.pid), "back to the shell when the holder goes");
}

#[test]
fn display_info_describes_the_panel() {
    let mut s = service();
    let Reply::Display(d) = s.call(A, Request::DisplayInfo).unwrap().0 else { panic!() };
    assert_eq!((d.width, d.height, d.format), (720, 720, PixelFormat::Rgb565Panel));
}

#[test]
fn damage_rows_mirror_the_columns() {
    let mut d = crate::compose::Damage::EMPTY;
    assert_eq!(damage_rows(&d), None);
    d.add(Rect::new(0, 0, 100, 5));
    assert_eq!(damage_rows(&d), Some((620, 100)));
    d.add(Rect::new(700, 0, 20, 5));
    assert_eq!(damage_rows(&d), Some((0, 720)), "the union of both");
}

#[test]
fn an_undelivered_create_reply_closes_its_handle_and_frees_the_surface() {
    let mut s = service();
    let req = Request::SurfaceCreate { width: 10, height: 10, format: PixelFormat::Rgb565Panel };
    // many clients that vanish mid-create must not exhaust anything
    for conn in 1..=50u32 {
        let who = Caller { conn, pid: conn, shell: false, system: false };
        let (rep, handle) = s.call(who, req).unwrap();
        assert_eq!(s.mem.open_handles.len(), 1);
        s.undelivered(who, &rep, handle);
        assert!(s.mem.open_handles.is_empty(), "handle leaked for client {conn}");
        assert!(s.slots.iter().all(Option::is_none), "surface kept for client {conn}");
        assert!(s.mem.objs.is_empty(), "memory kept for client {conn}");
    }
    // a delivered reply keeps both
    let (rep, handle) = s.call(A, req).unwrap();
    assert!(handle.is_some() && matches!(rep, Reply::Surface(_)));
    assert_eq!(s.mem.open_handles.len(), 1);
}

#[test]
fn a_surface_ended_before_delivery_is_confirmed_closes_its_client_handle() {
    // the backstop: the glue never learned the reply's fate, so release or peer close reclaims the handle
    let mut s = service();
    let (id, _) = create(&mut s, CORE, 10, 10);
    let (id2, _) = create(&mut s, CORE, 10, 10);
    assert_eq!(s.mem.open_handles.len(), 2);
    s.call(CORE, Request::SurfaceRelease { surface: id }).unwrap();
    assert_eq!(s.mem.open_handles.len(), 1, "release closed its handle");
    s.peer_closed(CORE.conn);
    assert!(s.mem.open_handles.is_empty(), "peer close closed the other ({id2})");
}

#[test]
fn a_delivered_handle_is_not_closed_again() {
    let mut s = service();
    let req = Request::SurfaceCreate { width: 10, height: 10, format: PixelFormat::Rgb565Panel };
    let (rep, handle) = s.call(A, req).unwrap();
    s.delivered(A, &rep);
    // the handle moved to the client: it is no longer in our table, so a later release must not close that value
    s.mem.open_handles.clear();
    let Reply::Surface(info) = rep else { panic!() };
    s.call(A, Request::SurfaceRelease { surface: info.surface }).unwrap();
    assert!(s.mem.closed.is_empty(), "closed {:?} after delivery (handle {handle:?})", s.mem.closed);
}

const SHELL: Caller = Caller { conn: 9, pid: 90, shell: true, system: true };

#[test]
fn the_shell_is_derived_from_attested_capabilities_only() {
    use lichen_abi::manifest::{cap, effective_caps, Origin};
    // an SD app cannot hold cap::SHELL, whatever its manifest asks
    let sd = effective_caps(cap::ALL, Origin::Sd);
    use lichen_abi::kobj::recv;
    assert!(!Caller::attested(1, 10, sd, 0).shell);
    assert!(!Caller::attested(1, 10, 0, 0).shell);
    assert!(Caller::attested(1, 10, effective_caps(cap::SHELL, Origin::System), recv::SYSTEM).shell);
    // a core app is one by the kernel's flag, not by what it may do
    assert!(!Caller::attested(1, 10, cap::ALL, recv::PEER_CLOSED | recv::PEER_LOST).system);
    assert!(Caller::attested(1, 10, 0, recv::SYSTEM).system);
}

#[test]
fn focus_is_refused_for_everyone_but_the_shell() {
    let mut s = service();
    let (a, _) = create(&mut s, HOME, 100, 100);
    paint(&mut s, HOME, a, 1);
    let (b, _) = create(&mut s, B, 100, 100);
    paint(&mut s, B, b, 2);
    for who in [A, B, Caller { conn: 3, pid: 30, shell: false, system: false }] {
        assert_eq!(s.call(who, Request::Focus { pid: B.pid }).unwrap_err(), err::EPERM);
        assert_eq!(s.call(who, Request::Focus { pid: who.pid }).unwrap_err(), err::EPERM, "not even its own");
    }
    assert_eq!(s.focus_pid(), Some(A.pid));
    assert_eq!(s.want_focus, None, "a refused request leaves nothing waiting");
}

#[test]
fn the_shell_raises_and_focuses_a_launched_childs_surface() {
    let mut s = service();
    // Home (A) owns the screen; the child (B) creates and shows its surface below it
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    let (child, _) = create(&mut s, B, 200, 200);
    paint(&mut s, B, child, 0x2222);
    assert_eq!(s.focus_pid(), Some(A.pid));
    assert!(matches!(s.step(), Step::Flipped { .. }));
    assert_eq!(at(&s.out, 1, 50, 50), 0x1111, "the child is behind Home");
    // the shell (Home itself holds cap::SHELL) names the child's pid
    let shell_home = Caller { shell: true, system: true, ..A };
    assert_eq!(s.call(shell_home, Request::Focus { pid: B.pid }).map(|r| r.0), Ok(Reply::Focused));
    assert_eq!(s.focus_pid(), Some(B.pid));
    s.out.land();
    assert!(matches!(s.step(), Step::Flipped { .. }));
    assert_eq!(at(&s.out, 0, 50, 50), 0x2222, "raised over Home");
    // the child ends: focus falls back to Home's surface
    s.peer_closed(B.conn);
    assert_eq!(s.focus_pid(), Some(A.pid));
}

#[test]
fn a_focus_request_waits_for_the_childs_first_present() {
    let mut s = service();
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    let shell_home = Caller { shell: true, system: true, ..A };
    // the child has no surface yet
    s.call(shell_home, Request::Focus { pid: B.pid }).unwrap();
    assert_eq!(s.focus_pid(), Some(A.pid));
    let (child, _) = create(&mut s, B, 100, 100);
    assert_eq!(s.focus_pid(), Some(A.pid), "created is not shown");
    paint(&mut s, B, child, 0x2222);
    assert_eq!(s.focus_pid(), Some(B.pid), "the first present takes the waiting focus");
    assert_eq!(s.want_focus, None);
    // a later surface of another process does not
    let (c, _) = create(&mut s, SHELL, 50, 50);
    paint(&mut s, SHELL, c, 3);
    assert_eq!(s.focus_pid(), Some(B.pid));
}

#[test]
fn pid_zero_cancels_and_a_vanished_process_clears_the_wait() {
    let mut s = service();
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 1);
    let shell_home = Caller { shell: true, system: true, ..A };
    s.call(shell_home, Request::Focus { pid: B.pid }).unwrap();
    assert_eq!(s.want_focus, Some(B.pid));
    s.call(shell_home, Request::Focus { pid: 0 }).unwrap();
    assert_eq!(s.want_focus, None);
    // a wait whose process then ends is dropped, so it cannot grab focus for a later pid reuse
    let (child, _) = create(&mut s, B, 50, 50);
    s.call(shell_home, Request::Focus { pid: B.pid }).unwrap();
    s.peer_closed(B.conn);
    let _ = child;
    assert_eq!(s.want_focus, None);
}

#[test]
fn an_app_that_shows_first_or_is_left_on_top_takes_no_focus() {
    let mut s = service();
    // no shell yet: an app's first present does not take input
    let (b, _) = create(&mut s, B, 100, 100);
    paint(&mut s, B, b, 2);
    assert_eq!(s.focus_pid(), None, "focus-follows-topmost gave B the keys");
    let (home, _) = create(&mut s, HOME, 100, 100);
    paint(&mut s, HOME, home, 1);
    assert_eq!(s.focus_pid(), Some(HOME.pid), "the shell's first present takes it");
    // another app comes and goes: when the holder (a launched app) ends, the shell gets it back, not the topmost app
    let (c, _) = create(&mut s, Caller { conn: 3, pid: 30, shell: false, system: false }, 100, 100);
    paint(&mut s, Caller { conn: 3, pid: 30, shell: false, system: false }, c, 3);
    s.call(HOME, Request::Focus { pid: 30 }).unwrap();
    assert_eq!(s.focus_pid(), Some(30));
    s.peer_closed(3);
    assert_eq!(s.focus_pid(), Some(HOME.pid), "B was below, and is not the shell");
}

#[test]
fn the_system_raise_returns_focus_to_the_shell_from_any_app() {
    let mut s = service();
    assert_eq!(s.system_raise(), Err(err::ENOENT), "no shell surface yet");
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    let (b, _) = create(&mut s, B, 200, 200);
    paint(&mut s, B, b, 0x2222);
    s.call(HOME, Request::Focus { pid: B.pid }).unwrap();
    assert_eq!(s.focus_pid(), Some(B.pid));
    assert_eq!(s.system_raise(), Ok(()));
    assert_eq!(s.focus_pid(), Some(HOME.pid), "a hung app cannot keep the keyboard");
    assert!(matches!(s.step(), Step::Flipped { .. }));
    assert_eq!(at(&s.out, 1, 50, 50), 0x1111, "and Home is on top again");
}

fn subscribe(s: &mut Service<Mem, Out>, who: Caller, surface: u32, done: bool) -> Result<(Reply, Option<u32>), isize> {
    s.call(who, Request::Subscribe { surface, done })
}

fn poll(s: &mut Service<Mem, Out>, who: Caller) -> Option<Event> {
    let Ok((Reply::Event(e), _)) = s.call(who, Request::EventPoll) else { panic!("poll") };
    e
}

#[test]
fn present_done_comes_only_to_a_subscriber_once_the_frame_is_composed_and_queued() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 100, 80);
    let (b, _) = create(&mut s, B, 100, 40);
    assert_eq!(subscribe(&mut s, A, a, true), Ok((Reply::Subscribed, None)));
    paint(&mut s, A, a, 1);
    paint(&mut s, B, b, 2);
    assert_eq!(poll(&mut s, A), None, "not before the frame is composed");
    assert_eq!(told(&mut s), [], "and no signal");
    assert_eq!(s.step(), Step::Flipped { rows: 720 });
    assert_eq!(told(&mut s), [A.conn], "the subscriber is told, B is not");
    let Some(Event::PresentDone { surface, frame }) = poll(&mut s, A) else { panic!("no PresentDone") };
    assert_eq!(surface, a);
    assert!(frame >= 1);
    assert_eq!(poll(&mut s, A), None, "once");
    assert_eq!(poll(&mut s, B), None, "B never asked, and A's event is not B's");
    // the frame on the glass reports nothing more
    s.out.land();
    assert_eq!(s.step(), Step::Idle);
    assert_eq!(poll(&mut s, A), None);
}

#[test]
fn a_present_while_a_flip_is_pending_is_reported_by_the_flip_that_shows_it() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 100, 80);
    subscribe(&mut s, A, a, true).unwrap();
    paint(&mut s, A, a, 1);
    assert_eq!(s.step(), Step::Flipped { rows: 720 });
    poll(&mut s, A).expect("the first");
    paint(&mut s, A, a, 2);
    assert_eq!(s.step(), Step::Idle, "a flip is pending");
    assert_eq!(poll(&mut s, A), None, "so the second frame is not done");
    s.out.land();
    assert_eq!(s.step(), Step::Flipped { rows: 720 });
    assert!(matches!(poll(&mut s, A), Some(Event::PresentDone { .. })));
}

#[test]
fn a_client_that_never_polls_costs_one_event_slot_and_sees_the_newest_frame() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 100, 80);
    let (b, _) = create(&mut s, B, 100, 80);
    subscribe(&mut s, A, a, true).unwrap();
    // B has an event waiting that the flood must not evict
    assert!(s.push_event(B.conn, Event::Close { surface: b }));
    let mut newest = 0;
    for i in 0..40u16 {
        paint(&mut s, A, a, i);
        s.step();
        s.out.land();
        if let Some(Event::PresentDone { frame, .. }) =
            s.events.iter().flatten().find(|(c, _)| *c == A.conn).map(|e| e.1)
        {
            newest = frame;
        }
    }
    assert_eq!(s.events.iter().flatten().filter(|(c, _)| *c == A.conn).count(), 1, "one slot");
    assert!(newest > 20, "the newest frame, not the first: {newest}");
    assert_eq!(poll(&mut s, B), Some(Event::Close { surface: b }), "B's event survived");
}

#[test]
fn subscribing_is_per_surface_off_by_default_and_refuses_other_clients_surfaces() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 100, 80);
    paint(&mut s, A, a, 1);
    s.step();
    assert_eq!(poll(&mut s, A), None, "off by default");
    assert_eq!(subscribe(&mut s, B, a, true), Err(err::ENOENT), "not B's surface");
    assert_eq!(subscribe(&mut s, A, 999, true), Err(err::ENOENT));
    subscribe(&mut s, A, a, true).unwrap();
    subscribe(&mut s, A, a, false).unwrap();
    s.out.land();
    paint(&mut s, A, a, 2);
    s.step();
    assert_eq!(poll(&mut s, A), None, "switched off again");
}

#[test]
fn a_present_with_nothing_to_show_is_still_reported() {
    let mut s = service();
    let (a, _) = create(&mut s, A, 100, 80);
    subscribe(&mut s, A, a, true).unwrap();
    paint(&mut s, A, a, 1);
    s.step();
    s.out.land();
    s.step();
    s.out.land();
    poll(&mut s, A).expect("the first frame");
    // present again without damage: no compose is needed, the client must still be paced
    s.call(A, Request::Present { surface: a }).unwrap();
    assert_eq!(s.step(), Step::Idle);
    assert!(matches!(poll(&mut s, A), Some(Event::PresentDone { .. })));
}

// ---- the banner (#953) ----

fn card(id: u32, title: &str) -> Card {
    use crate::words::Words;
    Card { id, light: false, app: Words::clean("poster"), title: Words::clean(title), text: Words::clean("hello") }
}

/// Step until nothing is left to compose; every flip lands.
fn settle(s: &mut Service<Mem, Out>) {
    while let Step::Flipped { .. } = s.step() {
        s.out.land();
    }
}

#[test]
fn a_banner_covers_a_running_app_takes_nothing_from_it_and_leaves_its_frame_whole() {
    let mut s = service();
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    let (app, _) = create(&mut s, B, 720, 720);
    paint(&mut s, B, app, 0x2222);
    s.call(HOME, Request::Focus { pid: 20 }).unwrap();
    settle(&mut s);
    let whole = |s: &Service<Mem, Out>, c: u16| s.out.glass[s.out.front].iter().all(|&p| p == c);
    assert!(whole(&s, 0x2222));
    let focus = s.focus_pid();

    let c = card(1, "Town square");
    let r = banner::rect(&c);
    assert!(s.set_banner(Some(c)));
    assert!(!s.set_banner(Some(c)), "the same banner costs nothing");
    settle(&mut s);
    let (x, y) = (r.x as u32, r.y as u32);
    assert_ne!(at(&s.out, s.out.front, x, y), 0x2222, "the glass shows it");
    assert_eq!(at(&s.out, s.out.front, x, y + r.h), 0x2222, "and only it");
    assert_eq!((s.focus_pid(), s.comp.unshown()), (focus, false));

    // the app keeps drawing under it, in part and whole
    paint(&mut s, B, app, 0x3333);
    settle(&mut s);
    let mut drawn = std::vec![0x3333u16; (WIDTH * HEIGHT) as usize];
    banner::draw(&mut drawn, &c, Rect::SCREEN);
    assert!(s.out.glass[s.out.front] == drawn);
    // ... and neither a surface raised over it nor hold-Esc takes its place in the stack
    s.system_raise().unwrap();
    settle(&mut s);
    assert_ne!(at(&s.out, s.out.front, x, y), 0x1111);
    s.call(HOME, Request::Focus { pid: 20 }).unwrap();

    assert!(s.set_banner(None));
    settle(&mut s);
    assert!(whole(&s, 0x3333), "the app's own screen, unharmed");
}

#[test]
fn a_shorter_banner_after_a_taller_one_leaves_no_rest_of_it() {
    let mut s = service();
    let (id, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, id, 0x1111);
    s.set_banner(Some(card(1, "Town square")));
    settle(&mut s);
    let mut bare = card(2, "");
    bare.text = crate::words::Words::EMPTY;
    s.set_banner(Some(bare));
    settle(&mut s);
    let mut want = std::vec![0x1111u16; (WIDTH * HEIGHT) as usize];
    banner::draw(&mut want, &bare, Rect::SCREEN);
    assert!(s.out.glass[s.out.front] == want);
}

/// What is on the glass in the middle of the screen once everything is drawn, and who has the keys.
fn seen(s: &mut Service<Mem, Out>) -> (u16, Option<u32>) {
    settle(s);
    s.out.land();
    (at(&s.out, s.out.front, 360, 360), s.focus_pid())
}

/// Focus that falls back to Home brings Home's picture along (#968): keys never go to a screen nobody can see.
#[test]
fn home_is_on_top_whenever_the_focus_falls_back_to_it() {
    let mut s = service();
    let front = Caller { conn: 3, pid: 30, shell: false, system: false };
    let (home, _) = create(&mut s, HOME, 720, 720);
    paint(&mut s, HOME, home, 0x1111);
    // B is opened and then parked
    let (b, _) = create(&mut s, B, 720, 720);
    s.call(HOME, Request::Focus { pid: B.pid }).unwrap();
    paint(&mut s, B, b, 0x2222);
    s.system_raise().unwrap();
    // another app is in front, and B swaps its surface behind it
    let (c, _) = create(&mut s, front, 720, 720);
    s.call(HOME, Request::Focus { pid: front.pid }).unwrap();
    paint(&mut s, front, c, 0x3333);
    s.call(B, Request::SurfaceRelease { surface: b }).unwrap();
    let (b, _) = create(&mut s, B, 720, 720);
    paint(&mut s, B, b, 0x4444);
    assert_eq!(seen(&mut s), (0x3333, Some(front.pid)), "the app in front is not covered");
    s.peer_closed(front.conn);
    assert_eq!(seen(&mut s), (0x1111, Some(HOME.pid)));
    paint(&mut s, B, b, 0x5555);
    assert_eq!(seen(&mut s), (0x1111, Some(HOME.pid)));
    // Home still brings it to the front on purpose, as after a choice in Notices (#956)
    s.call(HOME, Request::Focus { pid: B.pid }).unwrap();
    assert_eq!(seen(&mut s), (0x5555, Some(B.pid)));
}

/// #968: whatever apps from the card hold, a core app finds a place beside Home, and Home finds one after a restart.
#[test]
fn a_core_app_always_finds_a_slot_beside_home() {
    let core = Caller { conn: 3, pid: 30, shell: false, system: true };
    let mut s = service();
    make(&mut s, HOME).unwrap();
    // as many apps from the card as like to, as many surfaces as they like
    for pid in 100..110 {
        for _ in 0..PER_CONN {
            let _ = make(&mut s, Caller { conn: pid, pid, shell: false, system: false });
        }
    }
    assert!(make(&mut s, core).is_ok());
    // it ended: its place is not theirs to take
    s.peer_closed(core.conn);
    assert_eq!(make(&mut s, B).unwrap_err(), err::ENOSPC);
    assert!(make(&mut s, core).is_ok());
    // without Home the last one waits for Home, not for a core app
    let mut s = service();
    for pid in 100..103 {
        make(&mut s, Caller { conn: pid, pid, shell: false, system: pid == 102 }).unwrap();
    }
    assert_eq!(make(&mut s, core).unwrap_err(), err::ENOSPC);
    assert!(make(&mut s, HOME).is_ok());
}

/// #968: an installed app has one picture, so with two of them alive (one parked) nobody is left without: the other app,
/// Home and a core app each get theirs, and an app that ends gives its place back.
#[test]
fn a_parked_app_leaves_a_place_for_the_next_one() {
    let core = Caller { conn: 3, pid: 30, shell: false, system: true };
    let mut s = service();
    make(&mut s, HOME).unwrap();
    let parked = Caller { conn: 4, pid: 40, ..B };
    make(&mut s, parked).unwrap();
    let made = s.mem.objs.len();
    assert_eq!(make(&mut s, parked).unwrap_err(), err::ENOSPC, "a second picture");
    assert_eq!(make(&mut s, Caller { conn: 5, ..parked }).unwrap_err(), err::ENOSPC, "over another connection");
    assert_eq!(s.mem.objs.len(), made, "a refusal costs no memory");
    let (Reply::Surface(next), _) = make(&mut s, B).expect("the next app starts") else { panic!() };
    make(&mut s, core).expect("a core app beside all of them");
    // the app in front takes a picture of another size: the old one goes first
    s.call(B, Request::SurfaceRelease { surface: next.surface }).unwrap();
    make(&mut s, B).unwrap();
    // the parked one ends, and the app after it finds the place
    s.peer_closed(parked.conn);
    make(&mut s, Caller { conn: 6, pid: 60, ..B }).unwrap();
}
