//! The sound output on the badge (#874, check-c: the one check image with room for the DMA memory). The amplifier stays off;
//! what is judged is what the pads carry, read back by the receiving half of the same I2S (`hw::i2s::loopback`).
//! - `sound.end`: one block and nothing behind it: after its last sample zeros or nothing; what the three pads do then;
//! - `sound.rate`: 48000 samples in a second of the system timer, none late, over the first blocks of a stream;
//! - `sound.pads`: the samples at the pads are the ones written, one for one, from the first on, and the USB port let its two go;
//! - `sound.late`: a process that stops writing gives silence and one late block, no old sound, and can go on;
//! - `sound.cycles`: a hundred starts, ended in turn by STOP, by a closed connection and by the end of the process; after
//!   each one nothing is queued, the clock is off and the DMA idle.
//!
//! The rows play the audio process: they own a data block in PSRAM as process 0 and speak the service's own protocol, so
//! the allocator's book, the copy and the queue are the ones that ship (`crate::sndhost`).
use crate::bringup::{begin, record};
use crate::global::Global;
use crate::platform::hw::{gpio, i2s, i2s::loopback};
use crate::sndhost::Board;
use crate::timebase::now_us;
use lichen_abi::msg::{decode, encode};
use lichen_abi::svc::sndout::{next_seq, Block, Reply, Request, Status, SAMPLES};
use lichen_kcore::check::Tally;
use lichen_kcore::ipc::{ConnInfo, SvcOut, MSG_MAX};
use lichen_kcore::palloc::{Kind, CACHED_BASE, PAGE};
use lichen_kcore::sndout::{Host, SndOut, DESCS};
use loopback::{Tap, TapMem, TAP_SAMPLES};

/// In the loaded image, as `sndhost::MEM`: a check image has no room left in its bss.
#[unsafe(link_section = ".data.sound_tap")]
static TAP: Global<TapMem> = Global::new(TapMem::new());

/// The process the rows play: the lifecycle stage is over, so its place is free.
const INDEX: usize = 0;
const CONN: ConnInfo = ConnInfo { conn: 1, client: 0, pid: 1, badge: 0, caps: 0 };
/// Every 16-bit value comes by once in 65536 samples, and any two in a row differ in many bits.
const STEP: u32 = 0x9E37;
/// The blocks `sound.rate` is measured over: one second.
const RATE_BLOCKS: u32 = 100;
/// Longer than the whole queue.
const DRAIN_MS: u64 = 45;
const CYCLES: u32 = 100;
const IDLE_PASSES: u32 = 1000;

/// Sample `n` of a stream. The first 65535 are not 0.
fn pattern(n: u32) -> i16 {
    (n.wrapping_add(1).wrapping_mul(STEP)) as i16
}

pub fn run(t: &mut Tally) {
    begin("sound");
    let mut rig = match Rig::new() {
        Ok(r) => r,
        Err(e) => return record(t, "sound.rate", Some(false), format_args!("no rig: {e}")),
    };
    end(t, &mut rig);
    rate_and_pads(t, &mut rig);
    late(t, &mut rig);
    cycles(t, &mut rig);
    rig.s.ended(INDEX);
    rig.tap.stop();
    let _ = crate::psram::release_owner(INDEX);
}

struct Rig {
    s: SndOut<Board>,
    tap: Tap,
    block: &'static mut Block,
    addr: u32,
    /// The last number published, and the samples written since START.
    seq: u32,
    made: u32,
}

impl Rig {
    fn new() -> Result<Rig, &'static str> {
        crate::psram::set_quota(INDEX, PAGE).map_err(|_| "quota")?;
        let (_, b) = crate::psram::alloc(INDEX, Kind::Data, PAGE).map_err(|_| "block")?;
        let addr = CACHED_BASE + b.off;
        // SAFETY: a page of PSRAM the allocator just gave to process 0, which does not run: zeroed (a valid `Block`), page
        // aligned, larger than a `Block`, and named by nothing else until `run` releases it, after the last use.
        let block = unsafe { &mut *(addr as *mut Block) };
        let mut s = SndOut::new(Board::new());
        s.host().bring_up();
        if !s.host().present() {
            return Err("output");
        }
        s.started(INDEX, CONN.pid);
        let mem = crate::dma::map()
            .buf(TAP.as_ptr() as usize as u32, loopback::TAP_BYTES, loopback::TAP_ALIGN)
            .map_err(|_| "tap memory")?;
        // SAFETY: core 0 outside any trap; `mem` is `TAP`, internal memory of the kernel (the DMA map checked it) with this
        // one user; the output above is up.
        let tap = unsafe { Tap::new(mem) }.map_err(|_| "tap")?;
        Ok(Rig { s, tap, block, addr: addr as u32, seq: 0, made: 0 })
    }

    fn call(&mut self, r: Request) -> Option<Reply> {
        let mut buf = [0u8; MSG_MAX];
        let len = encode(&r, 1, &mut buf).ok()?;
        let SvcOut::Reply { len, .. } = self.s.call_at(&CONN, &mut buf, len, now_ms()) else { return None };
        decode::<Reply>(buf.get(..len as usize)?).ok()?.1.ok()
    }
    fn status(&mut self) -> Option<Status> {
        match self.call(Request::Status) {
            Some(Reply::Status(s)) => Some(s),
            _ => None,
        }
    }
    fn start(&mut self) -> bool {
        (self.seq, self.made) = (0, 0);
        self.block.begin();
        self.call(Request::Start { addr: self.addr }) == Some(Reply::Started)
    }
    /// One serve pass, and the next block when the last one was taken and `more` allows it.
    fn pass(&mut self, more: bool) {
        self.s.poll(now_ms());
        if more && self.status().is_some_and(|s| s.taken == self.seq) {
            let from = self.made;
            for (n, s) in self.block.begin().iter_mut().enumerate() {
                *s = pattern(from + n as u32);
            }
            self.seq = next_seq(self.seq);
            self.block.publish(self.seq);
            self.made += SAMPLES as u32;
        }
    }
    fn passes(&mut self, ms: u64, more: bool) {
        let t0 = now_us();
        while now_us() - t0 < ms * 1000 {
            self.pass(more);
        }
    }
    /// Write until `blocks` were taken, at most a second.
    fn play(&mut self, blocks: u32) -> bool {
        let t0 = now_us();
        while now_us() - t0 < 1_000_000 {
            self.pass(self.seq < blocks);
            if self.seq == blocks && self.status().is_some_and(|s| s.taken == blocks) {
                return true;
            }
        }
        false
    }
}

fn now_ms() -> u32 {
    (now_us() / 1000) as u32
}

fn spin_us(us: u64) {
    let t0 = now_us();
    while now_us() - t0 < us {}
}

/// What a capture holds: `lead` zeros, then `same` samples of the stream from number `first` on; the rest is `quiet` or not.
struct Heard {
    lead: usize,
    first: u32,
    same: usize,
    quiet: bool,
}
impl Heard {
    /// Look for the stream's samples `0..made`.
    fn of(tap: &Tap, made: u32) -> Heard {
        let lead = (0..TAP_SAMPLES).find(|&i| tap.sample(i) != 0).unwrap_or(TAP_SAMPLES);
        let first = (0..made).find(|&n| lead < TAP_SAMPLES && pattern(n) == tap.sample(lead)).unwrap_or(made);
        let same = (lead..TAP_SAMPLES)
            .take_while(|&i| first + ((i - lead) as u32) < made && tap.sample(i) == pattern(first + (i - lead) as u32))
            .count();
        let quiet = (lead + same..TAP_SAMPLES).all(|i| tap.sample(i) == 0);
        Heard { lead, first, same, quiet }
    }
    /// From the stream's start on without a gap. The receiver follows the frame clock, so it may miss the first frame.
    fn is_from_start(&self) -> bool {
        self.first <= 1 && self.lead <= 8 && self.lead + self.same == TAP_SAMPLES
    }
    /// The last samples of a stream of `made`, and nothing after them.
    fn is_tail(&self, made: u32) -> bool {
        self.same > 0 && self.first + self.same as u32 == made && self.lead + self.same < TAP_SAMPLES && self.quiet
    }
}
impl core::fmt::Display for Heard {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "{} zeros, {} samples from {}, then quiet {}", self.lead, self.same, self.first, self.quiet)
    }
}

/// Highs and changes seen on a pad.
fn watch(pin: u32) -> (u32, u32) {
    let (mut high, mut changes, mut last) = (0, 0, gpio::level_in(pin));
    for _ in 0..2000 {
        let l = gpio::level_in(pin);
        high += l as u32;
        changes += (l != last) as u32;
        last = l;
    }
    (high, changes)
}

/// The register level, before the queue's first use: the last descriptor, so that the queue's own first ones are new.
fn end(t: &mut Tally, r: &mut Rig) {
    let made = SAMPLES as u32;
    let h = r.s.host();
    if let Some(out) = h.out.as_mut() {
        out.fill(0, |w| {
            let n = 2 * w as u32;
            pattern(n) as u16 as u32 | (pattern(n + 1) as u16 as u32) << 16
        });
    }
    h.queue(DESCS - 1, 0, None, false);
    h.start(DESCS - 1);
    // from the middle of the block, so that the capture holds its end and what comes after it
    spin_us(5_000);
    let armed = r.tap.capture();
    spin_us(25_000);
    let pads = [i2s::BCLK_PIN, i2s::LRCLK_PIN, i2s::DIN_PIN].map(watch);
    let amp = gpio::level_in(i2s::AMP_PIN);
    let done = h.finished();
    h.stop();
    let heard = Heard::of(&r.tap, made);
    record(
        t,
        "sound.end",
        Some(armed && heard.is_tail(made) && done == Some(DESCS - 1) && !amp),
        format_args!(
            "{heard}; done {done:?}; after it (highs, changes of 2000) BCLK {:?} LRCLK {:?} DIN {:?}; amplifier {amp}",
            pads[0], pads[1], pads[2]
        ),
    );
}

fn rate_and_pads(t: &mut Tally, r: &mut Rig) {
    let ok = r.tap.capture() && r.start();
    let mut last = r.s.host().finished();
    let (mut n, mut from, mut us) = (0, 0, 0);
    let t0 = now_us();
    while n <= RATE_BLOCKS && now_us() - t0 < 1_500_000 {
        r.pass(true);
        let done = r.s.host().finished();
        if done != last {
            last = done;
            // the first end is the clock's zero, `RATE_BLOCKS` more are the second
            (from, us) = if n == 0 { (now_us(), 0) } else { (from, now_us() - from) };
            n += 1;
        }
    }
    let late = r.status().map(|s| s.late);
    let samples = (n.saturating_sub(1) as u64) * SAMPLES as u64;
    let hz = (samples * 1_000_000).checked_div(us).unwrap_or(0);
    record(
        t,
        "sound.rate",
        Some(ok && n == RATE_BLOCKS + 1 && hz.abs_diff(48_000) <= 10 && late == Some(0)),
        format_args!("{samples} samples in {us} us: {hz} Hz (want 48000 within 10), late {late:?}"),
    );
    let heard = Heard::of(&r.tap, r.made);
    let usb = gpio::usj_holds_pads();
    record(
        t,
        "sound.pads",
        Some(ok && heard.is_from_start() && !usb),
        format_args!("{heard} (want all {TAP_SAMPLES}); the USB port has LRCLK and the amplifier's pin: {usb}"),
    );
    let _ = r.call(Request::Stop);
    r.passes(DRAIN_MS, false);
}

fn late(t: &mut Tally, r: &mut Rig) {
    let before = r.status().map_or(0, |s| s.late);
    let ok = r.start() && r.play(10);
    let made = r.made;
    // well into the last queued block, so that the capture holds the end of the stream and what comes after it
    let t0 = now_us();
    while now_us() - t0 < DRAIN_MS * 1000 && r.status().is_some_and(|s| s.queued > 1) {
        r.pass(false);
    }
    r.passes(4, false);
    let armed = r.tap.capture();
    r.passes(DRAIN_MS, false);
    let dry = r.status();
    let tail = Heard::of(&r.tap, made);
    let ended = tail.is_tail(made);
    // and on: the next sound goes out whole
    let again = r.tap.capture();
    r.passes(80, true);
    let on = Heard::of(&r.tap, r.made);
    let went_on = on.first.abs_diff(made) <= 1 && on.lead <= 8 && on.lead + on.same == TAP_SAMPLES;
    let _ = r.call(Request::Stop);
    r.passes(DRAIN_MS, false);
    let after = r.status();
    let counted = dry.is_some_and(|s| s.late == before + 1 && !s.running && s.queued == 0);
    let once = after.is_some_and(|s| s.late == before + 1 && !s.running);
    record(
        t,
        "sound.late",
        Some(ok && armed && again && ended && went_on && counted && once),
        format_args!("of {made}: {tail}; dry {dry:?}; again: {on}; late at the end {:?}", after.map(|s| s.late)),
    );
}

fn cycles(t: &mut Tally, r: &mut Rig) {
    let before = r.status().map_or(0, |s| s.late);
    let mut bad = 0;
    for i in 0..CYCLES {
        let played = r.start() && r.play(5);
        match i % 3 {
            0 => {
                let _ = r.call(Request::Stop);
            }
            1 => r.s.conn_closed(CONN.conn),
            _ => {
                r.s.ended(INDEX);
                r.s.started(INDEX, CONN.pid);
            }
        }
        // whichever way it ended, what was queued plays out
        r.passes(DRAIN_MS, false);
        let clean = r.status().is_some_and(|s| s.present && !s.running && s.queued == 0 && s.taken == 0);
        bad += u32::from(!(played && clean && !r.s.busy() && loopback::at_rest() == [true; 3]));
    }
    let rest = loopback::at_rest();
    // what a pass costs while nothing plays
    let c0 = crate::csr::mcycle() as u32;
    for _ in 0..IDLE_PASSES {
        core::hint::black_box(r.s.poll(0));
    }
    let idle = (crate::csr::mcycle() as u32).wrapping_sub(c0) / IDLE_PASSES;
    let armed = r.tap.capture() && r.start();
    r.passes(80, true);
    let heard = Heard::of(&r.tap, r.made);
    let late = r.status().map_or(u32::MAX, |s| s.late).wrapping_sub(before);
    r.s.conn_closed(CONN.conn);
    record(
        t,
        "sound.cycles",
        Some(bad == 0 && armed && heard.is_from_start() && late == 0),
        format_args!(
            "{CYCLES} starts, {bad} bad; at rest (clock off, stopped, DMA idle) {rest:?}, a pass without sound {idle} \
             cycles; the next one: {heard}; late {late}"
        ),
    );
}
