//! The clients of the audio service and their streams (#874): who may open what, who is heard, and one part of mixed output
//! at a time. The rules of the protocol are `lichen_abi::svc::audio`'s.
//!
//! - **The service makes the shared memory** and keeps the handle that can revoke it; a client gets READ, WRITE and MAP. What a
//!   client writes there is only ever sample values and a count that is cut to the ring (`Ring::queued`).
//! - **Few windows.** A process has `MAPPED` shared-memory windows. Only the blocks of the app in front, and of one that is
//!   still fading out, stay mapped; for a word about any other block it is mapped for that moment.
//! - **A stream outlives its client for a moment:** when the app closes it or ends, the last level dies away without its
//!   ring (`owner` None), so an app that is killed makes no click.
//! - **The tone of a notice** (NOTE) is a voice of its own beside the streams: it needs no place among the clients, and who is in
//!   front does not matter to it.
use crate::mixer::{clip, gain, Voice};
use crate::tone::Tone;
use lichen_abi::msg::{self, Header, Kind, Payload};
use lichen_abi::svc::audio::{
    Block, Events, Reply, Request, Ring, BLOCK_BYTES, RATE_OUT, RING_FRAMES, STARVED_MS, STREAMS, VERSION, VOLUME_MAX,
};
use lichen_abi::{err, manifest, svc::id};

/// Output samples of one `render`: a quarter of the block the kernel takes (240 of its 960 bytes), 2.5 ms.
pub const PART: usize = 120;
/// Windows of shared memory the service may hold at once (`kcore::pmp::WINDOWS`).
pub const MAPPED: usize = 4;
/// Connections with a stream, each with a shared-memory object of ours: a process may own no more of those
/// (`kcore::shm::PER_PROC_OBJECTS`). One client process has two at most, so one app cannot take them all.
pub const CLIENTS: usize = 4;
const PER_PID: usize = 2;
/// Streams over all connections: three apps with all of theirs.
const POOL: usize = 3 * STREAMS;
/// Dry parts before a stream ends.
const STARVED_PARTS: u16 = (STARVED_MS * (RATE_OUT / 1000) / PART as u32) as u16;
/// The least time from one notice's tone to the next: several at once are one sign.
const TONE_GAP_US: u64 = 1_000_000;
/// The app in front and one fading out, each with all its connections, never need more windows than there are.
const _: () = assert!(2 * PER_PID <= MAPPED);

/// What an error answers when the request's own header could not be read.
const NO_HEADER: Header =
    Header { service: id::AUDIO, version: VERSION, kind: Kind::Request, op: 0, len: 0, txn: 0, status: 0 };

/// What the service needs of the machine: the shared memory behind the clients' blocks (SHM calls in the process), and the
/// clock.
pub trait Mem {
    fn now_us(&self) -> u64;
    /// A new zeroed object of `bytes`; its key.
    fn create(&mut self, bytes: u32) -> Result<u32, isize>;
    /// A handle for the client to take (READ, WRITE, MAP; no REVOKE).
    fn client_handle(&mut self, key: u32) -> Result<u32, isize>;
    /// Closes a client handle that never reached the client.
    fn close_handle(&mut self, handle: u32);
    fn map(&mut self, key: u32) -> Result<(), isize>;
    fn unmap(&mut self, key: u32);
    /// The mapped block; None when not mapped.
    fn block(&self, key: u32) -> Option<Block<'_>>;
    /// Unmaps the object, takes it back from the client and frees it.
    fn destroy(&mut self, key: u32);
}

/// Who is calling, as the kernel attests it: the connection's badge, the process and its capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    pub conn: u32,
    pub pid: u32,
    pub caps: u32,
}

struct Client {
    conn: u32,
    pid: u32,
    key: u32,
    mapped: bool,
    /// What the client has not been told yet (`audible` is not kept here).
    news: Events,
    signal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Play {
    Idle,
    On,
    /// Ends when the ring is empty.
    Last,
}

struct Stream {
    /// The index of its client; None: only the rest of its sound is left.
    owner: Option<u8>,
    slot: u8,
    volume: u8,
    /// The gain it is mixed at while it is heard.
    level: i32,
    voice: Voice,
    play: Play,
    /// The count up to which its ring is played: ours, the one in the ring is only for the client.
    read: u32,
    /// Parts in a row without enough samples.
    dry: u16,
    /// The client's count when it was last told about room: told again only after it wrote.
    told: Option<u32>,
}

impl Stream {
    fn new(owner: u8, slot: u8, rate: u32, volume: u8) -> Self {
        let voice = Voice::new(rate);
        Stream { owner: Some(owner), slot, volume, level: 0, voice, play: Play::Idle, read: 0, dry: 0, told: None }
    }

    /// Stops here and forgets what is queued.
    fn drop_queue(&mut self, ring: &Ring) {
        self.read = ring.written();
        self.play = Play::Idle;
        ring.publish(self.read, false);
    }

    /// Mixes one part out of the ring; what that is to tell the client goes into `news`.
    fn mix(&mut self, ring: &Ring, target: i32, sum: &mut [i32], news: &mut Events) {
        let bit = 1 << self.slot;
        let have = ring.queued(self.read) as u32;
        let mut took = 0;
        let ran_dry = self.voice.mix(sum, target, || {
            let s = (took < have).then(|| ring.sample(self.read.wrapping_add(took)));
            took += u32::from(s.is_some());
            s
        });
        self.read = self.read.wrapping_add(took);
        if !ran_dry {
            self.dry = 0;
        } else if self.play == Play::Last {
            self.play = Play::Idle;
            news.ended |= bit;
        } else {
            if self.dry == 0 {
                news.dry |= bit;
            }
            self.dry += 1;
            if self.dry >= STARVED_PARTS {
                self.play = Play::Idle;
                news.ended |= bit;
            }
        }
        if self.play == Play::On {
            let written = ring.written();
            if ring.queued(self.read) > RING_FRAMES / 2 {
                self.told = None;
            } else if self.told != Some(written) {
                self.told = Some(written);
                news.room |= bit;
            }
        }
        ring.publish(self.read, self.play != Play::Idle);
    }
}

impl Client {
    /// What was kept for the client about `slot` is no longer about the stream it knows.
    fn forget(&mut self, slot: u8) {
        let keep = !(1 << slot);
        self.news.room &= keep;
        self.news.dry &= keep;
        self.news.ended &= keep;
    }
}

pub struct Service<M: Mem> {
    pub mem: M,
    clients: [Option<Client>; CLIENTS],
    streams: [Option<Stream>; POOL],
    tone: Tone,
    /// No tone begins before this.
    next_tone: u64,
    /// The process in front; 0: nobody.
    focus: u32,
    /// The gain of the volume the person set; 0 until it is known.
    master: i32,
    present: bool,
}

impl<M: Mem> Service<M> {
    pub fn new(mem: M) -> Self {
        Service {
            mem,
            clients: [const { None }; CLIENTS],
            streams: [const { None }; POOL],
            tone: Tone::SILENT,
            next_tone: 0,
            focus: 0,
            master: 0,
            present: false,
        }
    }

    /// Whether the kernel has a sound output.
    pub fn set_present(&mut self, present: bool) {
        self.present = present;
    }

    /// The volume the person set, in percent.
    pub fn set_master(&mut self, volume: u8) {
        self.master = gain(volume);
        for i in 0..POOL {
            self.set_level(i);
        }
    }

    fn set_level(&mut self, i: usize) {
        if let Some(s) = &mut self.streams[i] {
            s.level = (gain(s.volume) * self.master) >> 15;
        }
    }

    /// Process `pid` is in front now. The one before fades out and is held; its short effects are over.
    pub fn set_focus(&mut self, pid: u32) {
        let before = core::mem::replace(&mut self.focus, pid);
        if before == pid {
            return;
        }
        for i in 0..CLIENTS {
            let Some(c) = &mut self.clients[i] else { continue };
            if c.pid != pid && c.pid != before {
                continue;
            }
            c.signal = true;
            if c.pid == before {
                self.drop_effects(i);
            }
        }
        self.sync_windows();
    }

    fn drop_effects(&mut self, client: usize) {
        for i in 0..POOL {
            let Some(s) = self.streams[i].as_ref().filter(|s| s.owner == Some(client as u8)) else { continue };
            if s.play == Play::Last {
                self.end_effect(i, client);
            }
        }
    }

    /// Stream `i`, an effect of a client that is not in front, is over.
    fn end_effect(&mut self, i: usize, client: usize) {
        // a block that cannot be mapped now is given up: the client sees the stream end, only its ring stays full
        let _ = self.with_ring(i, client, |s, ring| s.drop_queue(ring));
        if let (Some(s), Some(c)) = (&mut self.streams[i], &mut self.clients[client]) {
            s.play = Play::Idle;
            c.news.ended |= 1 << s.slot;
            c.signal = true;
        }
    }

    /// Runs `f` on stream `i` and its ring, mapping the block for the moment if it is not.
    fn with_ring<R>(&mut self, i: usize, client: usize, f: impl FnOnce(&mut Stream, &Ring) -> R) -> Result<R, isize> {
        let (Some(s), Some(c)) = (&mut self.streams[i], &self.clients[client]) else { return Err(err::EBADF) };
        if !c.mapped {
            self.mem.map(c.key)?;
        }
        let r = match self.mem.block(c.key).and_then(|b| b.ring(s.slot)) {
            Some(ring) => Ok(f(s, &ring)),
            None => Err(err::EIO),
        };
        if !c.mapped {
            self.mem.unmap(c.key);
        }
        r
    }

    /// Maps the blocks that are played from and lets go of the others.
    fn sync_windows(&mut self) {
        for (i, c) in self.clients.iter_mut().enumerate() {
            let Some(c) = c else { continue };
            let mine = |s: &&Stream| s.owner == Some(i as u8) && s.play != Play::Idle;
            let mut playing = self.streams.iter().flatten().filter(mine);
            let front = c.pid == self.focus;
            let need = if front { playing.next().is_some() } else { playing.any(|s| !s.voice.faded()) };
            if need && !c.mapped {
                // no window free: tried again with the next part, the streams wait
                c.mapped = self.mem.map(c.key).is_ok();
            } else if !need && c.mapped {
                self.mem.unmap(c.key);
                c.mapped = false;
            }
        }
    }

    /// Whether there is anything to render: something plays for the app in front, a sound is still dying away, or a notice's
    /// tone plays.
    pub fn active(&self) -> bool {
        self.tone.playing()
            || self.streams.iter().flatten().any(|s| {
                match s.owner.and_then(|o| self.clients[usize::from(o)].as_ref()) {
                    Some(c) if s.play != Play::Idle => c.pid == self.focus || !s.voice.faded(),
                    _ => !s.voice.silent() && !s.voice.faded(),
                }
            })
    }

    /// The person set the volume to 0, and what was heard before that has faded out: whatever plays is only counted down.
    pub fn muted(&self) -> bool {
        self.master == 0 && !self.tone.heard() && self.streams.iter().flatten().all(|s| s.voice.faded())
    }

    /// The next part of the output.
    pub fn render(&mut self, out: &mut [i16; PART]) {
        let mut sum = [0i32; PART];
        self.sync_windows();
        for slot in &mut self.streams {
            let Some(s) = slot else { continue };
            let client = s.owner.and_then(|o| self.clients[usize::from(o)].as_mut());
            match client {
                Some(c) if s.play != Play::Idle => {
                    let front = c.pid == self.focus;
                    if !front && s.voice.faded() {
                        continue; // held
                    }
                    let Some(ring) = self.mem.block(c.key).and_then(|b| b.ring(s.slot)) else { continue };
                    let before = c.news;
                    s.mix(&ring, if front { s.level } else { 0 }, &mut sum, &mut c.news);
                    c.signal |= c.news != before;
                }
                owner => {
                    if !s.voice.silent() && !s.voice.faded() {
                        s.voice.mix(&mut sum, s.level, || None);
                    } else if owner.is_none() {
                        *slot = None;
                    }
                }
            }
        }
        self.tone.mix(&mut sum, self.master);
        clip(&sum, out);
        // what ended in this part needs its window no more, and there may be no next part
        self.sync_windows();
    }

    /// Tells the clients that have news: `send(badge)` raises the client's bit and says whether that is done with. False: one
    /// is not, and is told at the next call.
    pub fn signal(&mut self, mut send: impl FnMut(u32) -> bool) -> bool {
        let mut all = true;
        for c in self.clients.iter_mut().flatten().filter(|c| c.signal) {
            c.signal = !send(c.conn);
            all &= !c.signal;
        }
        all
    }

    fn client(&self, conn: u32) -> Option<usize> {
        self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.conn == conn))
    }

    /// The caller's open stream `slot`: its place and its client's.
    fn stream(&self, who: Caller, slot: u8) -> Result<(usize, usize), isize> {
        let c = self.client(who.conn).ok_or(err::EBADF)?;
        let mine = |s: &Option<Stream>| s.as_ref().is_some_and(|s| s.owner == Some(c as u8) && s.slot == slot);
        Ok((self.streams.iter().position(mine).ok_or(err::EBADF)?, c))
    }

    /// Streams of process `pid`, over its connections.
    fn held_by(&self, pid: u32) -> usize {
        let of = |o: u8| self.clients[usize::from(o)].as_ref().is_some_and(|c| c.pid == pid);
        self.streams.iter().flatten().filter(|s| s.owner.is_some_and(of)).count()
    }

    /// Answers the message `req` into `out`: the reply's length, and the handle that goes with it (`undelivered` when it did
    /// not arrive). A message that cannot be read gets an error too, or its sender would wait for ever.
    pub fn answer(&mut self, who: Caller, req: &[u8], out: &mut [u8]) -> (usize, Option<u32>) {
        let (h, code) = match msg::decode::<Request>(req) {
            Ok((h, Ok(r))) => match self.call(who, r) {
                Ok((rep, handle)) => match msg::encode_at(&rep, h.version, h.txn, out) {
                    Ok(n) => return (n, handle),
                    Err(e) => {
                        if let Some(handle) = handle {
                            self.undelivered(who, handle);
                        }
                        (h, e.errno())
                    }
                },
                Err(code) => (h, code),
            },
            // not from a client: a request carries no status
            Ok((h, Err(_))) => (h, err::EPROTO),
            Err(e) => (Header::peek(req).ok().filter(|h| h.kind == Kind::Request).unwrap_or(NO_HEADER), e.errno()),
        };
        (msg::encode_error(&h, code, out).unwrap_or(0), None)
    }

    /// Answers one request. A handle that comes with the reply is for the client: `undelivered` when it did not arrive.
    pub fn call(&mut self, who: Caller, req: Request) -> Result<(Reply, Option<u32>), isize> {
        manifest::permits(who.caps, id::AUDIO, req.op(), None)?;
        let audible = who.pid == self.focus;
        let rep = match req {
            Request::Info => {
                let free = (STREAMS - self.held_by(who.pid).min(STREAMS)) as u8;
                Reply::Info { present: self.present, audible, free }
            }
            Request::Open { rate, volume } => return self.open(who, rate, volume),
            Request::Start { stream, last } => {
                self.start(who, stream, last)?;
                Reply::Started
            }
            Request::Stop { stream } => {
                let (i, c) = self.stream(who, stream)?;
                self.with_ring(i, c, |s, ring| s.drop_queue(ring))?;
                self.forget(c, stream);
                Reply::Stopped
            }
            Request::Volume { stream, volume } => {
                let (i, _) = self.stream(who, stream)?;
                if let Some(s) = &mut self.streams[i] {
                    s.volume = volume.min(VOLUME_MAX);
                }
                self.set_level(i);
                Reply::VolumeSet
            }
            Request::Events => {
                let c = self.client(who.conn).and_then(|c| self.clients[c].as_mut());
                let news = c.map_or(Events::default(), |c| core::mem::take(&mut c.news));
                Reply::Events(Events { audible, ..news })
            }
            Request::Close { stream } => {
                let (i, c) = self.stream(who, stream)?;
                self.let_go(i);
                self.forget(c, stream);
                Reply::Closed
            }
            Request::Note { level } => {
                let now = self.mem.now_us();
                if level.sounds() && now >= self.next_tone {
                    self.next_tone = now.saturating_add(TONE_GAP_US);
                    self.tone.begin();
                }
                Reply::Noted
            }
        };
        Ok((rep, None))
    }

    fn forget(&mut self, client: usize, slot: u8) {
        if let Some(c) = &mut self.clients[client] {
            c.forget(slot);
        }
    }

    fn open(&mut self, who: Caller, rate: u32, volume: u8) -> Result<(Reply, Option<u32>), isize> {
        if !self.present {
            return Err(err::ENODEV);
        }
        if self.held_by(who.pid) >= STREAMS {
            return Err(err::ENOSPC);
        }
        // a sound that only dies away makes room for a new one
        let free = |s: &Option<Stream>| s.as_ref().is_none_or(|s| s.owner.is_none());
        let empty = self.streams.iter().position(Option::is_none);
        let i = empty.or_else(|| self.streams.iter().position(free)).ok_or(err::ENOSPC)?;
        let (c, handle) = match self.client(who.conn) {
            Some(c) => (c, None),
            None => {
                let (c, handle) = self.welcome(who)?;
                (c, Some(handle))
            }
        };
        let used = |n: u8| self.streams.iter().flatten().any(|s| s.owner == Some(c as u8) && s.slot == n);
        // the process holds fewer than STREAMS, so its connection has a free slot
        let slot = (0..STREAMS as u8).find(|&n| !used(n)).ok_or(err::ENOSPC)?;
        self.streams[i] = Some(Stream::new(c as u8, slot, rate, volume));
        self.set_level(i);
        if let Err(e) = self.with_ring(i, c, |_, ring| ring.reset()) {
            self.streams[i] = None;
            if let Some(h) = handle {
                self.mem.close_handle(h);
                self.remove(c);
            }
            return Err(e);
        }
        Ok((Reply::Opened { stream: slot, block: handle.is_some() }, handle))
    }

    /// A place, a block and the client's handle to it for a connection that opens its first stream.
    fn welcome(&mut self, who: Caller) -> Result<(usize, u32), isize> {
        if self.clients.iter().flatten().filter(|c| c.pid == who.pid).count() >= PER_PID {
            return Err(err::ENOSPC);
        }
        let c = self.clients.iter().position(Option::is_none).ok_or(err::ENOSPC)?;
        let key = self.mem.create(BLOCK_BYTES as u32)?;
        let handle = self.mem.client_handle(key).inspect_err(|_| self.mem.destroy(key))?;
        let Caller { conn, pid, .. } = who;
        self.clients[c] = Some(Client { conn, pid, key, mapped: false, news: Events::default(), signal: false });
        Ok((c, handle))
    }

    fn start(&mut self, who: Caller, slot: u8, last: bool) -> Result<(), isize> {
        let (i, c) = self.stream(who, slot)?;
        if self.streams[i].as_ref().is_some_and(|s| s.play == Play::Idle) {
            self.forget(c, slot);
        }
        if last && who.pid != self.focus {
            self.end_effect(i, c);
            return Ok(());
        }
        self.with_ring(i, c, |s, ring| {
            (s.dry, s.told) = (0, None);
            s.play = if last { Play::Last } else { Play::On };
            ring.publish(s.read, true);
        })
    }

    /// The stream is its client's no more: what can still be heard dies away.
    fn let_go(&mut self, i: usize) {
        if let Some(s) = &mut self.streams[i] {
            (s.owner, s.play) = (None, Play::Idle);
            if s.voice.silent() || s.voice.faded() {
                self.streams[i] = None;
            }
        }
    }

    fn remove(&mut self, client: usize) {
        for i in 0..POOL {
            if self.streams[i].as_ref().is_some_and(|s| s.owner == Some(client as u8)) {
                self.let_go(i);
            }
        }
        if let Some(c) = self.clients[client].take() {
            self.mem.destroy(c.key);
        }
    }

    /// The connection ended (PEER_CLOSED).
    pub fn peer_closed(&mut self, conn: u32) {
        if let Some(c) = self.client(conn) {
            self.remove(c);
        }
    }

    /// The kernel lost count of which connections ended (PEER_LOST): all of them go, a client that is still there opens again.
    pub fn peer_lost(&mut self) {
        (0..CLIENTS).for_each(|c| self.remove(c));
    }

    /// The reply with `handle` did not reach its client: neither did the block, so the client starts anew.
    pub fn undelivered(&mut self, who: Caller, handle: u32) {
        self.mem.close_handle(handle);
        self.peer_closed(who.conn);
    }
}

#[cfg(test)]
pub(crate) mod tests;
