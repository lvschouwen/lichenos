//! A hostile host against the engine (#638): whatever arrives in `rx_done` and in whatever order, a radio is on only while
//! a host that is alive asks for it.
use super::*;
use lichen_link::wifi::{Request, StaState, Status};

/// The radio thread as the engine sees it: it takes what the host wants and reports where the station stands.
#[derive(Default)]
struct Station {
    on: bool,
    joins: u32,
    leaves: u32,
}

impl Station {
    fn step(&mut self, s: &mut Sim) {
        while let Some(r) = s.eng.take_wifi() {
            let state = match r {
                Request::Join(_) => {
                    self.on = true;
                    self.joins += 1;
                    StaState::Up
                }
                Request::Leave => {
                    self.on = false;
                    self.leaves += 1;
                    StaState::Off
                }
                _ => continue,
            };
            s.eng.set_wifi_status(Status { state, ..Status::OFF });
        }
    }
}

struct Bench {
    s: Sim,
    sta: Station,
}

impl Bench {
    fn joined() -> Bench {
        let mut b = Bench { s: Sim::up(), sta: Station::default() };
        b.join();
        b.run(100, false);
        assert!(b.sta.on);
        b
    }

    fn join(&mut self) {
        self.s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    }

    /// `ms` of time; `beats`: the host sends its heartbeats.
    fn run(&mut self, ms: u32, beats: bool) {
        for _ in 0..ms / 50 {
            self.s.now += 50;
            let mut out = [0u8; 64];
            if beats && let Ok(Some(rx)) = self.s.host.tick(self.s.now, &mut out) {
                self.s.deliver(&out[..rx.reply]);
            }
            self.s.pump();
            self.sta.step(&mut self.s);
        }
    }

    /// The host's counter resync, as the kernel serves it.
    fn resync(&mut self) {
        self.s.eng.resync();
        self.s.armed.clear();
        self.s.host.link_lost();
    }
}

#[test]
fn a_resync_followed_by_silence_ends_the_station() {
    let mut b = Bench::joined();
    b.resync();
    b.run(LOSS_MS - 100, false);
    assert!(b.sta.on, "the host may still come back");
    b.run(200, false);
    assert!(!b.sta.on);
}

#[test]
fn a_host_that_only_resyncs_does_not_keep_the_station() {
    let mut b = Bench::joined();
    for _ in 0..11 {
        b.resync();
        b.run(500, false);
    }
    assert!(!b.sta.on, "the time runs from the session that asked");
}

#[test]
fn a_new_session_that_does_not_ask_does_not_keep_the_station() {
    let mut b = Bench::joined();
    b.s.hello();
    b.run(LOSS_MS + 100, true);
    assert_eq!(b.s.eng.link().state(), State::Up, "the host is alive");
    assert!(!b.sta.on, "but it asked for nothing");
}

#[test]
fn hello_after_hello_does_not_keep_the_station() {
    let mut b = Bench::joined();
    for _ in 0..11 {
        b.s.hello();
        b.run(500, true);
    }
    assert!(!b.sta.on);
}

#[test]
fn a_host_that_reconnects_and_asks_again_keeps_its_connection() {
    let mut b = Bench::joined();
    for _ in 0..5 {
        b.resync();
        b.run(1000, false);
        b.s.hello();
        b.join();
        b.run(LOSS_MS + 1000, true);
    }
    assert!(b.sta.on);
    assert_eq!(b.sta.leaves, 0, "never taken down in between");
}

#[test]
fn a_join_not_yet_taken_does_not_start_the_radio_for_a_session_that_is_over() {
    let mut s = Sim::up();
    s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    s.pump();
    s.eng.resync();
    assert_eq!(s.eng.take_wifi(), None);
}

#[test]
fn a_leave_not_yet_taken_outlives_its_session() {
    let mut b = Bench::joined();
    b.s.send(Channel::Wifi, &[lichen_link::wifi::W_LEAVE]).unwrap();
    b.s.pump();
    b.resync();
    assert_eq!(b.s.eng.take_wifi(), Some(Request::Leave));
}

#[test]
fn a_silent_host_loses_the_station_at_the_silence_limit() {
    let mut b = Bench::joined();
    b.run(LOSS_MS + 100, false);
    assert_eq!(b.s.eng.stats.peer_lost, 1);
    assert!(!b.sta.on);
}

#[test]
fn a_replayed_hello_keeps_nothing_alive() {
    let mut b = Bench::joined();
    let hello = b.s.last_hello.clone();
    for _ in 0..(LOSS_MS + 100) / 500 {
        b.s.deliver(&hello);
        b.run(500, false);
    }
    assert_eq!(b.s.eng.stats.peer_lost, 1, "a replay is no sign of life");
    assert!(!b.sta.on);
    b.s.deliver(&hello);
    b.run(100, false);
    assert_eq!(b.s.eng.link().state(), State::Down, "and starts no session");
}

#[test]
fn a_host_without_heartbeats_gets_no_radio() {
    let mut b = Bench { s: Sim::new(true), sta: Station::default() };
    b.s.eng = Engine::new(1, [0; 16], 9, TestBl::default()).with_station().with_lora();
    let hello = lichen_link::Hello {
        major: 1,
        minor: 0,
        caps: u32::MAX,
        max_frame: 1536,
        window: 4,
        credits: [4; 8],
        nonce: 77,
        build_id: 1,
    };
    b.s.deliver(&control_frame(&Control::Hello(hello)));
    b.s.pump();
    assert_eq!(b.s.eng.link().state(), State::Up);
    assert_eq!(b.s.eng.link().caps(), Channel::Control.cap() | Channel::Diag.cap() | Channel::Backlight.cap());
    let hdr = lichen_link::frame::Header {
        major: 1,
        minor: 0,
        channel: Channel::Wifi,
        session: b.s.eng.link().session(),
        seq: 0,
        ack: 0,
        credit: 0,
    };
    let mut f = [0u8; 256];
    let n = lichen_link::frame::encode(&hdr, &join_body(b"a"), &mut f).unwrap();
    b.s.deliver(&f[..n]);
    b.run(1000, false);
    assert_eq!(b.sta.joins, 0);
}

/// A handshake frame a host could send.
fn control_frame(c: &Control) -> Vec<u8> {
    let mut body = [0u8; 64];
    let n = c.encode(&mut body).unwrap();
    let hdr = lichen_link::frame::Header {
        major: 1,
        minor: 0,
        channel: Channel::Control,
        session: 0,
        seq: 0,
        ack: 0,
        credit: 0,
    };
    let mut out = [0u8; 128];
    let n = lichen_link::frame::encode(&hdr, &body[..n], &mut out).unwrap();
    out[..n].to_vec()
}
