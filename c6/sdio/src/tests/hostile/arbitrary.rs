//! Arbitrary and half-valid frames, in any order and with any timing, from a fixed set of seeds: a failure names the seed
//! and the step, and comes back the same.
use super::*;
use lichen_link::lora::{L_RADIO, L_SWEEP, L_TX};
#[cfg(feature = "ble")]
use lichen_link::msg::T_BT_SET;
use lichen_link::wifi::{W_JOIN, W_STATUS_REQ};
use lichen_link::{HEADER_LEN, Hello, MAX_FRAME};

const SEEDS: u64 = 150;
const STEPS: u32 = 500;

/// xorshift64*: enough to pick cases, and no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u32) as usize]
    }
    fn bytes(&mut self, max: u32) -> Vec<u8> {
        (0..self.below(max + 1)).map(|_| self.next() as u8).collect()
    }
}

/// What a radio may rest on, as an onlooker of the wire knows it.
#[derive(Default)]
struct Seen {
    /// The session the device is in (its count), and when the one before ended.
    session: Option<u32>,
    ended_ms: Option<u32>,
    /// A JOIN, a scan request and a RADIO Rx went out in this session.
    join: bool,
    scan: bool,
    rx: bool,
    /// BT_SET on went out in this session (#873).
    #[cfg(feature = "ble")]
    bt: bool,
}

struct Fuzz {
    b: Bench,
    /// Most of what ends a session is left out.
    calm: bool,
    g: Rng,
    seen: Seen,
    /// This session is driven with frames built by hand, not by the host's link (each uses up the other's numbers).
    by_hand: bool,
    /// The next sequence number of the frames built by hand.
    seq: u32,
    /// The last frames sent, to be sent again or damaged.
    old: Vec<Vec<u8>>,
}

impl Fuzz {
    fn new(seed: u64) -> Fuzz {
        let mut b = Bench::new();
        // half of them with the airtime of a long uptime, and with sessions long enough to use it
        let calm = seed % 2 == 1;
        b.s.now = if calm { 4_000_000 } else { 1 };
        Fuzz { b, calm, g: Rng(seed), seen: Seen::default(), by_hand: false, seq: 0, old: vec![vec![0; HEADER_LEN]] }
    }

    /// One transfer from the host, if the device has a buffer for it (without one the host has no token).
    fn feed(&mut self, frame: &[u8], eof: bool) {
        let s = &mut self.b.s;
        s.arm();
        if s.armed.is_empty() {
            s.pump();
            s.arm();
        }
        let Some(b) = s.armed.pop_front() else { return };
        let len = (frame.len().div_ceil(4) * 4).min(MAX_FRAME);
        let buf = &mut s.bufs.rx[usize::from(b)];
        buf[..len].fill(0xEE);
        buf[..frame.len()].copy_from_slice(frame);
        s.eng.rx_done(len as u16, eof);
        s.sent_ms = s.now;
        let body = frame.get(HEADER_LEN..).unwrap_or(&[]);
        let on = |c: Channel| frame.get(2) == Some(&(c.index() as u8));
        self.seen.join |= on(Channel::Wifi) && body.first() == Some(&W_JOIN);
        self.seen.scan |= on(Channel::Wifi) && body.starts_with(&[W_SCAN_REQ]);
        self.seen.rx |= on(Channel::Lora) && body.starts_with(&[L_RADIO, RadioMode::Rx as u8]);
        #[cfg(feature = "ble")]
        {
            self.seen.bt |= on(Channel::Control) && body == [T_BT_SET, 1];
        }
        if self.old.len() < 8 {
            self.old.push(frame.to_vec());
        } else {
            let i = self.g.below(8) as usize;
            self.old[i] = frame.to_vec();
        }
    }

    /// The device works, the radios follow (now and then a join, a scan or a frame on air takes long), and everything is checked.
    fn settle(&mut self) {
        self.b.s.pump();
        self.note_session();
        self.b.r.step(&mut self.b.s);
        self.check();
    }

    fn note_session(&mut self) {
        let e = &self.b.s.eng;
        let session = (e.link().state() == State::Up).then_some(e.stats.up);
        if session != self.seen.session {
            self.seen = Seen { session, ended_ms: Some(self.b.s.now), ..Seen::default() };
            self.seq = 0;
            self.by_hand = self.b.s.host.session() != self.b.s.eng.link().session();
        }
    }

    fn check(&self) {
        let (s, r, seen) = (&self.b.s, &self.b.r, &self.seen);
        let silent = s.now - s.sent_ms;
        // a session without a radio channel may be a peer without heartbeats: it is not counted out
        if s.eng.link().caps() & lichen_link::RADIO_CAPS != 0 || r.wifi_on || r.lora_on {
            assert!(silent <= LOSS_MS, "a session or a radio outlives its host: silent for {silent} ms");
        }
        let grace = seen.ended_ms.is_some_and(|at| s.now - at <= LOSS_MS);
        assert!(
            !r.wifi_on || (seen.session.is_some() && (seen.join || seen.scan)) || grace,
            "the station is on and nobody asked"
        );
        assert!(!r.lora_on || (seen.session.is_some() && seen.rx), "LoRa is on and nobody asked");
        #[cfg(feature = "ble")]
        assert!(!r.bt.on() || (seen.session.is_some() && seen.bt), "Bluetooth is on and nobody asked");
        s.assert_books();
    }

    /// A frame the host's own link builds: right in every field, whatever the body.
    fn send(&mut self, ch: Channel, body: &[u8]) {
        let mut out = [0u8; MAX_FRAME];
        if let Ok(n) = self.b.s.host.send(ch, body, &mut out) {
            self.feed(&out[..n], true);
        }
    }

    /// A frame built by hand in the device's present session, with the right checksum and most often the right number.
    fn craft(&mut self, ch: Channel, body: &[u8]) {
        let l = self.b.s.eng.link();
        let (acked, out) = l.acks();
        let session = if self.g.one_in(8) { self.g.next() as u16 } else { l.session() };
        let seq = if self.g.one_in(8) { self.g.next() } else { self.seq };
        let ack = if self.g.one_in(8) { self.g.next() } else { acked.wrapping_add(out) };
        let credit = if self.g.one_in(4) { self.g.next() as u16 } else { 0 };
        let h =
            lichen_link::Header { major: 1, minor: self.g.pick(&[0, 1, 4, 9]), channel: ch, session, seq, ack, credit };
        let mut f = [0u8; MAX_FRAME];
        if let Ok(n) = lichen_link::encode(&h, body, &mut f) {
            self.feed(&f[..n], true);
            // the number is used up only when the device took the frame
            let before = self.b.s.eng.link().counters().rx_ok;
            self.b.s.pump();
            self.seq = self.seq.wrapping_add(self.b.s.eng.link().counters().rx_ok.wrapping_sub(before).min(1));
        }
    }

    /// A HELLO of a host that says about itself what it likes.
    fn craft_hello(&mut self) {
        let g = &mut self.g;
        let h = Hello {
            major: if g.one_in(8) { 2 } else { 1 },
            minor: g.pick(&[0, 1, 2, 3, 4, 255]),
            caps: g.pick(&[u32::MAX, 0x7F, 0, 0xFFFF_FF01]),
            max_frame: g.pick(&[1536, 1536, 0, 23, u16::MAX]),
            window: g.pick(&[4, 4, 0, 1, u16::MAX]),
            credits: [g.pick(&[4, 4, 0, 1, u16::MAX]); 8],
            nonce: g.next(),
            build_id: g.next(),
        };
        let mut body = [0u8; 64];
        let n = Control::Hello(h).encode(&mut body).unwrap();
        self.feed(&frame(Channel::Control, 0, 0, &body[..n]), true);
    }

    fn lora_body(&mut self) -> Vec<u8> {
        let g = &mut self.g;
        let d = RadioParams::DEFAULT;
        let any = RadioParams {
            freq_khz: g.pick(&[869_618, 869_525, 869_400, 868_000, 0, u32::MAX]),
            bw_hz: g.pick(&[62_500, 125_000, 250_000, 500_000, 0]),
            sf: g.pick(&[7, 9, 12, 5, 255]),
            cr: g.pick(&[5, 8, 0, 255]),
            tx_dbm: g.pick(&[22, 2, 23, i8::MIN, i8::MAX]),
        };
        let data = g.bytes(255);
        let r = match g.below(6) {
            0 | 1 => Lora::Radio { mode: RadioMode::Rx },
            2 => Lora::Radio { mode: RadioMode::Off },
            3 => Lora::Params(if g.one_in(2) { d } else { any }),
            _ => Lora::Tx {
                seq: g.next() as u16,
                class: g.pick(&[Class::Mesh, Class::Mesh, Class::Bulk]),
                prio: Prio::Message,
                frame: &data,
            },
        };
        let mut b = [0u8; lichen_link::lora::BODY_MAX];
        let n = r.encode(&mut b).unwrap_or(0);
        b[..n].to_vec()
    }

    /// The switch, a command (on the list, transmitting, of a wrong length), data, or a command cut short.
    #[cfg(feature = "ble")]
    fn bt_body(&mut self) -> (Channel, Vec<u8>) {
        use super::bluetooth::{HARMLESS, command};
        let g = &mut self.g;
        let op = g.pick(&[0x0C03, 0x1001, 0x1009, 0x2002, 0x0C01, 0x2001, 0x200A, 0x200C, 0x2006, 0xFC00]);
        let len = g.pick(&[0, 0, 0, 8, 8, 1, 15, 255]);
        let (op, len) = if g.one_in(3) { (op, len) } else { g.pick(&HARMLESS) };
        let mut b = command(op, &vec![g.next() as u8; len]);
        match g.below(8) {
            0..=2 => return (Channel::Control, vec![T_BT_SET, u8::from(!g.one_in(4))]),
            3 => b[0] = g.pick(&[0, 2, 3, 4, 255]),
            4 => b.truncate(g.below(b.len() as u32 + 1) as usize),
            _ => {}
        }
        (Channel::Hci, b)
    }

    /// The controller's side: no memory, no answer, or words that nobody asked for.
    #[cfg(feature = "ble")]
    fn bt_controller(&mut self) {
        let g = &mut self.g;
        self.b.r.bt.no_memory = g.one_in(8);
        self.b.r.bt.mute = g.one_in(4);
        let mut b = g.bytes(255);
        if g.one_in(2) && b.len() > 3 {
            let n = b.len() as u8 - 3;
            b[..3].copy_from_slice(&[4, g.pick(&[0x0E, 0x0F, 0x3E, 0x10]), n]);
        }
        self.b.s.eng.ble.from_controller(&b);
    }

    /// A body for a channel: a good one, one with a good kind and anything after it, or anything.
    fn body(&mut self) -> (Channel, Vec<u8>) {
        #[cfg(feature = "ble")]
        if self.g.one_in(3) {
            return self.bt_body();
        }
        match self.g.below(8) {
            0 => (Channel::Wifi, join_body(if self.g.one_in(2) { b"a" } else { b"b" })),
            1 => (Channel::Wifi, vec![self.g.pick(&[W_LEAVE, W_SCAN_REQ, W_STATUS_REQ])]),
            2 | 3 => (Channel::Lora, self.lora_body()),
            4 => {
                let (ch, kind) = self.g.pick(&[
                    (Channel::Wifi, W_JOIN),
                    (Channel::Lora, L_TX),
                    (Channel::Lora, L_RADIO),
                    (Channel::Lora, L_SWEEP),
                    (Channel::Control, 1),
                ]);
                let mut b = vec![kind];
                b.extend(self.g.bytes(60));
                (ch, b)
            }
            5 => (Channel::Net, self.g.bytes(1514)),
            _ => (self.g.pick(&Channel::ALL), self.g.bytes(80)),
        }
    }

    /// An old frame again, whole or damaged, cut short, or bytes that never were a frame.
    fn junk(&mut self) {
        let i = self.g.below(self.old.len() as u32) as usize;
        let mut f = self.old[i].clone();
        match self.g.below(4) {
            0 => {}
            1 => {
                let at = self.g.below(f.len().max(1) as u32) as usize;
                if let Some(b) = f.get_mut(at) {
                    *b ^= 1 << self.g.below(8);
                }
            }
            2 => f.truncate(self.g.below(f.len() as u32 + 1) as usize),
            _ => f = self.g.bytes(MAX_FRAME as u32),
        }
        // a transfer longer than a buffer goes on in the next one, and ends there
        if self.g.one_in(8) {
            self.feed(&f, false);
            f = self.g.bytes(MAX_FRAME as u32);
        }
        self.feed(&f, true);
    }

    fn step(&mut self) {
        #[cfg(feature = "ble")]
        if self.g.one_in(6) {
            self.bt_controller();
        }
        let mut what = self.g.below(20);
        if self.calm && what < 8 && !self.g.one_in(10) {
            what = 19;
        }
        // most time is spent in a session
        if self.seen.session.is_none() && self.g.one_in(2) {
            what = self.g.below(2);
        }
        match what {
            0 => self.b.s.hello(),
            1 => self.craft_hello(),
            2 => {
                self.b.resync();
                self.b.s.sent_ms = self.b.s.now;
            }
            3 => {
                let mut out = [0u8; 128];
                let c = Control::Quiesce { reason: QuiesceReason::Reset, token: self.g.next() };
                if let Ok(n) = self.b.s.host.send_control(&c, &mut out) {
                    self.feed(&out[..n], true);
                }
            }
            4 | 5 => self.junk(),
            6 => {
                self.b.r.stuck = self.g.one_in(4);
                self.b.r.takes_ms = self.g.pick(&[0, 0, 3000, NEVER]);
                // a host that goes on talking while nobody answers a join: only then does an attempt reach its limit
                if self.b.r.takes_ms == NEVER && self.g.one_in(2) {
                    self.b.run_by(JOIN_LIMIT_MS, 250, true);
                }
            }
            7 => self.b.s.now += self.g.pick(&[900, LOSS_MS - 1, LOSS_MS, LOSS_MS + 1, 20_000, 300_000]),
            _ if self.by_hand != self.g.one_in(40) => {
                let (ch, body) = self.body();
                self.craft(ch, &body);
            }
            _ => {
                // one, or a few that the device finds together
                for _ in 0..self.g.pick(&[1, 1, 1, 5]) {
                    let (ch, body) = self.body();
                    self.send(ch, &body);
                }
            }
        }
        self.settle();
        self.b.s.now += self.g.below(400);
        self.settle();
    }
}

#[test]
fn whatever_arrives_the_radios_keep_their_rules() {
    let (mut joins, mut lora, mut shots, mut sessions) = (0, 0, 0, 0);
    // joins and scans ended by a LEAVE, and at their limit
    let mut given_up = [0usize; 2];
    #[cfg(feature = "ble")]
    let (mut bt_starts, mut bt_cmds) = (0, 0);
    for seed in 1..=SEEDS {
        let mut f = Fuzz::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for i in 0..STEPS {
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.step()));
            assert!(run.is_ok(), "seed {seed}, step {i}");
            lora += u32::from(f.b.r.lora_on);
        }
        assert_lawful(&f.b.r);
        for (n, why) in given_up.iter_mut().zip([Stop::Unwanted, Stop::TimeUp]) {
            *n += f.b.r.given_up.iter().filter(|w| **w == why).count();
        }
        joins += f.b.r.joins;
        #[cfg(feature = "ble")]
        {
            bt_starts += f.b.r.bt.starts;
            bt_cmds += f.b.r.bt.cmds;
        }
        shots += f.b.r.shots.len();
        sessions += f.b.s.eng.stats.up;
        // and an honest host is served after all that
        f.b.r.stuck = false;
        f.b.r.takes_ms = 0;
        f.b.s.hello();
        f.b.join();
        f.b.lora(&Lora::Radio { mode: RadioMode::Rx });
        f.b.run(1000, true);
        assert!(f.b.r.wifi_on && f.b.r.lora_on, "seed {seed}");
    }
    // the cases are only worth something when they get past the first check
    #[cfg(feature = "ble")]
    assert!(bt_starts > 1000 && bt_cmds > 500, "{bt_starts} {bt_cmds}");
    assert!(given_up.iter().all(|n| *n > 5), "{given_up:?}");
    assert!(joins > 1000 && lora > 1000 && shots > 100 && sessions > 1000, "{joins} {lora} {shots} {sessions}");
}
