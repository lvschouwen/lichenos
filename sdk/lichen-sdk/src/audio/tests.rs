//! The client against two services: the fake one for apps' tests (`mock::FakeAudio`) and the real one's core (`lichen-audio`)
//! over the mock kernel's shared memory. What an app can see must be the same with both (`both`).
use super::mock::FakeAudio;
use super::*;
use crate::abi::rights::{self, Kind};
use crate::abi::{msg, svc};
use crate::mock::{Answer, MockOs};
use core::cell::RefCell;
use lichen_audio::{Caller, Mem, Service, PART};
use std::boxed::Box;
use std::rc::Rc;
use std::vec::Vec;

type Kernel = &'static MockOs;
const ME: Caller = Caller { conn: 7, pid: 0x101, caps: 0 };

fn kernel() -> Kernel {
    Box::leak(Box::new(MockOs::new()))
}

/// The real service's shared memory, in the mock kernel. A key is the service's own handle.
struct OsMem {
    os: Kernel,
    mapped: Vec<(u32, usize)>,
}

impl Mem for OsMem {
    fn now_us(&self) -> u64 {
        0 // only the tone of a notice asks, and no app can have one
    }
    fn create(&mut self, bytes: u32) -> core::result::Result<u32, isize> {
        Ok(self.os.new_shm_with(bytes as usize, Kind::Shm.create()))
    }
    fn client_handle(&mut self, key: u32) -> core::result::Result<u32, isize> {
        self.os.handle_dup(key, rights::READ | rights::WRITE | rights::MAP).map_err(|e| e.0)
    }
    fn close_handle(&mut self, handle: u32) {
        self.os.handle_close(handle).unwrap();
    }
    fn map(&mut self, key: u32) -> core::result::Result<(), isize> {
        self.mapped.push((key, self.os.shm_cells(key).as_ptr() as usize));
        Ok(())
    }
    fn unmap(&mut self, key: u32) {
        self.mapped.retain(|m| m.0 != key);
    }
    fn block(&self, key: u32) -> Option<Block<'_>> {
        let at = self.mapped.iter().find(|m| m.0 == key)?.1;
        // SAFETY: a whole block in `Cell`s that the service's handle keeps until `destroy`; one thread.
        Some(unsafe { Block::from_raw(at as *mut u8) })
    }
    fn destroy(&mut self, key: u32) {
        self.unmap(key);
        self.os.int(crate::abi::sys::SHM_REVOKE, [key as usize, 0, 0, 0]).unwrap();
        self.os.handle_close(key).unwrap();
    }
}

/// A service behind the client: what the tests do to it.
trait World {
    fn os(&self) -> Kernel;
    fn advance(&self, ms: u32);
    fn front(&self, front: bool);
}

struct Fake(Kernel, FakeAudio);
impl World for Fake {
    fn os(&self) -> Kernel {
        self.0
    }
    fn advance(&self, ms: u32) {
        self.1.advance(self.0, ms);
    }
    fn front(&self, front: bool) {
        self.1.set_front(self.0, front);
    }
}
fn fake() -> Fake {
    let os = kernel();
    Fake(os, FakeAudio::serve(os))
}

struct Real {
    os: Kernel,
    svc: Rc<RefCell<Service<OsMem>>>,
    out: RefCell<Vec<i16>>,
}
fn real() -> Real {
    let os = kernel();
    let mut s = Service::new(OsMem { os, mapped: Vec::new() });
    s.set_present(true);
    s.set_master(VOLUME_MAX);
    s.set_focus(ME.pid);
    let svc = Rc::new(RefCell::new(s));
    let server = svc.clone();
    os.serve(id::AUDIO, move |_, req| {
        let (h, req) = msg::decode::<Request>(req).unwrap();
        let mut out = [0; MSG_MAX];
        let (n, handle) = match server.borrow_mut().call(ME, req.unwrap()) {
            Ok((rep, handle)) => (msg::encode_at(&rep, h.version, h.txn, &mut out).unwrap(), handle),
            Err(e) => (msg::encode_error(&h, e, &mut out).unwrap(), None),
        };
        Answer { bytes: out[..n].to_vec(), handle }
    });
    Real { os, svc, out: RefCell::default() }
}
impl Real {
    fn news(&self) {
        self.svc.borrow_mut().signal(|_| {
            self.os.signal_service(id::AUDIO);
            true
        });
    }
}
impl World for Real {
    fn os(&self) -> Kernel {
        self.os
    }
    fn advance(&self, ms: u32) {
        for _ in 0..ms * 2 / 5 {
            self.os.advance(2500);
            let mut part = [0; PART];
            self.svc.borrow_mut().render(&mut part);
            self.out.borrow_mut().extend(part);
        }
        self.news();
    }
    fn front(&self, front: bool) {
        self.svc.borrow_mut().set_focus(if front { ME.pid } else { 0 });
        self.news();
    }
}

/// Runs `f` against the fake and the real service.
fn both(f: impl Fn(&dyn World)) {
    f(&fake());
    f(&real());
}

const BEEP: Sound = Sound::Tones(&[Tone::new(Wave::Square, 1000, 100)]);
const LONG: Sound = Sound::Tones(&[Tone::new(Wave::Saw, 500, 1000)]);

#[test]
fn a_stream_is_written_plays_and_ends() {
    both(|w| {
        let mut hub = Hub::new(w.os()).unwrap();
        let mut a = Audio::connect_with(w.os(), &mut hub).unwrap();
        assert_eq!(a.info().unwrap(), Info { present: true, audible: true, free: STREAMS as u8 });
        let s = a.open(48_000, 80).unwrap();
        assert_eq!(a.info().unwrap().free, STREAMS as u8 - 1);
        assert_eq!(a.room(&s), Ok(RING_FRAMES));
        assert_eq!(a.write(&s, &[100; 5000]), Ok(RING_FRAMES), "what fits");
        assert_eq!(a.write(&s, &[100; 10]), Ok(0));
        w.advance(50);
        let bits = hub.wait(0).unwrap();
        assert!(a.ready(bits));
        let e = a.events().unwrap();
        assert!(e.room(&s) && e.audible() && !e.dry(&s) && !e.ended(&s));
        assert_eq!(a.room(&s), Ok(2400));
        a.finish(&s).unwrap();
        w.advance(50);
        let e = a.events().unwrap();
        assert!(e.ended(&s) && !e.dry(&s));
        assert_eq!(a.room(&s), Ok(RING_FRAMES));
        a.close(s).unwrap();
    });
}

#[test]
fn writing_to_a_playing_stream_takes_no_call() {
    both(|w| {
        let mut a = Audio::connect(w.os()).unwrap();
        let s = a.open(16_000, 80).unwrap();
        a.write(&s, &[1; 1000]).unwrap();
        let calls = w.os().call_timeouts().len();
        for _ in 0..20 {
            w.advance(10);
            assert_eq!(a.write(&s, &[1; 160]), Ok(160));
        }
        assert_eq!(w.os().call_timeouts().len(), calls);
        // starved for longer than the service waits: the next write starts it again
        w.advance(500);
        assert!(a.events().unwrap().ended(&s));
        a.write(&s, &[1; 160]).unwrap();
        assert_eq!(w.os().call_timeouts().len(), calls + 2);
    });
}

#[test]
fn stop_drops_what_is_queued() {
    both(|w| {
        let mut a = Audio::connect(w.os()).unwrap();
        let s = a.open(16_000, 80).unwrap();
        a.write(&s, &[1; 3000]).unwrap();
        w.advance(20);
        a.set_volume(&s, 10).unwrap();
        a.stop(&s).unwrap();
        assert_eq!(a.room(&s), Ok(RING_FRAMES));
        assert_eq!(a.set_volume(&s, 101), Err(Error::INVAL), "not sent");
        assert_eq!(a.open(4_000, 10), Err(Error::INVAL));
    });
}

#[test]
fn a_restarted_service_ends_the_old_streams() {
    both(|w| {
        let mut a = Audio::connect(w.os()).unwrap();
        let old = a.open(16_000, 80).unwrap();
        w.os().fail_next_ipc(Error(err::EPIPE));
        assert_eq!(a.stop(&old), Err(Error(err::EPIPE)));
        assert_eq!(w.os().open_count(), 1, "the app holds nothing any more: what is left is the service's own handle");
        let calls = w.os().call_timeouts().len();
        assert_eq!(a.write(&old, &[1]), Err(Error::BADF));
        assert_eq!(a.finish(&old), Err(Error::BADF));
        assert_eq!(w.os().call_timeouts().len(), calls, "an old stream's number never reaches the new connection");
    });
    // a new service on the same id: it knows none of the streams and gives a new block
    let os = kernel();
    FakeAudio::serve(os);
    let mut a = Audio::connect(os).unwrap();
    let old = a.open(16_000, 80).unwrap();
    FakeAudio::serve(os);
    let new = a.open(16_000, 80).unwrap();
    assert_ne!(old, new);
    assert_eq!(a.write(&old, &[1]), Err(Error::BADF));
    assert_eq!(a.write(&new, &[1]), Ok(1));
}

#[test]
fn an_effect_is_played_whole_and_its_stream_is_used_again() {
    both(|w| {
        let mut s = Sounds::new(w.os());
        let p = s.play(&BEEP, 50);
        assert!(s.is_playing(p) && s.tick().is_none(), "it is queued whole");
        w.advance(80);
        assert!(s.is_playing(p));
        w.advance(40);
        assert!(!s.is_playing(p));
        let calls = w.os().call_timeouts().len();
        let p = s.play(&BEEP, 50);
        assert!(s.is_playing(p));
        assert_eq!(w.os().call_timeouts().len(), calls + 1, "one START and nothing else");
        assert_eq!(s.last_error(), None);
    });
    let w = fake();
    let mut s = Sounds::new(w.0);
    s.play(&BEEP, 50);
    w.advance(200);
    assert_eq!(w.1.heard(0), synth::Source::new(BEEP).collect::<Vec<_>>());
    assert_eq!(w.1.counts(), (1, 1));
}

#[test]
fn a_long_effect_and_a_loop_play_on_with_tick() {
    both(|w| {
        let mut s = Sounds::new(w.os());
        let (long, round) = (s.play(&LONG, 50), s.play_loop(&BEEP, 20));
        for ms in (0..1200).step_by(100) {
            assert!(s.tick().is_some_and(|us| us <= 128_000));
            assert_eq!(s.is_playing(long), ms <= 1000, "{ms}");
            w.advance(100);
        }
        assert!(s.is_playing(round));
        s.set_volume(round, 60);
        s.stop(round);
        assert!(!s.is_playing(round) && s.tick().is_none());
        assert_eq!(s.last_error(), None);
    });
    // every sample, across all the seams
    let w = fake();
    let mut s = Sounds::new(w.0);
    s.play(&LONG, 50);
    s.play_loop(&BEEP, 20);
    for _ in 0..12 {
        s.tick();
        w.advance(100);
    }
    assert_eq!(w.1.heard(0), synth::Source::new(LONG).collect::<Vec<_>>());
    let beep: Vec<i16> = synth::Source::new(BEEP).collect();
    let round = w.1.heard(1);
    assert!(round.len() >= 16_000 && round.iter().enumerate().all(|(i, v)| *v == beep[i % beep.len()]));
}

#[test]
fn behind_another_app_effects_are_over_and_loops_wait() {
    both(|w| {
        let mut s = Sounds::new(w.os());
        let (long, round) = (s.play(&LONG, 50), s.play_loop(&BEEP, 20));
        w.advance(50);
        w.front(false);
        w.advance(300);
        assert!(!s.is_playing(long) && s.is_playing(round));
        w.advance(300);
        assert_eq!(s.tick(), Some(500_000), "nothing moves: seldom is enough");
        let p = s.play(&BEEP, 50);
        assert!(!s.is_playing(p));
        w.front(true);
        w.advance(100);
        assert!(s.is_playing(round) && s.tick().is_some_and(|us| us <= 128_000));
    });
}

#[test]
fn the_eighth_effect_takes_the_oldest_ones_place_and_never_a_loops() {
    both(|w| {
        let mut s = Sounds::new(w.os());
        let round = s.play_loop(&BEEP, 20);
        let mut all: Vec<Playing> = (0..STREAMS - 1).map(|_| s.play(&LONG, 50)).collect();
        assert!(all.iter().all(|p| s.is_playing(*p)));
        all.push(s.play(&BEEP, 50));
        let on: Vec<bool> = all.iter().map(|p| s.is_playing(*p)).collect();
        assert_eq!(on, [false, true, true, true, true, true, true]);
        assert!(s.is_playing(round));
        s.stop_all();
        assert!(all.iter().chain([&round]).all(|p| !s.is_playing(*p)));
        // full of loops: the effect is not heard, the loops stay
        let loops: Vec<Playing> = (0..STREAMS).map(|_| s.play_loop(&LONG, 5)).collect();
        let p = s.play(&BEEP, 50);
        assert!(!s.is_playing(p) && s.last_error() == Some(Error::NOSPC));
        assert!(loops.iter().all(|p| s.is_playing(*p)));
    });
}

#[test]
fn without_sound_everything_is_silent_and_nothing_fails() {
    // no service in this image: asked again with the next sound, since it may only be restarting
    let os = kernel();
    let mut s = Sounds::new(os);
    let p = s.play_loop(&BEEP, 50);
    s.set_volume(p, 3);
    s.stop(p);
    assert!(!s.is_playing(p) && s.tick().is_none());
    assert_eq!(s.last_error(), Some(Error::NOENT));
    let fake = FakeAudio::serve(os);
    s.play(&BEEP, 50);
    assert_eq!(fake.playing(), [(0, SYNTH_RATE, 50)]);
    // no output on this badge: asked once
    let w = self::fake();
    w.1.set_present(false);
    let mut s = Sounds::new(w.0);
    s.play(&BEEP, 50);
    let calls = w.0.syscalls().len();
    s.play(&BEEP, 50);
    s.tick();
    assert_eq!((w.0.syscalls().len(), s.last_error()), (calls, Some(Error::NODEV)));
}

#[test]
fn after_a_lost_service_the_next_sound_connects_again() {
    let w = fake();
    let mut s = Sounds::new(w.0);
    let round = s.play_loop(&BEEP, 50);
    w.0.unserve(id::AUDIO);
    s.play(&LONG, 50);
    assert!(s.last_error().is_some() && !s.is_playing(round));
    let again = FakeAudio::serve(w.0);
    s.play(&BEEP, 50);
    assert_eq!(again.playing().len(), 1);
}

#[test]
fn odd_sounds_do_no_harm() {
    both(|w| {
        let mut s = Sounds::new(w.os());
        const NONE: Sound = Sound::Tones(&[]);
        let (a, b) = (s.play(&NONE, 50), s.play_loop(&Sound::Pcm { rate: 8000, samples: &[] }, 50));
        assert!(!s.is_playing(a) && !s.is_playing(b) && s.tick().is_none());
        // the volume is cut to the range; a rate out of range is an error to read, not a panic
        let loud = s.play_loop(&BEEP, 255);
        assert_eq!(s.last_error(), None);
        s.play(&Sound::Pcm { rate: 1, samples: &[1] }, 50);
        assert_eq!(s.last_error(), Some(Error::INVAL));
        assert!(s.is_playing(loud), "it costs the others nothing");
        // one sample, for ever
        let p = s.play_loop(&Sound::Pcm { rate: 48_000, samples: &[7] }, 50);
        w.advance(50);
        assert!(s.is_playing(p));
    });
}

#[test]
fn the_real_service_makes_the_sound_of_the_app() {
    let w = real();
    let mut s = Sounds::new(w.os);
    s.play(&BEEP, VOLUME_MAX);
    w.advance(150);
    let out = w.out.borrow();
    // a 1 kHz square of 100 ms at 48 kHz: 100 turns, at the height the synth gives it, and nothing after it
    let turns = out.windows(2).filter(|p| p[0] < 0 && p[1] >= 0).count();
    assert!((98..=101).contains(&turns), "{turns}");
    assert!(out.iter().all(|s| s.abs() <= 16_384) && out.iter().filter(|s| s.abs() > 16_000).count() > 3_000);
    assert!(out[5_300..].iter().all(|s| *s == 0));
    assert!(!w.svc.borrow().active());
    assert!(svc::versions(id::AUDIO).is_some());
}
