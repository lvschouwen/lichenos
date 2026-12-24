//! The device end against a real `Role::Host` link, in memory: a simulated DMA arms, fills and drains the buffers the way
//! the SDIO hardware does, so the whole path (handshake, channels, credits, priority, loss, pools) runs as on the badge.
use crate::engine::*;
use crate::pool::Owner;
use lichen_link::{
    BtState, CAP_BT, CHANNELS, Channel, Config, Control, Event, HEADER_LEN, Link, Role, SendError, State,
};
use std::boxed::Box;
use std::collections::VecDeque;
use std::vec::Vec;
use std::{format, vec};

mod hostile;

#[derive(Default)]
struct TestBl {
    lvl: (u8, u8),
    drives: bool,
}
impl Backlight for TestBl {
    fn apply(&mut self, d: u8, k: u8) -> Option<(u8, u8)> {
        if self.drives {
            // what the hardware shows after the duty round trip
            let rb = |p: u8| crate::backlight::percent(crate::backlight::duty(p));
            self.lvl = (rb(d), rb(k));
            Some(self.lvl)
        } else {
            None
        }
    }
    fn level(&self) -> (u8, u8) {
        self.lvl
    }
}

/// A diag body: its kind byte then the bytes.
fn kind(k: u8, p: &[u8]) -> Vec<u8> {
    let mut v = vec![k];
    v.extend_from_slice(p);
    v
}

fn host_cfg() -> Config {
    host_cfg_with(1536)
}

fn host_cfg_with(max_frame: u16) -> Config {
    Config {
        caps: 0xbf | CAP_BT,
        required: Channel::Control.cap(),
        max_frame,
        window: 4,
        credits: [4, 4, 2, 4, 2, 2, 0, 2],
        build_id: 0x1234_5678,
        heartbeat_ms: 1000,
        loss_ms: 5000,
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum Got {
    Data(Channel, Vec<u8>),
    Ctl(Control),
}

struct Sim {
    eng: Engine<TestBl>,
    bufs: Box<Bufs>,
    host: Link,
    armed: VecDeque<u8>,
    now: u32,
    /// When the host last sent anything.
    sent_ms: u32,
    nonce: u32,
    /// What the host received from the device, in order, and the channels of every frame that crossed (with carriers).
    got: Vec<Got>,
    wire: Vec<Channel>,
    ack: bool,
    last_hello: Vec<u8>,
    /// Frames the host refused (a REFUSE it did not ask for is `NotAllowed`).
    host_refused: usize,
}

impl Sim {
    fn new(drives: bool) -> Sim {
        Sim {
            eng: Engine::new(0xAABB_CCDD, [7; 16], 42, TestBl { lvl: (30, 10), drives }).with_station(),
            bufs: Box::new(Bufs::new()),
            host: Link::new(Role::Host, host_cfg()),
            armed: VecDeque::new(),
            now: 1,
            sent_ms: 0,
            nonce: 0x1111,
            got: Vec::new(),
            wire: Vec::new(),
            ack: true,
            last_hello: Vec::new(),
            host_refused: 0,
        }
    }

    fn arm(&mut self) {
        while let Some(b) = self.eng.rx_arm() {
            self.armed.push_back(b);
        }
    }

    /// The host's frame as the DMA delivers it: into the head armed buffer, padded to a word.
    fn deliver(&mut self, frame: &[u8]) {
        self.sent_ms = self.now;
        self.arm();
        let b = self.armed.pop_front().expect("the host sent with no armed buffer (no token)");
        let len = frame.len().div_ceil(4) * 4;
        let buf = &mut self.bufs.rx[usize::from(b)];
        buf[..frame.len()].copy_from_slice(frame);
        buf[frame.len()..len].fill(0xEE);
        self.eng.rx_done(len as u16, true);
    }

    /// One pass of the kernel thread: the engine works, the DMA drains the frames, the host reads them.
    fn pump(&mut self) {
        for _ in 0..40 {
            self.nonce = self.nonce.wrapping_mul(2654435761).wrapping_add(1);
            self.arm();
            let t = Time { ms: self.now, us: u64::from(self.now) * 1000 };
            self.eng.poll(&mut self.bufs, t, self.nonce);
            self.arm();
            let mut moved = false;
            while let Some(s) = self.eng.tx_next() {
                moved = true;
                let frame = self.bufs.tx[usize::from(s.buf)][..usize::from(s.len)].to_vec();
                self.eng.tx_done();
                self.host_rx(&frame);
            }
            if !moved && self.eng.rx.peek_ready().is_none() {
                break;
            }
        }
    }

    fn host_rx(&mut self, frame: &[u8]) {
        let mut reply = [0u8; 128];
        self.wire.push(Channel::from_u8(frame[2]).unwrap());
        let Ok(rx) = self.host.on_frame(frame, &mut reply) else {
            self.host_refused += 1;
            return;
        };
        match rx.event {
            Event::Data { channel, payload } => {
                self.got.push(Got::Data(channel, payload.to_vec()));
                self.host.grant(channel, 1).unwrap();
            }
            Event::Control(c) => {
                self.got.push(Got::Ctl(c));
                self.host.grant(Channel::Control, 1).unwrap();
            }
            _ => {}
        }
        // the host acks and grants with a carrier when it has something to say
        let mut out = [0u8; 64];
        let chans: &[Channel] = if self.ack { &Channel::ALL } else { &[] };
        for &ch in chans {
            if let Ok(n) = self.host.carrier(ch, &mut out) {
                let f = out[..n].to_vec();
                self.deliver(&f);
            }
        }
    }

    fn hello(&mut self) {
        self.nonce = self.nonce.wrapping_add(7919);
        let mut out = [0u8; 128];
        let n = self.host.start(self.nonce, &mut out).unwrap();
        let f = out[..n].to_vec();
        self.last_hello = f.clone();
        self.deliver(&f);
        self.pump();
        assert_eq!(self.host.state(), State::Up, "handshake");
    }

    fn up() -> Sim {
        let mut s = Sim::new(true);
        s.hello();
        s
    }

    fn send(&mut self, ch: Channel, payload: &[u8]) -> Result<(), SendError> {
        let mut out = vec![0u8; 1536];
        let n = self.host.send(ch, payload, &mut out)?;
        self.deliver(&out[..n]);
        Ok(())
    }

    fn send_ctl(&mut self, c: Control) {
        let mut out = [0u8; 128];
        let n = self.host.send_control(&c, &mut out).unwrap();
        self.deliver(&out[..n]);
    }

    fn host_ack_off(&mut self) {
        self.ack = false;
    }

    fn take(&mut self) -> Vec<Got> {
        std::mem::take(&mut self.got)
    }

    /// Every buffer has one owner and, with nothing in flight, all of them are accounted for.
    fn assert_books(&self) {
        let (r, t) = (self.eng.rx.pool(), self.eng.tx.pool());
        assert_eq!(r.count(Owner::Free) + r.count(Owner::App) + r.count(Owner::Hw), RX_BUFS);
        assert_eq!(t.count(Owner::Free) + t.count(Owner::App) + t.count(Owner::Hw), TX_BUFS);
        assert_eq!(r.count(Owner::Hw), self.armed.len(), "the DMA list and the books agree");
    }
}

#[test]
fn handshake_brings_the_link_up_with_the_channels_served() {
    let s = Sim::up();
    assert_eq!(s.eng.link().state(), State::Up);
    assert_eq!(
        s.eng.link().caps(),
        Channel::Control.cap()
            | Channel::Diag.cap()
            | Channel::Backlight.cap()
            | Channel::Wifi.cap()
            | Channel::Net.cap()
            | CAP_BT
            | if cfg!(feature = "ble") { Channel::Hci.cap() } else { 0 }
    );
    assert_eq!(s.eng.stats.up, 1);
    s.assert_books();
}

/// #873: an image without a Bluetooth controller says so, each time it is asked.
#[cfg(not(feature = "ble"))]
#[test]
fn an_image_without_bluetooth_refuses_to_switch_it_on() {
    let mut s = Sim::up();
    for _ in 0..10 {
        s.send_ctl(Control::BtSet { on: true });
        s.pump();
        let not_here = BtState::Refused(lichen_link::msg::bt_refusal::NOT_IN_IMAGE);
        assert_eq!(s.take(), vec![Got::Ctl(Control::BtState(not_here))]);
    }
    s.send_ctl(Control::BtSet { on: false });
    // an answer that waits goes first
    s.send_ctl(Control::TimeReq { t1: 1 });
    s.pump();
    assert!(matches!(s.take().as_slice(), [Got::Ctl(Control::Time { .. }), Got::Ctl(Control::BtState(BtState::Off))]));
    // nothing of a session that ended is told to the next one
    s.send_ctl(Control::BtSet { on: true });
    s.hello();
    assert_eq!(s.take(), vec![]);
    s.assert_books();
}

#[test]
fn a_host_that_does_not_know_the_bluetooth_switch_is_never_sent_its_messages() {
    let mut s = Sim::new(true);
    s.host = Link::new(Role::Host, Config { caps: 0xbf, ..host_cfg() });
    s.hello();
    assert_eq!(s.eng.link().caps() & CAP_BT, 0);
    s.now += 1000;
    s.pump();
    assert_eq!(s.take(), vec![]);
}

#[test]
fn ident_names_the_firmware() {
    let mut s = Sim::up();
    s.send_ctl(Control::IdentReq);
    s.pump();
    match s.take().as_slice() {
        [Got::Ctl(Control::Ident(i))] => {
            assert_eq!((i.chip, i.build_id, i.md5), (CHIP_ESP32C6, 0xAABB_CCDD, [7; 16]));
            assert_eq!((i.major, i.minor), (lichen_link::VERSION_MAJOR, lichen_link::VERSION_MINOR));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn time_answers_with_the_device_clock_and_a_nonzero_generation() {
    let mut s = Sim::up();
    s.now = 5000;
    s.send_ctl(Control::TimeReq { t1: 777 });
    s.pump();
    assert_eq!(s.take(), vec![Got::Ctl(Control::Time { t1: 777, t2: 5_000_000, r#gen: 42 })]);
    // a boot generation of 0 is never offered: the engine makes it 1
    let mut s = Sim::new(true);
    s.eng = Engine::new(1, [0; 16], 0, TestBl::default());
    s.hello();
    s.send_ctl(Control::TimeReq { t1: 1 });
    s.pump();
    assert!(matches!(s.take().as_slice(), [Got::Ctl(Control::Time { r#gen: 1, .. })]));
}

#[test]
fn quiesce_is_acknowledged_with_its_token() {
    let mut s = Sim::up();
    s.send_ctl(Control::Quiesce { reason: lichen_link::QuiesceReason::Reset, token: 0xCAFE });
    s.pump();
    assert_eq!(s.take(), vec![], "the radio thread may be in a scan or about to join");
    assert_eq!(s.eng.take_wifi(), Some(lichen_link::wifi::Request::Leave));
    s.pump();
    assert_eq!(s.take(), vec![Got::Ctl(Control::QuiesceAck { token: 0xCAFE })]);
    assert_eq!(s.eng.quiesced, Some(0xCAFE));
}

#[test]
fn diag_echo_returns_the_payload_and_gives_the_credit_back() {
    let mut s = Sim::up();
    for i in 0..20u8 {
        let p: Vec<u8> = (0..(i as usize * 13 + 1)).map(|x| x as u8 ^ i).collect();
        s.send(Channel::Diag, &kind(DIAG_ECHO, &p)).expect("credit comes back with every echo");
        s.pump();
        assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, &p))]);
    }
    assert_eq!(s.eng.stats.echo, 20);
    s.assert_books();
    assert_eq!(s.eng.rx.pool().count(Owner::App), 0, "no receive buffer is still held");
}

#[test]
fn a_full_size_frame_is_one_buffer() {
    let mut s = Sim::up();
    let p: Vec<u8> = (0..lichen_link::MAX_PAYLOAD - 1).map(|x| (x * 7) as u8).collect();
    s.send(Channel::Diag, &kind(DIAG_ECHO, &p)).unwrap();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, &p))]);
}

#[test]
fn the_diag_line_goes_out_once_and_a_newer_one_replaces_it() {
    let mut s = Sim::up();
    s.eng.set_line(b"c6 up s=1");
    s.eng.set_line(b"c6 up s=2");
    assert_eq!(s.eng.stats.line_overwritten, 1);
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_LINE, b"c6 up s=2"))]);
    s.pump();
    assert!(s.take().is_empty(), "sent once");
}

#[test]
fn backlight_is_clamped_and_never_claims_what_it_did_not_apply() {
    let mut s = Sim::up();
    for (req, want) in [
        (vec![BL_SET, 50, 50], [BL_SET | BL_REPLY, BL_OK, 50, 50]),
        (vec![BL_SET, 5, 95], [BL_SET | BL_REPLY, BL_OK, BL_MIN, BL_MAX]),
        (vec![BL_SET, 0, 80], [BL_SET | BL_REPLY, BL_OK, 0, BL_MAX]),
        (vec![BL_SET, 101, 5], [BL_SET | BL_REPLY, BL_BAD, 0, BL_MAX]),
        (vec![BL_SET, 5, 95], [BL_SET | BL_REPLY, BL_OK, BL_MIN, BL_MAX]),
        (vec![BL_GET], [BL_GET | BL_REPLY, BL_OK, BL_MIN, BL_MAX]),
        (vec![BL_SET, 1], [BL_SET | BL_REPLY, BL_BAD, BL_MIN, BL_MAX]),
        (vec![9], [9 | BL_REPLY, BL_BAD, BL_MIN, BL_MAX]),
    ] {
        s.send(Channel::Backlight, &req).unwrap();
        s.pump();
        assert_eq!(s.take(), vec![Got::Data(Channel::Backlight, want.to_vec())], "request {req:?}");
    }
    let mut s = Sim::new(false);
    s.hello();
    s.send(Channel::Backlight, &[BL_SET, 50, 50]).unwrap();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Backlight, vec![BL_SET | BL_REPLY, BL_UNSUPPORTED, 30, 10])]);
    assert_eq!(s.eng.stats.backlight_unapplied, 1);
}

#[test]
fn credits_block_the_sender_and_a_returned_credit_unblocks_it() {
    let mut s = Sim::up();
    // two diag credits: the host sends two echoes without the device running in between
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"a")).unwrap();
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"b")).unwrap();
    assert_eq!(s.send(Channel::Diag, &kind(DIAG_ECHO, b"c")), Err(SendError::WouldBlock(lichen_link::Block::Credit)));
    s.pump();
    assert_eq!(s.take().len(), 2);
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"c")).expect("the echoes returned the credits");
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"c"))]);
    s.assert_books();
}

#[test]
fn control_goes_before_bulk() {
    let mut s = Sim::up();
    // an echo, a diag line and an IDENT_REQ all arrive before the device runs once
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"bulk")).unwrap();
    s.send_ctl(Control::IdentReq);
    s.eng.set_line(b"c6 up s=9");
    s.wire.clear();
    s.pump();
    let ident = s.got.iter().position(|g| matches!(g, Got::Ctl(Control::Ident(_)))).expect("ident answered");
    let first_diag_got = s.got.iter().position(|g| matches!(g, Got::Data(Channel::Diag, _))).unwrap();
    assert!(ident < first_diag_got, "IDENT overtook the queued diag frames: {:?}", s.got);
}

#[test]
fn control_is_never_blocked_by_a_full_bulk_window() {
    let mut s = Sim::up();
    // the host stops acking: the window (4, one slot reserved for control) fills with diag frames
    s.host_ack_off();
    for i in 0..6 {
        s.eng.set_line(format!("line {i}").as_bytes());
        s.pump();
    }
    let diag = s.got.iter().filter(|g| matches!(g, Got::Data(Channel::Diag, _))).count();
    assert!(diag <= 3, "bulk may use window - 1 slots, used {diag}");
    s.send_ctl(Control::IdentReq);
    s.pump();
    assert!(s.got.iter().any(|g| matches!(g, Got::Ctl(Control::Ident(_)))), "the reserved slot carried IDENT");
}

#[test]
fn a_silent_host_is_declared_lost_and_a_new_hello_recovers() {
    let mut s = Sim::up();
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"x")).unwrap();
    s.pump();
    s.take();
    // heartbeats keep flowing from the device while the host says nothing
    for _ in 0..4 {
        s.now += 1000;
        s.pump();
    }
    assert_eq!(s.eng.link().state(), State::Up, "4 s of silence is within the 5 s limit");
    s.now += 2000;
    s.pump();
    assert_eq!(s.eng.link().state(), State::Down, "6 s without a frame: lost");
    assert_eq!(s.eng.stats.peer_lost, 1);
    s.assert_books();
    // the host handshakes again with a fresh nonce; a new session tag
    let old = s.host.session();
    s.hello();
    assert_ne!(s.host.session(), old);
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"again")).unwrap();
    s.pump();
    assert!(s.got.iter().any(|g| *g == Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"again"))));
}

#[test]
fn a_restarted_host_hello_replaces_a_live_session() {
    let mut s = Sim::up();
    s.eng.set_line(b"stale");
    s.hello();
    assert_eq!(s.eng.stats.up, 2);
    s.assert_books();
}

#[test]
fn bad_frames_are_counted_and_release_their_buffers() {
    let mut s = Sim::up();
    // too short for a header
    s.deliver(&[1, 2, 3, 4]);
    // a header with a bad CRC
    let mut out = vec![0u8; 1536];
    let n = s.host.send(Channel::Diag, b"zz", &mut out).unwrap();
    out[HEADER_LEN] ^= 0xFF;
    s.deliver(&out[..n]);
    s.pump();
    assert_eq!(s.eng.stats.rx_short, 1);
    assert!(s.eng.link().counters().refused(lichen_link::Refusal::BadCrc) >= 1);
    assert!(s.take().is_empty());
    s.assert_books();
    assert_eq!(s.eng.rx.pool().count(Owner::App), 0);
}

#[test]
fn a_packet_longer_than_a_buffer_is_dropped_and_counted() {
    let mut s = Sim::up();
    s.arm();
    s.armed.pop_front();
    s.armed.pop_front();
    s.eng.rx_done(1536, false);
    s.eng.rx_done(20, true);
    assert_eq!(s.eng.rx.oversize, 1);
    s.pump();
    s.assert_books();
}

#[test]
fn resync_empties_everything_and_the_counters_restart() {
    let mut s = Sim::up();
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"a")).unwrap();
    s.eng.resync();
    s.armed.clear();
    assert_eq!(s.eng.rx.tokens(), 0);
    assert_eq!(s.eng.link().state(), State::Down);
    s.assert_books();
    s.host = Link::new(Role::Host, host_cfg());
    s.hello();
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"b")).unwrap();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"b"))]);
}

#[test]
fn sustained_traffic_keeps_the_pools_bounded() {
    let mut s = Sim::up();
    let mut seed = 12345u32;
    for i in 0..3000u32 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        match seed >> 29 {
            0..=2 => {
                let len = 1 + (seed >> 8) as usize % 1400;
                let _ = s.send(Channel::Diag, &kind(DIAG_ECHO, &vec![i as u8; len]));
            }
            3 => {
                let _ = s.send(Channel::Backlight, &[BL_SET, (seed >> 4) as u8, 40]);
            }
            4 => {
                if s.host.may_send(Channel::Control) {
                    s.send_ctl(Control::IdentReq);
                }
            }
            _ => s.eng.set_line(b"c6 up s=1"),
        }
        s.now += 3;
        s.pump();
        s.assert_books();
    }
    assert_eq!(s.eng.link().state(), State::Up);
    assert_eq!(s.eng.stats.rx_spurious, 0);
    assert!(s.eng.tx.pool().low_water() >= 1, "never ran out of transmit buffers");
}

#[test]
fn channels_the_device_does_not_serve_are_not_granted() {
    let s = Sim::up();
    const BT_CHANNEL: u32 = if cfg!(feature = "ble") { 1 << 5 } else { 0 };
    assert_eq!(
        s.eng.link().caps() & !CAP_BT & !BT_CHANNEL & !0b1001_0111,
        0,
        "only control, diag, backlight, wifi and net"
    );
    assert_eq!(s.host.tx_credit(Channel::Lora), 0);
    assert_eq!(CHANNELS, 8);
}

#[test]
fn a_replayed_hello_is_refused_and_leaves_the_live_session_alone() {
    let mut s = Sim::up();
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"echo me")).unwrap();
    s.send_ctl(Control::IdentReq);
    let (hello, up_before) = (s.last_hello.clone(), s.eng.stats.up);
    s.deliver(&hello);
    s.pump();
    assert_eq!(s.eng.stats.up, up_before, "not a new session");
    assert_eq!(s.eng.link().state(), State::Up);
    assert!(s.host_refused >= 1, "the REFUSE reached the host (which did not ask for one)");
    let got = s.take();
    assert!(got.contains(&Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"echo me"))), "{got:?}");
    assert!(got.iter().any(|g| matches!(g, Got::Ctl(Control::Ident(_)))), "{got:?}");
    s.assert_books();
    // and the credits came back: the session still works
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"again")).unwrap();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"again"))]);
}

#[test]
fn a_truncated_packet_is_counted_once_under_its_own_cause() {
    let mut s = Sim::up();
    let mut out = vec![0u8; 1536];
    let n = s.host.send(Channel::Diag, &[9u8; 100], &mut out).unwrap();
    s.deliver(&out[..n - 30]); // the header promises 100 payload bytes, 70 arrived
    s.pump();
    assert_eq!((s.eng.stats.rx_short, s.eng.stats.rx_bad), (1, 0));
    s.assert_books();
}

#[test]
fn the_diag_fields_fit_the_line_and_show_pool_use() {
    let s = Sim::up();
    let mut keys = Vec::new();
    s.eng.diag_fields(|k, v| keys.push((k, v)));
    assert_eq!(keys.len(), DIAG_FIELDS);
    assert!(keys.len() <= 24 && keys.iter().all(|(k, _)| k.len() <= 10), "{keys:?}");
    assert!(keys.contains(&("sd_link", 1)));
    assert!(keys.iter().any(|(k, v)| *k == "sd_rxlow" && *v as usize <= RX_BUFS));
}

#[test]
fn a_diag_line_longer_than_the_agreed_frame_is_cut_and_acks_still_flow() {
    let mut s = Sim::new(true);
    s.host = Link::new(Role::Host, host_cfg_with(512));
    s.hello();
    s.eng.set_line(&[b'x'; 700]);
    s.send_ctl(Control::IdentReq);
    s.pump();
    let got = s.take();
    let line = got.iter().find_map(|g| if let Got::Data(Channel::Diag, p) = g { Some(p.len()) } else { None });
    assert_eq!(line, Some(512 - HEADER_LEN), "{got:?}");
    assert_eq!(s.eng.stats.line_truncated, 1);
    assert!(got.iter().any(|g| matches!(g, Got::Ctl(Control::Ident(_)))));
    s.eng.set_line(b"next");
    s.pump();
    assert!(s.take().contains(&Got::Data(Channel::Diag, kind(DIAG_LINE, b"next"))), "the line channel is not wedged");
}

#[test]
fn with_no_host_nothing_counts_as_a_drop_and_no_buffer_is_taken() {
    let mut s = Sim::new(true);
    for i in 0..5 {
        s.eng.set_line(format!("c6 up s={i}").as_bytes());
        s.now += 10_000;
        s.pump();
    }
    assert_eq!(s.eng.stats.line_overwritten, 0, "a line replaced while the link is down was never sendable");
    assert_eq!(s.eng.tx.pool().low_water() as usize, TX_BUFS, "an idle pass takes no transmit buffer");
}

#[test]
fn diag_bodies_name_their_kind_and_other_kinds_are_refused_and_counted() {
    let mut s = Sim::up();
    let credit0 = s.host.tx_credit(Channel::Diag);
    for body in [vec![0u8, 1, 2], kind(DIAG_LINE, b"c6 up"), kind(DIAG_ECHO_REPLY, b"x"), vec![200u8]] {
        s.send(Channel::Diag, &body).unwrap();
        s.pump();
    }
    assert_eq!(s.eng.stats.diag_bad_kind, 4);
    assert!(s.take().is_empty(), "nothing is answered");
    assert_eq!(s.host.tx_credit(Channel::Diag), credit0, "every refused body gave its credit back");
    s.assert_books();
    // an echo with a first byte of 'c' is just an echo now: it can never pass for a line
    s.send(Channel::Diag, &kind(DIAG_ECHO, b"c6 up s=1")).unwrap();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Diag, kind(DIAG_ECHO_REPLY, b"c6 up s=1"))]);
}

#[test]
fn a_picked_channel_that_cannot_be_built_still_lets_the_carrier_return_the_credit() {
    let mut s = Sim::up();
    let full = s.host.tx_credit(Channel::Control);
    // the host's ERROR needs no answer: its control credit goes back as a grant, which only a frame can carry
    s.send_ctl(Control::Error { code: 1, channel: 0xFF, detail: 0 });
    assert_eq!(s.host.tx_credit(Channel::Control), full - 1);
    s.eng.force_unbuildable_line(); // diag is picked, and its frame cannot be built
    s.pump();
    assert_eq!(
        s.host.tx_credit(Channel::Control),
        full,
        "the carrier fallback delivered the grant without waiting for a heartbeat"
    );
}

fn join_body(ssid: &[u8]) -> Vec<u8> {
    let mut b = [0u8; lichen_link::wifi::BODY_MAX];
    let c = lichen_link::wifi::Creds::new(ssid, b"passphrase").unwrap();
    let n = lichen_link::wifi::Request::Join(c).encode(&mut b).unwrap();
    b[..n].to_vec()
}

#[test]
fn wifi_requests_reach_the_station_latest_want_first_and_return_their_credit() {
    use lichen_link::wifi::{Creds, Request, W_STATUS_REQ};
    let mut s = Sim::up();
    assert_eq!(s.eng.take_wifi(), None);
    s.send(Channel::Wifi, &[W_STATUS_REQ]).unwrap();
    s.pump();
    s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    s.pump();
    // a second JOIN replaces the first: the station only needs the latest wanted network
    s.send(Channel::Wifi, &join_body(b"b")).unwrap();
    s.pump();
    assert_eq!(s.eng.take_wifi(), Some(Request::Join(Creds::new(b"b", b"passphrase").unwrap())));
    assert_eq!(s.eng.take_wifi(), Some(Request::StatusReq));
    assert_eq!(s.eng.take_wifi(), None);
    assert_eq!((s.eng.stats.wifi_reqs, s.eng.stats.wifi_bad), (3, 0));
    assert_eq!(s.host.tx_credit(Channel::Wifi), 1, "every credit came back");
    s.assert_books();
}

#[test]
fn a_bad_wifi_body_is_counted_and_its_credit_returned() {
    let mut s = Sim::up();
    s.send(Channel::Wifi, &[0x81, 0]).unwrap();
    s.pump();
    s.send(Channel::Wifi, b"\x01\x01a\x03abc").unwrap();
    s.pump();
    assert_eq!(s.eng.take_wifi(), None);
    assert_eq!(s.eng.stats.wifi_bad, 2);
    assert_eq!(s.host.tx_credit(Channel::Wifi), 1);
}

#[test]
fn the_station_status_goes_out_once_and_again_at_every_link_up() {
    use lichen_link::wifi::{StaState, Status};
    let mut s = Sim::up();
    let st = Status { state: StaState::Up, channel: 6, rssi: -50, joins: 1, ..Status::OFF };
    s.eng.set_wifi_status(Status { state: StaState::Joining, ..Status::OFF });
    s.eng.set_wifi_status(st);
    s.pump();
    let mut body = [0u8; lichen_link::wifi::STATUS_LEN];
    st.encode(&mut body).unwrap();
    assert_eq!(s.take(), vec![Got::Data(Channel::Wifi, body.to_vec())], "the newer status replaced the older one");
    s.pump();
    assert_eq!(s.take(), vec![]);
    s.host.link_lost();
    s.hello();
    s.pump();
    assert_eq!(s.take(), vec![Got::Data(Channel::Wifi, body.to_vec())], "a new session hears it again");
}

#[test]
fn a_quiesce_tells_the_station_to_leave_and_is_acked_once_it_is_off() {
    use lichen_link::wifi::{Request, StaState, Status};
    let mut s = Sim::up();
    s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    s.pump();
    s.eng.set_wifi_status(Status { state: StaState::Up, ..Status::OFF });
    s.pump();
    let _ = s.take();
    s.send_ctl(Control::Quiesce { reason: lichen_link::QuiesceReason::Install, token: 3 });
    s.pump();
    assert_eq!(s.eng.take_wifi(), Some(Request::Leave), "the quiesce overrides the join not yet taken");
    assert_eq!(s.take(), vec![], "no ack while the station is up");
    assert_eq!(s.eng.quiesced, None);
    s.eng.set_wifi_status(Status { state: StaState::Off, ..Status::OFF });
    s.pump();
    let got = s.take();
    assert!(got.contains(&Got::Ctl(Control::QuiesceAck { token: 3 })), "{got:?}");
    assert_eq!(s.eng.quiesced, Some(3));
    assert_eq!(s.host.tx_credit(Channel::Control), 4, "the held credit came back with the ack");
}

#[test]
fn a_build_without_the_station_offers_no_wifi_and_acks_a_quiesce_at_once() {
    let mut s = Sim::new(true);
    s.eng = Engine::new(1, [0; 16], 9, TestBl::default());
    s.hello();
    assert_eq!(s.eng.link().caps() & Channel::Wifi.cap(), 0);
    s.send_ctl(Control::Quiesce { reason: lichen_link::QuiesceReason::Reset, token: 5 });
    s.pump();
    assert_eq!(s.take(), vec![Got::Ctl(Control::QuiesceAck { token: 5 })]);
    assert_eq!(s.eng.take_wifi(), None);
}

#[test]
fn a_lost_host_stops_the_station() {
    use lichen_link::wifi::Request;
    let mut s = Sim::up();
    s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    s.pump();
    assert!(matches!(s.eng.take_wifi(), Some(Request::Join(_))));
    s.now += 6000;
    s.pump();
    assert_eq!(s.eng.stats.peer_lost, 1);
    assert_eq!(s.eng.take_wifi(), Some(Request::Leave));
}

#[test]
fn a_second_quiesce_while_one_is_held_returns_the_first_ones_credit() {
    use lichen_link::wifi::{StaState, Status};
    let mut s = Sim::up();
    s.eng.set_wifi_status(Status { state: StaState::Up, ..Status::OFF });
    s.pump();
    let _ = s.take();
    s.send_ctl(Control::Quiesce { reason: lichen_link::QuiesceReason::Install, token: 1 });
    s.pump();
    s.send_ctl(Control::Quiesce { reason: lichen_link::QuiesceReason::Install, token: 2 });
    s.pump();
    assert_eq!(s.host.tx_credit(Channel::Control), 3, "only the newest QUIESCE holds a credit");
    let _ = s.eng.take_wifi();
    s.eng.set_wifi_status(Status { state: StaState::Off, ..Status::OFF });
    s.pump();
    let acks: Vec<_> = s.take().into_iter().filter(|g| matches!(g, Got::Ctl(Control::QuiesceAck { .. }))).collect();
    assert_eq!(acks, vec![Got::Ctl(Control::QuiesceAck { token: 2 })]);
    assert_eq!(s.host.tx_credit(Channel::Control), 4, "every control credit came back");
}

fn eth(n: usize, tag: u8) -> Vec<u8> {
    let mut f: Vec<u8> = (0..n).map(|i| tag.wrapping_add(i as u8)).collect();
    f[12..14].copy_from_slice(&[0x08, 0x00]);
    f
}

#[test]
fn ethernet_frames_from_the_host_wait_in_their_buffers_for_the_radio_and_return_their_credit_when_taken() {
    use crate::engine::NET_Q;
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    let frames: Vec<Vec<u8>> = (0..NET_Q).map(|i| eth(if i == 0 { 1514 } else { 60 + i }, i as u8 + 1)).collect();
    for f in &frames {
        s.send(Channel::Net, f).unwrap();
        s.pump();
    }
    // every credit of the host is out: the next frame waits for the radio
    assert_eq!(s.host.tx_credit(Channel::Net), 0);
    assert!(matches!(s.send(Channel::Net, &eth(60, 99)), Err(SendError::WouldBlock(_))));
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(s.eng.net_front(&s.bufs), Some(&f[..]), "in order, frame {i}");
        s.eng.net_pop();
        s.pump();
        assert_eq!(s.host.tx_credit(Channel::Net), i as u16 + 1, "the taken frame's credit came back");
    }
    assert_eq!((s.eng.net_front(&s.bufs), s.host.tx_credit(Channel::Net)), (None, NET_Q as u16));
    assert_eq!((s.eng.stats.net_rx, s.eng.stats.net_drop_down, s.eng.stats.net_drop_full), (NET_Q as u32, 0, 0));
    assert_eq!(s.eng.stats.net().tx, NET_Q as u32);
    s.assert_books();
}

#[test]
fn a_burst_of_four_frames_from_the_host_is_all_kept() {
    // the defect that raised the queue: three frames in a burst lost the third at depth two
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    for i in 0..4u8 {
        s.send(Channel::Net, &eth(100, i)).unwrap();
        s.pump();
    }
    for i in 0..4u8 {
        assert_eq!(s.eng.net_front(&s.bufs), Some(&eth(100, i)[..]), "frame {i}");
        s.eng.net_pop();
    }
    assert_eq!(s.eng.stats.net().drop_full, 0);
}

#[test]
fn a_frame_while_the_station_is_down_is_dropped_with_one_not_up_per_down_period() {
    let mut s = Sim::up();
    s.send(Channel::Net, &eth(60, 1)).unwrap();
    s.pump();
    s.send(Channel::Net, &eth(60, 2)).unwrap();
    s.pump();
    let got = s.take();
    let signals = got.iter().filter(|g| **g == Got::Data(Channel::Net, vec![1])).count();
    assert_eq!(signals, 1, "{got:?}");
    assert_eq!((s.eng.stats.net_rx, s.eng.stats.net_drop_down, s.eng.stats.net_drop_full), (0, 2, 0));
    assert_eq!(s.eng.stats.net().notup, 1, "one signal for the down period");
    assert_eq!(
        s.host.tx_credit(Channel::Net),
        crate::engine::NET_Q as u16,
        "dropped frames return their credit at once"
    );
    // a new down period signals again
    s.eng.set_net_up(true);
    s.eng.set_net_up(false);
    s.send(Channel::Net, &eth(60, 3)).unwrap();
    s.pump();
    assert_eq!(s.take().iter().filter(|g| **g == Got::Data(Channel::Net, vec![1])).count(), 1);
    assert_eq!(s.eng.stats.net().notup, 2);
    s.assert_books();
}

#[test]
fn frames_from_the_radio_reach_the_host_whole_and_in_order() {
    use crate::engine::NET_Q;
    let mut s = Sim::up();
    assert!(!s.eng.put_net(&eth(60, 1)), "the station is down: nothing queues");
    assert_eq!(s.eng.stats.net().drop_down, 1);
    s.eng.set_net_up(true);
    let mut want = Vec::new();
    for i in 0..NET_Q {
        let f = eth(if i == 0 { 1514 } else { 300 + i }, 7 + i as u8);
        assert!(s.eng.put_net(&f));
        want.push(Got::Data(Channel::Net, f));
    }
    assert!(!s.eng.put_net(&eth(60, 8)), "the queue is full: tail drop");
    assert_eq!((s.eng.stats.net().drop_full, s.eng.stats.net().drop_grp), (1, 0), "unicast is the real loss");
    assert!(!s.eng.put_net(&eth(60, 9)), "a group-addressed frame (I/G bit) is dropped too, counted apart");
    assert_eq!((s.eng.stats.net().drop_full, s.eng.stats.net().drop_grp), (1, 1));
    assert!(!s.eng.put_net(&[0u8; 13]) && !s.eng.put_net(&[0u8; 1515]));
    assert_eq!(s.eng.stats.net_bad, 2, "a bad length from the radio is counted, not silent");
    s.pump();
    let got: Vec<_> = s.take().into_iter().filter(|g| matches!(g, Got::Data(Channel::Net, _))).collect();
    assert_eq!(got, want);
    assert_eq!((s.eng.stats.net_tx, s.eng.stats.net().rx), (NET_Q as u32, NET_Q as u32));
    s.assert_books();
}

#[test]
fn the_radio_asks_for_room_before_it_takes_a_frame_from_the_air() {
    use crate::engine::NET_Q;
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    for i in 0..NET_Q {
        assert!(s.eng.net_room(), "slot {i}");
        assert!(s.eng.put_net(&eth(100, 2 * i as u8)));
    }
    assert!(!s.eng.net_room(), "full: the pump leaves the next frame in the driver");
    s.pump();
    assert!(s.eng.net_room(), "the SDIO thread drained the queue");
    assert_eq!(s.eng.stats.net().drop_full, 0);
}

/// Frames wait for the radio side to take them: what the pump of the C6 kernel does with `n` of them, one after the other.
/// How many it left in the driver.
fn air(s: &mut Sim, n: usize) -> usize {
    let mut left = 0;
    for i in 0..n {
        if s.eng.net_room() {
            s.eng.put_net(&eth(60, i as u8));
        } else {
            left += 1;
        }
    }
    left
}

#[test]
fn a_host_that_stopped_reading_leaves_no_frames_in_the_driver() {
    use crate::engine::{LOSS_MS, NET_STALL_MS};
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    // the P4 was reset: its session still counts, but nobody reads
    s.host_ack_off();
    while s.eng.net_room() {
        s.eng.put_net(&eth(60, 1));
        s.pump();
    }
    s.now += NET_STALL_MS - 1;
    s.pump();
    assert_eq!(air(&mut s, 8), 8, "a host that is only slow loses nothing: the frames wait in the driver");
    s.now += 1;
    s.pump();
    assert_eq!(s.eng.link().state(), State::Up, "long before the host counts as lost");
    assert_eq!(air(&mut s, 40), 0, "the driver keeps none of them");
    let c = s.eng.stats.net();
    assert_eq!(c.drop_full + c.drop_grp, 40, "each one is counted");
    s.now += LOSS_MS;
    s.pump();
    assert_eq!(s.eng.link().state(), State::Down);
    assert_eq!(air(&mut s, 40), 0, "nor when the host is lost");
    assert_eq!(s.eng.stats.net().drop_down, 40);
    s.assert_books();
    // the next session gets the frames of its own time only
    s.ack = true;
    s.host = Link::new(Role::Host, host_cfg());
    s.hello();
    s.take();
    let f = eth(300, 77);
    assert!(s.eng.net_room() && s.eng.put_net(&f));
    s.pump();
    let got: Vec<_> = s.take().into_iter().filter(|g| matches!(g, Got::Data(Channel::Net, _))).collect();
    assert_eq!(got, vec![Got::Data(Channel::Net, f)]);
}

#[test]
fn frames_between_a_resync_and_the_next_hello_are_thrown_away() {
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    s.eng.resync();
    s.armed.clear();
    assert_eq!(air(&mut s, 40), 0);
    assert_eq!(s.eng.stats.net().drop_down, 40);
}

#[test]
fn a_slow_host_that_reads_now_and_then_keeps_its_frames_waiting() {
    use crate::engine::NET_STALL_MS;
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    for _ in 0..4 {
        s.host_ack_off();
        while s.eng.net_room() {
            s.eng.put_net(&eth(60, 2));
            s.pump();
        }
        s.now += NET_STALL_MS - 1;
        s.pump();
        assert!(!s.eng.net_room(), "the time runs from the last frame the host took");
        // the host reads again: its next frame acknowledges what it got and returns the credits
        s.ack = true;
        let mut out = [0u8; 64];
        for ch in Channel::ALL {
            if let Ok(n) = s.host.carrier(ch, &mut out) {
                let f = out[..n].to_vec();
                s.deliver(&f);
            }
        }
        s.pump();
        assert!(s.eng.net_room());
    }
    let c = s.eng.stats.net();
    assert_eq!((c.drop_full, c.drop_grp, c.drop_down), (0, 0, 0));
    s.assert_books();
}

#[test]
fn a_net_body_that_is_not_a_frame_is_refused_and_its_credit_returned() {
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    s.send(Channel::Net, &[2]).unwrap();
    s.pump();
    s.send(Channel::Net, &[1, 0]).unwrap();
    s.pump();
    assert_eq!((s.eng.stats.net_bad, s.eng.net_front(&s.bufs)), (2, None));
    assert_eq!(s.host.tx_credit(Channel::Net), crate::engine::NET_Q as u16);
    s.assert_books();
}

#[test]
fn a_new_session_empties_the_net_queues() {
    let mut s = Sim::up();
    s.eng.set_net_up(true);
    s.send(Channel::Net, &eth(60, 1)).unwrap();
    s.pump();
    s.eng.put_net(&eth(60, 2));
    s.host = Link::new(Role::Host, host_cfg());
    s.hello();
    assert_eq!(s.eng.net_front(&s.bufs), None);
    s.assert_books();
}

fn ap(name: &[u8], rssi: i8) -> lichen_link::wifi::ScanEntry {
    lichen_link::wifi::ScanEntry::new(name, [2, 0, 0, 0, 0, rssi as u8], 6, rssi, lichen_link::wifi::Auth::Wpa2)
        .unwrap()
}

fn scan_pages(s: &mut Sim) -> Vec<lichen_link::wifi::ScanPage> {
    s.take()
        .into_iter()
        .filter_map(|g| match g {
            Got::Data(Channel::Wifi, b) if b.first() == Some(&0x82) => lichen_link::wifi::ScanPage::decode(&b),
            _ => None,
        })
        .collect()
}

#[test]
fn a_scan_request_reaches_the_radio_once_and_its_result_comes_back_in_pages_in_order() {
    use lichen_link::wifi::{ScanStatus, W_SCAN_REQ};
    let mut s = Sim::up();
    assert!(!s.eng.take_scan());
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(s.eng.take_scan() && !s.eng.take_scan(), "once per request");
    let found: Vec<_> = (0..13u8).map(|i| ap(b"n", -30 - i as i8)).collect();
    s.eng.put_scan(&found);
    s.pump();
    let pages = scan_pages(&mut s);
    assert_eq!(
        pages.iter().map(|p| (p.page, p.pages, p.status)).collect::<Vec<_>>(),
        vec![(0, 3, ScanStatus::Done), (1, 3, ScanStatus::Done), (2, 3, ScanStatus::Done)]
    );
    assert_eq!(pages.iter().map(|p| p.entries().count()).sum::<usize>(), 13);
    assert_eq!(pages[0].entries().next().map(|e| e.rssi), Some(-30), "the order the radio gave");
    assert_eq!(s.host.tx_credit(Channel::Wifi), 1, "every credit came back");
    s.assert_books();
}

#[test]
fn an_empty_scan_is_one_empty_page_and_no_more_than_36_networks_are_sent() {
    use lichen_link::wifi::W_SCAN_REQ;
    let mut s = Sim::up();
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(s.eng.take_scan());
    s.eng.put_scan(&[]);
    s.pump();
    let pages = scan_pages(&mut s);
    assert_eq!(pages.len(), 1);
    assert_eq!((pages[0].pages, pages[0].entries().count()), (1, 0));
    // the next one waits for its pause
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(!s.eng.take_scan());
    s.now += SCAN_PAUSE_MS;
    s.pump();
    assert!(s.eng.take_scan());
    s.eng.put_scan(&(0..50u8).map(|i| ap(b"x", -(i as i8))).collect::<Vec<_>>());
    s.pump();
    assert_eq!(scan_pages(&mut s).iter().map(|p| p.entries().count()).sum::<usize>(), 36);
}

#[test]
fn a_scan_during_a_join_is_refused_busy_and_never_reaches_the_radio() {
    use lichen_link::wifi::{ScanStatus, StaState, Status, W_SCAN_REQ};
    let mut s = Sim::up();
    s.eng.set_wifi_status(Status { state: StaState::Joining, ..Status::OFF });
    s.pump();
    s.take();
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(!s.eng.take_scan(), "the radio is busy joining");
    let pages = scan_pages(&mut s);
    assert_eq!(pages.len(), 1);
    assert_eq!((pages[0].status, pages[0].pages), (ScanStatus::Busy, 0));
    // after the join the station reports and a scan goes through
    s.eng.set_wifi_status(Status { state: StaState::Up, ..Status::OFF });
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(s.eng.take_scan());
    s.eng.put_scan_fault();
    s.pump();
    assert_eq!(scan_pages(&mut s)[0].status, ScanStatus::Fault);
    s.assert_books();
}

#[test]
fn a_second_scan_request_gets_the_result_of_the_first_and_a_new_session_forgets_a_scan() {
    use lichen_link::wifi::{ScanStatus, W_SCAN_REQ};
    let mut s = Sim::up();
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    // waiting for its pause or running: no answer of its own, and no scan of its own
    assert!(scan_pages(&mut s).is_empty());
    assert!(s.eng.take_scan());
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(scan_pages(&mut s).is_empty());
    s.eng.put_scan(&[]);
    s.pump();
    assert_eq!(scan_pages(&mut s).iter().map(|p| p.status).collect::<Vec<_>>(), vec![ScanStatus::Done]);
    s.now += SCAN_PAUSE_MS;
    s.pump();
    assert!(!s.eng.take_scan());
    // one asked for and one that runs are both void in the next session
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    s.host = Link::new(Role::Host, host_cfg());
    s.hello();
    assert!(!s.eng.take_scan(), "the old session's scan is void");
    s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    s.pump();
    assert!(s.eng.take_scan());
    s.host = Link::new(Role::Host, host_cfg());
    s.hello();
    assert!(s.eng.leave_waits(), "nobody asks for the radio any more");
    s.eng.put_scan(&[]);
    s.pump();
    assert!(scan_pages(&mut s).is_empty(), "nor for the result");
}
