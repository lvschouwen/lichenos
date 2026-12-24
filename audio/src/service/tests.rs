use super::*;
use core::sync::atomic::{AtomicU32, Ordering};
use lichen_abi::svc::notice::Level;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

/// The shared memory as the kernel gives it: objects by key, `MAPPED` windows, handles that must be given back.
#[derive(Default)]
pub(crate) struct Fake {
    blocks: BTreeMap<u32, Vec<AtomicU32>>,
    mapped: Vec<u32>,
    handles: Vec<u32>,
    next: u32,
    fail_map: bool,
    pub(crate) now: u64,
}

impl Mem for Fake {
    fn now_us(&self) -> u64 {
        self.now
    }
    fn create(&mut self, bytes: u32) -> Result<u32, isize> {
        assert!(self.blocks.len() < 4, "the kernel gives a process four objects");
        self.next += 1;
        self.blocks.insert(self.next, (0..bytes / 4).map(|_| AtomicU32::new(0)).collect());
        Ok(self.next)
    }
    fn client_handle(&mut self, key: u32) -> Result<u32, isize> {
        self.handles.push(1000 + key);
        Ok(1000 + key)
    }
    fn close_handle(&mut self, handle: u32) {
        let at = self.handles.iter().position(|h| *h == handle).expect("closed once");
        self.handles.remove(at);
    }
    fn map(&mut self, key: u32) -> Result<(), isize> {
        assert!(!self.mapped.contains(&key), "mapped twice");
        if self.fail_map || self.mapped.len() == MAPPED {
            return Err(err::ENOSPC);
        }
        self.mapped.push(key);
        Ok(())
    }
    fn unmap(&mut self, key: u32) {
        let at = self.mapped.iter().position(|k| *k == key).expect("unmapped once");
        self.mapped.remove(at);
    }
    fn block(&self, key: u32) -> Option<Block<'_>> {
        self.mapped.contains(&key).then(|| view(&self.blocks[&key]))
    }
    fn destroy(&mut self, key: u32) {
        self.mapped.retain(|k| *k != key);
        self.blocks.remove(&key).expect("destroyed once");
    }
}

fn view(words: &[AtomicU32]) -> Block<'_> {
    assert_eq!(words.len() * 4, BLOCK_BYTES);
    // SAFETY: a whole block of atomics, 4-aligned, borrowed for as long as the view lives.
    unsafe { Block::from_raw(words.as_ptr().cast_mut().cast()) }
}

/// An app: its connection, and its view of its block.
#[derive(Clone, Copy)]
pub(crate) struct App {
    who: Caller,
    key: u32,
}

/// Everything an app from the card can hold.
const SD: u32 = manifest::effective_caps(u32::MAX, manifest::Origin::Sd);
pub(crate) const A: Caller = Caller { conn: 11, pid: 0x101, caps: SD };
pub(crate) const B: Caller = Caller { conn: 22, pid: 0x202, caps: 0 };
/// The service that keeps the notices.
pub(crate) const KEEPER: Caller = Caller { conn: 33, pid: 0x303, caps: manifest::cap::NOTICES };

pub(crate) struct Rig {
    pub(crate) svc: Service<Fake>,
}

impl Rig {
    /// A service with a sound output, full volume, and `front` in front.
    pub(crate) fn new(front: Caller) -> Rig {
        let mut svc = Service::new(Fake::default());
        svc.set_present(true);
        svc.set_master(VOLUME_MAX);
        svc.set_focus(front.pid);
        Rig { svc }
    }
    /// The first stream of a connection.
    pub(crate) fn app(&mut self, who: Caller, rate: u32) -> App {
        let r = self.svc.call(who, Request::Open { rate, volume: VOLUME_MAX }).unwrap();
        let (Reply::Opened { stream: 0, block: true }, Some(h)) = r else { panic!("{r:?}") };
        App { who, key: h - 1000 }
    }
    fn more(&mut self, app: App, rate: u32) -> u8 {
        match self.svc.call(app.who, Request::Open { rate, volume: VOLUME_MAX }).unwrap() {
            (Reply::Opened { stream, block: false }, None) => stream,
            r => panic!("{r:?}"),
        }
    }
    pub(crate) fn ring(&self, app: App, stream: u8) -> Ring<'_> {
        view(&self.svc.mem.blocks[&app.key]).ring(stream).unwrap()
    }
    pub(crate) fn start(&mut self, app: App, stream: u8, last: bool) {
        assert_eq!(self.svc.call(app.who, Request::Start { stream, last }), Ok((Reply::Started, None)));
    }
    /// Fills the ring of the first stream of `who`'s connection with `level`.
    pub(crate) fn feed(&self, who: Caller, level: i16) {
        let key = self.svc.clients.iter().flatten().find(|c| c.conn == who.conn).unwrap().key;
        self.ring(App { who, key }, 0).push(&[level; RING_FRAMES]);
    }
    pub(crate) fn events(&mut self, who: Caller) -> Events {
        match self.svc.call(who, Request::Events) {
            Ok((Reply::Events(e), None)) => e,
            r => panic!("{r:?}"),
        }
    }
    fn hear(&mut self, parts: usize) -> Vec<i16> {
        let mut all = Vec::new();
        for _ in 0..parts {
            let mut out = [0; PART];
            self.svc.render(&mut out);
            all.extend(out);
        }
        all
    }
    /// Plays until nothing is left; how many parts that took.
    fn drain(&mut self) -> usize {
        let mut n = 0;
        while self.svc.active() {
            self.hear(1);
            n += 1;
            assert!(n < 10_000, "it never ends");
        }
        n
    }
}

fn jump(s: &[i16]) -> i32 {
    s.windows(2).map(|w| (i32::from(w[1]) - i32::from(w[0])).abs()).max().unwrap_or(0)
}

#[test]
fn an_effect_is_heard_and_ends_by_itself() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    assert!(!r.svc.active(), "an open stream alone runs nothing");
    r.ring(a, 0).push(&[8000; 1000]);
    r.start(a, 0, true);
    assert!(r.svc.active() && r.ring(a, 0).playing());
    let out = r.hear(8);
    assert_eq!((out[500], out[959]), (8000, 8000));
    let left = r.drain();
    assert!(left < 5, "{left}");
    assert!(!r.ring(a, 0).playing());
    assert_eq!(r.ring(a, 0).room(), RING_FRAMES);
    assert_eq!(r.events(A), Events { audible: true, room: 0, dry: 0, ended: 1 });
    assert_eq!(r.events(A), Events { audible: true, ..Events::default() }, "told once");
    assert!(r.svc.mem.mapped.is_empty(), "no window is held while nothing plays");
    // and again on the same stream
    r.ring(a, 0).push(&[5; 10]);
    r.start(a, 0, true);
    assert!(r.svc.active());
}

#[test]
fn a_fed_stream_has_no_gap_and_asks_for_more_at_half() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    let mut count = 0i16;
    let feed = |r: &Rig, count: &mut i16| {
        let n = r.ring(a, 0).room();
        let s: Vec<i16> = (0..n).map(|i| (*count as usize + i) as i16 & 0x3FF).collect();
        *count = (*count as usize + r.ring(a, 0).push(&s)) as i16 & 0x3FF;
    };
    feed(&r, &mut count);
    r.start(a, 0, false);
    let (mut heard, mut asked) = (Vec::new(), 0);
    for _ in 0..400 {
        heard.extend(r.hear(1));
        let mut told = vec![];
        r.svc.signal(|c| {
            told.push(c);
            true
        });
        if !told.is_empty() {
            assert_eq!(told, [A.conn]);
            assert_eq!(r.events(A), Events { audible: true, room: 1, ..Events::default() });
            asked += 1;
            feed(&r, &mut count);
        }
    }
    // 48,000 samples at about 2,100 a time
    assert!((20..=25).contains(&asked), "{asked}");
    // past the ramp every sample is there, in order
    let bad = heard[300..].windows(2).filter(|w| (w[0] + 1) & 0x3FF != w[1]).count();
    assert_eq!(bad, 0);
}

#[test]
fn room_is_told_once_until_the_app_wrote() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[1; 1000]);
    r.start(a, 0, false);
    r.hear(1);
    assert_eq!(r.events(A).room, 1, "little was written: there is room at once");
    r.hear(2);
    assert_eq!(r.events(A).room, 0, "told already");
    r.ring(a, 0).push(&[1; 100]);
    r.hear(1);
    assert_eq!(r.events(A).room, 1, "it wrote and there is still room");
}

#[test]
fn a_starved_stream_is_dry_then_ends_and_starts_again() {
    let mut r = Rig::new(A);
    let a = r.app(A, 16_000);
    r.ring(a, 0).push(&[3000; 160]);
    r.start(a, 0, false);
    r.hear(6);
    assert_eq!(r.events(A), Events { audible: true, room: 1, dry: 1, ended: 0 });
    // samples that come in time go on without a start, and the next gap is a new one
    r.ring(a, 0).push(&[3000; 160]);
    let out = r.hear(6);
    assert!(out.contains(&3000) && r.events(A).dry == 1);
    let parts = r.drain();
    assert!((70..=usize::from(STARVED_PARTS)).contains(&parts), "{parts}");
    assert_eq!(r.events(A).ended, 1);
    assert!(!r.ring(a, 0).playing());
    r.ring(a, 0).push(&[3000; 600]);
    r.start(a, 0, false);
    assert!(r.hear(12).contains(&3000));
}

#[test]
fn an_app_out_of_front_is_held_and_goes_on_where_it_was() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    let ramp: Vec<i16> = (0..4000).collect();
    r.ring(a, 0).push(&ramp);
    r.start(a, 0, false);
    r.hear(10);
    r.svc.signal(|_| true);
    r.svc.set_focus(B.pid);
    let mut told = vec![];
    r.svc.signal(|c| {
        told.push(c);
        true
    });
    assert_eq!(told, [A.conn]);
    assert!(!r.events(A).audible);
    // a short fade, then nothing runs and no window is held
    let mut fade = r.hear(2);
    fade.extend(r.hear(1));
    assert!(jump(&fade[..200]) < 200 && fade[240..].iter().all(|s| *s == 0));
    assert!(!r.svc.active() && r.svc.mem.mapped.is_empty());
    let queued = r.ring(a, 0).room();
    r.hear(100);
    assert_eq!(r.ring(a, 0).room(), queued, "nothing is taken meanwhile");
    assert!(r.ring(a, 0).playing(), "held, not ended");
    r.svc.set_focus(A.pid);
    assert!(r.svc.active() && r.events(A).audible);
    let back = r.hear(4);
    let at = back[479];
    assert!((1200 + 240 + 400..1200 + 240 + 500).contains(&i32::from(at)), "{at}");
}

#[test]
fn effects_do_not_wait_for_the_app_to_come_back() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[9000; 4000]);
    r.start(a, 0, true);
    r.hear(3);
    r.svc.set_focus(B.pid);
    assert_eq!(r.events(A).ended, 1);
    assert_eq!((r.ring(a, 0).room(), r.ring(a, 0).playing()), (RING_FRAMES, false));
    r.drain();
    // one fired in the background is over at once, and its ring is free again
    r.ring(a, 0).push(&[9000; 4000]);
    r.start(a, 0, true);
    assert_eq!((r.events(A).ended, r.ring(a, 0).room()), (1, RING_FRAMES));
    r.svc.set_focus(A.pid);
    assert!(!r.svc.active() && r.hear(4).iter().all(|s| *s == 0));
}

#[test]
fn only_the_app_in_front_is_in_the_mix() {
    let mut r = Rig::new(A);
    let (a, b) = (r.app(A, 48_000), r.app(B, 48_000));
    for (app, v) in [(a, 1000), (b, 20_000)] {
        r.ring(app, 0).push(&[v; 4000]);
        r.start(app, 0, false);
    }
    assert_eq!(r.hear(4)[479], 1000);
    assert_eq!(r.svc.mem.mapped, [a.key]);
    r.svc.set_focus(B.pid);
    let out = r.hear(8);
    assert_eq!(out[959], 20_000);
    assert!(jump(&out) < 400, "from one to the other without a step");
    r.svc.set_focus(0);
    r.drain();
    assert!(r.svc.mem.mapped.is_empty());
}

#[test]
fn eight_loud_streams_are_cut_and_never_wrap() {
    let mut r = Rig::new(A);
    let a = r.app(A, 8_000);
    let other = Caller { conn: 12, ..A };
    for (i, rate) in [11_025, 16_000, 22_050, 32_000, 44_100].into_iter().enumerate() {
        assert_eq!(usize::from(r.more(a, rate)), i + 1);
    }
    let a2 = r.app(other, 48_000);
    // seven of one process, whatever its connections: the eighth sound is one that dies away
    for (app, s) in [(a, 0), (a, 1), (a, 2), (a, 3), (a, 4), (a, 5), (a2, 0)] {
        assert_eq!(r.ring(app, s).push(&[i16::MAX; RING_FRAMES]), RING_FRAMES);
        r.start(app, s, false);
    }
    r.hear(4);
    r.svc.call(other, Request::Close { stream: 0 }).unwrap();
    let again = r.svc.call(other, Request::Open { rate: 48_000, volume: VOLUME_MAX }).unwrap();
    assert_eq!(again, (Reply::Opened { stream: 0, block: false }, None));
    r.ring(a2, 0).push(&[i16::MAX; RING_FRAMES]);
    r.start(a2, 0, false);
    let out = r.hear(6);
    assert!(out.iter().all(|s| *s == i16::MAX));
}

#[test]
fn volumes_multiply_and_move_without_a_step() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[16_000; 4096]);
    r.start(a, 0, false);
    assert_eq!(r.hear(4)[479], 16_000);
    r.svc.call(A, Request::Volume { stream: 0, volume: 50 }).unwrap();
    let out = r.hear(4);
    assert_eq!(out[479], 4_000);
    assert!(jump(&out) < 100);
    r.svc.set_master(50);
    assert_eq!(r.hear(4)[479], 1_000);
    r.svc.set_master(0);
    assert_eq!(r.hear(4)[479], 0);
}

#[test]
fn an_app_that_dies_in_the_middle_makes_no_click_and_leaves_nothing() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.more(a, 16_000);
    r.ring(a, 0).push(&[30_000; 4000]);
    r.start(a, 0, false);
    let mut out = r.hear(4);
    r.svc.peer_closed(A.conn);
    assert!(r.svc.mem.blocks.is_empty() && r.svc.mem.mapped.is_empty(), "the memory goes at once");
    assert!(r.svc.active());
    out.extend(r.hear(4));
    assert!(jump(&out) <= 30_000 / 16 + 1, "a step of {}", jump(&out));
    assert_eq!(*out.last().unwrap(), 0);
    assert!(!r.svc.active());
    assert!(r.svc.streams.iter().all(Option::is_none) && r.svc.clients.iter().all(Option::is_none));
    r.svc.peer_closed(A.conn); // a second notice does nothing
}

#[test]
fn stop_drops_what_is_queued_and_close_gives_the_stream_back() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[7000; 4000]);
    r.start(a, 0, false);
    r.hear(4);
    assert_eq!(r.svc.call(A, Request::Stop { stream: 0 }), Ok((Reply::Stopped, None)));
    assert_eq!((r.ring(a, 0).room(), r.ring(a, 0).playing()), (RING_FRAMES, false));
    assert_eq!(r.events(A), Events { audible: true, ..Events::default() }, "the app did it itself: no news");
    r.drain();
    assert_eq!(r.svc.call(A, Request::Close { stream: 0 }), Ok((Reply::Closed, None)));
    for req in [
        Request::Start { stream: 0, last: false },
        Request::Stop { stream: 0 },
        Request::Volume { stream: 0, volume: 1 },
        Request::Close { stream: 0 },
    ] {
        assert_eq!(r.svc.call(A, req), Err(err::EBADF), "{req:?}");
    }
    // the block stays, the ring is empty for the next one
    r.ring(a, 0).push(&[1; 50]);
    assert_eq!(r.more(a, 8_000), 0);
    assert_eq!(r.ring(a, 0).room(), RING_FRAMES);
}

#[test]
fn a_client_reaches_only_its_own_streams() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.more(a, 48_000);
    r.app(B, 48_000);
    assert_eq!(r.svc.call(B, Request::Stop { stream: 1 }), Err(err::EBADF));
    assert_eq!(r.svc.call(Caller { conn: 99, ..A }, Request::Stop { stream: 0 }), Err(err::EBADF));
}

#[test]
fn without_an_output_nothing_opens() {
    let mut r = Rig::new(A);
    r.svc.set_present(false);
    assert_eq!(r.svc.call(A, Request::Open { rate: 48_000, volume: 1 }), Err(err::ENODEV));
    let info = Reply::Info { present: false, audible: true, free: STREAMS as u8 };
    assert_eq!(r.svc.call(A, Request::Info), Ok((info, None)));
    assert!(r.svc.mem.blocks.is_empty());
}

#[test]
fn one_app_cannot_take_all_streams_or_connections() {
    let mut r = Rig::new(A);
    let open = Request::Open { rate: 8_000, volume: 1 };
    let conn = |conn, pid| Caller { conn, pid, caps: 0 };
    let a = r.app(A, 8_000);
    r.app(conn(12, A.pid), 8_000);
    assert_eq!(r.svc.call(conn(13, A.pid), open), Err(err::ENOSPC), "a third connection");
    for _ in 2..STREAMS {
        r.more(a, 8_000);
    }
    assert_eq!(r.svc.call(A, open), Err(err::ENOSPC), "an eighth stream");
    let info = Reply::Info { present: true, audible: true, free: 0 };
    assert_eq!(r.svc.call(A, Request::Info), Ok((info, None)));
    // two others still get all of theirs
    for pid in [2, 3] {
        let app = r.app(conn(100 + pid, pid), 8_000);
        for _ in 1..STREAMS {
            r.more(app, 8_000);
        }
    }
    assert_eq!(r.svc.call(conn(104, 4), open), Err(err::ENOSPC));
    assert_eq!(r.svc.mem.blocks.len(), 4, "the refused ones left no memory behind");
    // there are streams again, but no fifth block
    r.svc.call(A, Request::Close { stream: 1 }).unwrap();
    assert_eq!(r.svc.call(conn(104, 4), open), Err(err::ENOSPC));
    r.svc.peer_closed(12);
    r.app(conn(104, 4), 8_000);
}

#[test]
fn a_dying_sound_makes_room_for_a_new_stream() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[20_000; 4000]);
    r.start(a, 0, false);
    r.hear(4);
    for pid in [2, 3] {
        let app = r.app(Caller { conn: 100 + pid, pid, caps: 0 }, 8_000);
        for _ in 1..STREAMS {
            r.more(app, 8_000);
        }
    }
    for _ in 1..STREAMS {
        r.more(a, 8_000);
    }
    r.svc.call(A, Request::Close { stream: 0 }).unwrap();
    assert!(r.svc.streams.iter().all(Option::is_some) && r.svc.active());
    assert_eq!(r.more(a, 8_000), 0);
}

#[test]
fn a_reply_that_did_not_arrive_takes_the_block_back() {
    let mut r = Rig::new(A);
    let (_, h) = r.svc.call(A, Request::Open { rate: 8_000, volume: 1 }).unwrap();
    r.svc.undelivered(A, h.unwrap());
    assert!(r.svc.mem.blocks.is_empty() && r.svc.mem.handles.is_empty());
    r.app(A, 8_000);
}

#[test]
fn no_window_means_no_stream_and_nothing_left_behind() {
    let mut r = Rig::new(A);
    r.svc.mem.fail_map = true;
    assert_eq!(r.svc.call(A, Request::Open { rate: 8_000, volume: 1 }), Err(err::ENOSPC));
    assert!(r.svc.mem.blocks.is_empty() && r.svc.mem.handles.is_empty());
    assert!(r.svc.streams.iter().all(Option::is_none));
    r.svc.mem.fail_map = false;
    r.app(A, 8_000);
}

#[test]
fn a_signal_that_did_not_go_out_is_sent_again() {
    let mut r = Rig::new(A);
    r.app(A, 8_000);
    r.svc.set_focus(B.pid);
    let mut sent = 0;
    for answer in [false, true, true] {
        r.svc.signal(|c| {
            assert_eq!(c, A.conn);
            sent += 1;
            answer
        });
    }
    assert_eq!(sent, 2);
}

#[test]
fn whatever_a_client_writes_into_its_block_stays_its_own_noise() {
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[1; 100]);
    r.start(a, 0, false);
    for word in [u32::MAX, 0, 1 << 31, 12345] {
        r.svc.mem.blocks[&a.key][..16].iter().for_each(|w| w.store(word, Ordering::Relaxed));
        r.hear(3);
    }
    let lied = r.svc.streams[0].as_ref().unwrap().read;
    assert!(lied <= 100 + 12 * PART as u32, "at most a sample for a sample: {lied}");
    r.svc.peer_lost();
    r.drain();
    assert!(r.svc.mem.blocks.is_empty());
}

fn note(r: &mut Rig, who: Caller, level: Level) -> Result<(), isize> {
    r.svc.call(who, Request::Note { level }).map(|a| assert_eq!(a, (Reply::Noted, None)))
}

#[test]
fn a_notice_is_heard_whoever_is_in_front_and_takes_no_place() {
    let mut r = Rig::new(A);
    // every place for an app with streams is taken, and the one in front plays
    for pid in 1..=CLIENTS as u32 {
        r.app(Caller { conn: 100 + pid, pid, caps: 0 }, 8_000);
    }
    assert!(!r.svc.active());
    note(&mut r, KEEPER, Level::NORMAL).unwrap();
    assert!(r.svc.active(), "with nobody's stream playing");
    assert_eq!(r.svc.clients.iter().flatten().count(), CLIENTS);
    let out = r.hear(80);
    assert!(out.iter().any(|s| *s > 8_000) && !r.svc.active(), "heard, and over after 180 ms");
    // the app in front plays on beside it
    let mut r = Rig::new(A);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[5000; 4000]);
    r.start(a, 0, false);
    r.hear(3);
    note(&mut r, KEEPER, Level(7)).unwrap();
    let out = r.hear(20);
    assert!(out.iter().any(|s| *s > 10_000) && out.iter().any(|s| *s < 0), "both");
    assert!(jump(&out) < 2500, "no click");
}

#[test]
fn only_the_keeper_of_the_notices_makes_the_tone_and_once_a_second() {
    let mut r = Rig::new(A);
    for who in [A, B] {
        assert_eq!(note(&mut r, who, Level::NORMAL), Err(err::EPERM), "an app from the card, in front or not");
    }
    note(&mut r, KEEPER, Level::QUIET).unwrap();
    assert!(!r.svc.active());
    let mut tones = 0;
    for _ in 0..30 {
        note(&mut r, KEEPER, Level::NORMAL).unwrap();
        tones += usize::from(r.svc.active());
        r.drain();
        r.svc.mem.now += 200_000; // 6 s in all
    }
    assert_eq!(tones, 6);
}

/// Messages as they come in: an answer in the caller's transaction, an error for one that cannot be read, and a reply that
/// does not fit takes the block back.
#[test]
fn every_message_gets_an_answer() {
    let mut r = Rig::new(A);
    let (mut req, mut out) = ([0u8; msg::MSG_MAX], [0u8; msg::MSG_MAX]);
    let status = |b: &[u8]| match msg::decode::<Reply>(b).unwrap() {
        (h, Ok(rep)) => (h.txn, Ok(rep)),
        (h, Err(e)) => (h.txn, Err(e as isize)),
    };
    let open = Request::Open { rate: 16_000, volume: 50 };
    let n = msg::encode(&open, 7, &mut req).unwrap();
    let (len, handle) = r.svc.answer(A, &req[..n], &mut out);
    assert_eq!(status(&out[..len]), (7, Ok(Reply::Opened { stream: 0, block: true })));
    assert_eq!(handle, Some(1001));
    // a stream it does not have, a rate out of range, an op and a version of later, and noise
    let n = msg::encode(&Request::Close { stream: 3 }, 8, &mut req).unwrap();
    let (len, handle) = r.svc.answer(A, &req[..n], &mut out);
    assert_eq!((status(&out[..len]), handle), ((8, Err(err::EBADF)), None));
    let n = msg::encode(&open, 9, &mut req).unwrap();
    for (at, value, want) in [(16, 0xFF, err::EPROTO), (4, 99, err::ENOTSUP), (2, 9, err::ENOTSUP)] {
        let mut bad = req;
        bad[at] = value;
        if at == 16 {
            bad[17] = 0xFF;
        }
        let (len, handle) = r.svc.answer(A, &bad[..n], &mut out);
        let h = Header::peek(&out[..len]).unwrap();
        assert_eq!((h.kind, h.txn, h.status as isize, handle), (Kind::Reply, 9, want, None), "byte {at}");
    }
    for noise in [&[][..], &[0xFF; 5], &[0xFF; 40]] {
        let (len, _) = r.svc.answer(A, noise, &mut out);
        assert_eq!(status(&out[..len]).1, Err(err::EPROTO));
    }
    // no room for the reply: the block it would have carried is gone again
    let n = msg::encode(&open, 10, &mut req).unwrap();
    assert_eq!(r.svc.answer(B, &req[..n], &mut [0; msg::HEADER_LEN]), (msg::HEADER_LEN, None));
    assert_eq!((r.svc.mem.blocks.len(), r.svc.mem.handles.as_slice()), (1, &[1001][..]));
}

/// Random calls, writes, focus changes and deaths: no panic (the fake checks every map and handle), never more windows than
/// there are, and nothing left at the end.
#[test]
fn any_order_of_calls_keeps_the_books() {
    let mut seed = 0x2545_F491u32;
    let mut rnd = move |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % n
    };
    let mut r = Rig::new(A);
    let mut keys: BTreeMap<u32, u32> = BTreeMap::new();
    for _ in 0..60_000 {
        let conn = rnd(10) + 1;
        let who = Caller { conn, pid: conn / 2 + 1, caps: KEEPER.caps };
        let stream = rnd(STREAMS as u32) as u8;
        r.svc.mem.now += 20_000;
        let req = match rnd(13) {
            12 => Request::Note { level: Level(rnd(3) as u8) },
            0 | 1 => Request::Open { rate: 8_000 + rnd(40_001), volume: rnd(101) as u8 },
            2 | 3 => Request::Start { stream, last: rnd(2) == 0 },
            4 => Request::Stop { stream },
            5 => Request::Close { stream },
            6 => Request::Volume { stream, volume: rnd(101) as u8 },
            7 => {
                r.svc.set_focus(rnd(7));
                Request::Events
            }
            8 if rnd(4) == 0 => {
                r.svc.peer_closed(conn);
                keys.remove(&conn);
                continue;
            }
            9 => {
                if let Some(&key) = keys.get(&conn) {
                    r.ring(App { who, key }, stream).push(&vec![rnd(65_536) as i16; rnd(3000) as usize]);
                }
                continue;
            }
            _ => {
                r.hear(1);
                assert!(r.svc.mem.mapped.len() <= MAPPED);
                continue;
            }
        };
        if let Ok((_, Some(h))) = r.svc.call(who, req) {
            keys.insert(conn, h - 1000);
        }
    }
    r.svc.peer_lost();
    r.drain();
    r.hear(1);
    assert!(r.svc.mem.blocks.is_empty() && r.svc.mem.mapped.is_empty());
    assert!(r.svc.streams.iter().all(Option::is_none));
}
