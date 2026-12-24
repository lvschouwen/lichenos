//! An audio service for an app's own host tests (feature `mock`): it takes the samples the app queued as time goes by and
//! keeps them, so a test can say what was played. No mixing and no resampling. The SDK's tests run the same script against
//! this one and the real service.
use crate::abi::msg::{decode, encode_error, MSG_MAX};
use crate::abi::rights::{self, Kind};
use crate::abi::svc::audio::{
    Block, Events, Reply, Request, Ring, BLOCK_BYTES, RING_FRAMES, STARVED_MS, STREAMS, VOLUME_MAX,
};
use crate::abi::svc::id;
use crate::abi::{err, msg};
use crate::mock::{Answer, MockOs};
use crate::os::Os;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Play {
    Idle,
    On,
    Last,
}

/// One stream as the service sees it.
struct Voice {
    rate: u32,
    volume: u8,
    play: Play,
    read: u32,
    dry_ms: u32,
    heard: Vec<i16>,
}

struct State {
    present: bool,
    front: bool,
    block: Option<Rc<[Cell<u64>]>>,
    voices: [Option<Voice>; STREAMS],
    news: Events,
    opened: usize,
    starts: usize,
}

/// The test's hold on the fake service.
#[derive(Clone)]
pub struct FakeAudio(Rc<RefCell<State>>);

fn ring(block: &Option<Rc<[Cell<u64>]>>, stream: usize) -> Option<Ring<'_>> {
    let cells = block.as_ref()?;
    assert!(core::mem::size_of_val(&**cells) >= BLOCK_BYTES);
    // SAFETY: a whole block, 8-aligned, in `Cell`s (so writes through a shared borrow are fine) that live as long as the borrow;
    // the tests have one thread, and the app's side reaches it through `Block`s too.
    unsafe { Block::from_raw(cells.as_ptr().cast_mut().cast()) }.ring(stream as u8)
}

impl FakeAudio {
    /// Serves the audio service on `os`, with an output and the app in front.
    pub fn serve(os: &MockOs) -> Self {
        let voices = [const { None }; STREAMS];
        let news = Events::default();
        let state = State { present: true, front: true, block: None, voices, news, opened: 0, starts: 0 };
        let fake = FakeAudio(Rc::new(RefCell::new(state)));
        let service = fake.clone();
        os.serve(id::AUDIO, move |os, req| service.0.borrow_mut().answer(os, req));
        fake
    }
    /// Without an output every `open` answers NODEV.
    pub fn set_present(&self, present: bool) {
        self.0.borrow_mut().present = present;
    }
    /// The app comes to the front or leaves it: its effects are dropped, its other streams are held.
    pub fn set_front(&self, os: &MockOs, front: bool) {
        {
            let mut s = self.0.borrow_mut();
            s.front = front;
            for i in 0..STREAMS {
                if !front && s.voices[i].as_ref().is_some_and(|v| v.play == Play::Last) {
                    s.drop_queue(i);
                    s.news.ended |= 1 << i;
                }
            }
        }
        os.signal_service(id::AUDIO);
    }
    /// `ms` milliseconds go by: the streams that play take their samples, and the app is signalled when there is news.
    pub fn advance(&self, os: &MockOs, ms: u32) {
        let before = self.0.borrow().news;
        for _ in 0..ms {
            os.advance(1000);
            self.0.borrow_mut().play_ms();
        }
        if self.0.borrow().news != before {
            os.signal_service(id::AUDIO);
        }
    }
    /// Everything stream `n` (in the order of opening, numbers are used again) played so far.
    pub fn heard(&self, n: usize) -> Vec<i16> {
        self.0.borrow().voices[n].as_ref().map_or(Vec::new(), |v| v.heard.clone())
    }
    /// The open streams that play now: number, rate and volume.
    pub fn playing(&self) -> Vec<(usize, u32, u8)> {
        let s = self.0.borrow();
        let on = |(i, v): (usize, &Option<Voice>)| {
            v.as_ref().filter(|v| v.play != Play::Idle).map(|v| (i, v.rate, v.volume))
        };
        s.voices.iter().enumerate().filter_map(on).collect()
    }
    /// Streams opened and STARTs received since the start: what the app's sound costs in calls.
    pub fn counts(&self) -> (usize, usize) {
        let s = self.0.borrow();
        (s.opened, s.starts)
    }
}

impl State {
    fn answer(&mut self, os: &MockOs, req: &[u8]) -> Answer {
        let (h, req) = decode::<Request>(req).expect("the client sends requests of this service");
        let mut out = [0; MSG_MAX];
        let req = req.expect("a request carries no error");
        let (n, handle) = match self.call(os, req) {
            Ok((rep, handle)) => (msg::encode_at(&rep, h.version, h.txn, &mut out).expect("a reply fits"), handle),
            Err(e) => (encode_error(&h, e, &mut out).expect("an error fits"), None),
        };
        Answer { bytes: out[..n].to_vec(), handle }
    }

    fn drop_queue(&mut self, i: usize) {
        if let (Some(v), Some(r)) = (&mut self.voices[i], ring(&self.block, i)) {
            (v.play, v.read) = (Play::Idle, r.written());
            r.publish(v.read, false);
        }
    }

    fn call(&mut self, os: &MockOs, req: Request) -> Result<(Reply, Option<u32>), isize> {
        if let Request::Start { stream, .. }
        | Request::Stop { stream }
        | Request::Volume { stream, .. }
        | Request::Close { stream } = req
            && self.voices[usize::from(stream)].is_none()
        {
            return Err(err::EBADF);
        }
        let rep = match req {
            Request::Info => {
                let free = self.voices.iter().filter(|v| v.is_none()).count() as u8;
                Reply::Info { present: self.present, audible: self.front, free }
            }
            Request::Open { rate, volume } => return self.open(os, rate, volume),
            Request::Start { stream, last } => {
                self.start(usize::from(stream), last);
                Reply::Started
            }
            Request::Stop { stream } => {
                self.drop_queue(usize::from(stream));
                Reply::Stopped
            }
            Request::Volume { stream, volume } => {
                self.voices[usize::from(stream)].as_mut().ok_or(err::EBADF)?.volume = volume.min(VOLUME_MAX);
                Reply::VolumeSet
            }
            Request::Events => Reply::Events(Events { audible: self.front, ..core::mem::take(&mut self.news) }),
            Request::Close { stream } => {
                self.drop_queue(usize::from(stream));
                self.voices[usize::from(stream)] = None;
                Reply::Closed
            }
            // the system's own: an app is refused it
            Request::Note { .. } => return Err(err::EPERM),
        };
        Ok((rep, None))
    }

    fn open(&mut self, os: &MockOs, rate: u32, volume: u8) -> Result<(Reply, Option<u32>), isize> {
        if !self.present {
            return Err(err::ENODEV);
        }
        let i = self.voices.iter().position(Option::is_none).ok_or(err::ENOSPC)?;
        let mut handle = None;
        if self.block.is_none() {
            let own = os.new_shm_with(BLOCK_BYTES, Kind::Shm.create());
            self.block = Some(os.shm_cells(own));
            let granted = rights::READ | rights::WRITE | rights::MAP;
            handle = Some(os.handle_dup(own, granted).map_err(|e| e.0)?);
        }
        self.opened += 1;
        self.voices[i] = Some(Voice { rate, volume, play: Play::Idle, read: 0, dry_ms: 0, heard: Vec::new() });
        if let Some(r) = ring(&self.block, i) {
            r.reset();
        }
        Ok((Reply::Opened { stream: i as u8, block: handle.is_some() }, handle))
    }

    fn start(&mut self, i: usize, last: bool) {
        self.starts += 1;
        if last && !self.front {
            self.drop_queue(i);
            self.news.ended |= 1 << i;
        } else if let (Some(v), Some(r)) = (&mut self.voices[i], ring(&self.block, i)) {
            v.dry_ms = 0;
            v.play = if last { Play::Last } else { Play::On };
            r.publish(v.read, true);
        }
    }

    /// One millisecond of every stream that plays.
    fn play_ms(&mut self) {
        if !self.front {
            return;
        }
        for (i, v) in self.voices.iter_mut().enumerate() {
            let (Some(v), Some(r)) = (v, ring(&self.block, i)) else { continue };
            if v.play == Play::Idle {
                continue;
            }
            let (want, have) = (v.rate / 1000, r.queued(v.read) as u32);
            let n = want.min(have);
            v.heard.extend((0..n).map(|k| r.sample(v.read.wrapping_add(k))));
            v.read = v.read.wrapping_add(n);
            let half = RING_FRAMES as u32 / 2;
            if have > half && have - n <= half && v.play == Play::On {
                self.news.room |= 1 << i;
            }
            if n < want {
                if v.dry_ms == 0 && v.play == Play::On {
                    self.news.dry |= 1 << i;
                }
                v.dry_ms += 1;
                if v.play == Play::Last || v.dry_ms >= STARVED_MS {
                    v.play = Play::Idle;
                    self.news.ended |= 1 << i;
                }
            } else {
                v.dry_ms = 0;
            }
            r.publish(v.read, v.play != Play::Idle);
        }
    }
}
