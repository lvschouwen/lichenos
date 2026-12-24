//! A hostile host against the engine (#638): whatever arrives in `rx_done` and in whatever order, a radio is on only while
//! a host that is alive asks for it, and it stays inside the band, the power and the airtime the C6 allows.
use super::*;
use crate::attempt::{JOIN_LIMIT_MS, SCAN_LIMIT_MS, Stop, stop};
use lichen_link::QuiesceReason;
use lichen_link::airtime::frame_airtime_us;
use lichen_link::lora::{Class, Prio, RadioMode, RadioParams, RadioState, Request as Lora};
use lichen_link::wifi::{Request, StaState, Status, W_LEAVE, W_SCAN_REQ};

mod arbitrary;
#[cfg(feature = "ble")]
mod bluetooth;

const NEVER: u32 = u32::MAX;

/// One LoRa frame on air.
struct Shot {
    at_ms: u32,
    us: u32,
    params: RadioParams,
}

fn report(s: &mut Sim, state: StaState) {
    s.eng.set_wifi_status(Status { state, ..Status::OFF });
}

/// A join or a scan that runs.
struct Doing {
    began: u32,
    scan: bool,
    /// The radio was on before it.
    on_before: bool,
}

/// The two radio threads as the engine sees them: they follow what it says and report back.
#[derive(Default)]
struct Radios {
    wifi_on: bool,
    joins: u32,
    leaves: u32,
    /// How long a join or a scan takes from now on (0: done at once; `NEVER`: its event does not come).
    takes_ms: u32,
    doing: Option<Doing>,
    given_up: Vec<Stop>,
    /// When each scan ran.
    scans: Vec<u32>,
    lora_on: bool,
    chip: Option<RadioParams>,
    shots: Vec<Shot>,
    /// The chip does not finish the frame it was given.
    stuck: bool,
    #[cfg(feature = "ble")]
    bt: bluetooth::Thread,
}

impl Radios {
    fn step(&mut self, s: &mut Sim) {
        self.station(s);
        self.lora(s);
        #[cfg(feature = "ble")]
        self.bt.step(s);
    }

    /// The loop of `c6/kernel/src/station.rs`: while a join or a scan runs, the thread takes nothing else.
    fn station(&mut self, s: &mut Sim) {
        if !self.attempt(s) {
            return;
        }
        while let Some(r) = s.eng.take_wifi() {
            match r {
                // a JOIN of the network in use is a no-op
                Request::Join(_) if self.wifi_on => report(s, StaState::Up),
                Request::Join(_) => {
                    self.wifi_on = true;
                    self.joins += 1;
                    report(s, StaState::Joining);
                    self.doing = Some(Doing { began: s.now, scan: false, on_before: false });
                }
                Request::Leave => {
                    self.wifi_on = false;
                    self.leaves += 1;
                    report(s, StaState::Off);
                }
                _ => {}
            }
            if !self.attempt(s) {
                return;
            }
        }
        if s.eng.take_scan() {
            self.scans.push(s.now);
            self.doing = Some(Doing { began: s.now, scan: true, on_before: self.wifi_on });
            self.wifi_on = true;
            self.attempt(s);
        }
    }

    /// One look at what runs; true when nothing does (any more).
    fn attempt(&mut self, s: &mut Sim) -> bool {
        let Some(d) = &self.doing else { return true };
        if s.now - d.began >= self.takes_ms {
            if d.scan {
                self.wifi_on = d.on_before;
                s.eng.put_scan(&[]);
            } else {
                report(s, StaState::Up);
            }
        } else {
            let limit = if d.scan { SCAN_LIMIT_MS } else { JOIN_LIMIT_MS };
            let Some(why) = stop(d.began, s.now, limit, s.eng.leave_waits()) else { return false };
            self.given_up.push(why);
            self.wifi_on = false;
            if !d.scan || d.on_before {
                report(s, StaState::Off);
            }
            if d.scan {
                s.eng.put_scan_fault();
            }
        }
        self.doing = None;
        true
    }

    /// `sx1262::Service::step`, without a chip.
    fn lora(&mut self, s: &mut Sim) {
        let l = &mut s.eng.lora;
        if l.mode() == RadioMode::Off {
            if self.lora_on {
                l.job_lost();
                l.set_state(RadioState::Off);
            }
            self.lora_on = false;
            return;
        }
        if !self.lora_on {
            self.lora_on = true;
            self.chip = Some(l.params());
            l.params_applied(l.params());
            l.set_state(RadioState::Ready);
        }
        if let Some(p) = l.params_change() {
            self.chip = Some(p);
            l.params_applied(p);
        }
        if self.stuck {
            let _ = l.next_job();
            return;
        }
        while let Some(j) = l.next_job() {
            let params = self.chip.unwrap();
            self.shots.push(Shot { at_ms: s.now, us: frame_airtime_us(j.frame().len(), &params.airtime()), params });
            l.job_done(true);
        }
    }
}

struct Bench {
    s: Sim,
    r: Radios,
}

impl Bench {
    /// A device with both radios, no host yet.
    fn new() -> Bench {
        let mut s = Sim::new(true);
        s.eng = Engine::new(1, [0; 16], 9, TestBl::default()).with_station().with_lora();
        Bench { s, r: Radios::default() }
    }

    fn up() -> Bench {
        let mut b = Bench::new();
        b.s.hello();
        b
    }

    fn joined() -> Bench {
        let mut b = Bench::up();
        b.join();
        b.run(100, false);
        assert!(b.r.wifi_on);
        b
    }

    fn join(&mut self) {
        self.s.send(Channel::Wifi, &join_body(b"a")).unwrap();
    }

    /// A LoRa body, if the host has the credit for it.
    fn lora(&mut self, r: &Lora<'_>) -> bool {
        let mut b = [0u8; lichen_link::lora::BODY_MAX];
        let n = r.encode(&mut b).unwrap();
        let sent = self.s.send(Channel::Lora, &b[..n]).is_ok();
        self.s.pump();
        sent
    }

    fn quiesce(&mut self, token: u32) {
        self.s.send_ctl(Control::Quiesce { reason: QuiesceReason::Reset, token });
        self.s.pump();
    }

    fn acked(&mut self, token: u32) -> bool {
        self.s.take().contains(&Got::Ctl(Control::QuiesceAck { token }))
    }

    /// `ms` of time in passes of `step`; `beats`: the host sends its heartbeats.
    fn run_by(&mut self, ms: u32, step: u32, beats: bool) {
        for _ in 0..ms / step {
            self.s.now += step;
            let mut out = [0u8; 64];
            if beats && let Ok(Some(rx)) = self.s.host.tick(self.s.now, &mut out) {
                self.s.deliver(&out[..rx.reply]);
            }
            self.s.pump();
            self.r.step(&mut self.s);
        }
    }

    fn run(&mut self, ms: u32, beats: bool) {
        self.run_by(ms, 50, beats);
    }

    /// The host's counter resync, as the kernel serves it.
    fn resync(&mut self) {
        self.s.eng.resync();
        self.s.armed.clear();
        self.s.host.link_lost();
    }
}

#[test]
fn scans_leave_the_radio_its_pauses_whatever_the_host_asks_and_across_sessions() {
    let mut b = Bench::up();
    for i in 0..1200 {
        // refused without a credit, or answered Busy: what counts is when the radio scans
        let _ = b.s.send(Channel::Wifi, &[W_SCAN_REQ]);
        b.run(50, true);
        if i % 100 == 99 {
            b.resync();
            b.s.hello();
        }
    }
    assert!(b.r.scans.windows(2).all(|w| w[1] - w[0] >= SCAN_PAUSE_MS), "{:?}", b.r.scans);
    assert!(b.r.scans.len() > 10, "and it does scan: {:?}", b.r.scans);
}

// ---- the host is gone, or another one is there ----

#[test]
fn a_resync_followed_by_silence_ends_the_station() {
    let mut b = Bench::joined();
    b.resync();
    b.run(LOSS_MS - 100, false);
    assert!(b.r.wifi_on, "the host may still come back");
    b.run(200, false);
    assert!(!b.r.wifi_on);
}

#[test]
fn a_host_that_only_resyncs_does_not_keep_the_station() {
    let mut b = Bench::joined();
    for _ in 0..11 {
        b.resync();
        b.run(500, false);
    }
    assert!(!b.r.wifi_on, "the time runs from the session that asked");
}

#[test]
fn a_new_session_that_does_not_ask_does_not_keep_the_station() {
    let mut b = Bench::joined();
    b.s.hello();
    b.run(LOSS_MS + 100, true);
    assert_eq!(b.s.eng.link().state(), State::Up, "the host is alive");
    assert!(!b.r.wifi_on, "but it asked for nothing");
}

#[test]
fn hello_after_hello_does_not_keep_the_station() {
    let mut b = Bench::joined();
    for _ in 0..11 {
        b.s.hello();
        b.run(500, true);
    }
    assert!(!b.r.wifi_on);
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
    assert!(b.r.wifi_on);
    assert_eq!(b.r.leaves, 0, "never taken down in between");
}

#[test]
fn a_join_not_yet_taken_does_not_start_the_radio_for_a_session_that_is_over() {
    let mut b = Bench::up();
    b.join();
    b.s.pump();
    b.resync();
    assert_eq!(b.s.eng.take_wifi(), None);
}

#[test]
fn a_leave_not_yet_taken_outlives_its_session() {
    let mut b = Bench::joined();
    b.s.send(Channel::Wifi, &[W_LEAVE]).unwrap();
    b.s.pump();
    b.resync();
    assert_eq!(b.s.eng.take_wifi(), Some(Request::Leave));
}

#[test]
fn a_silent_host_loses_both_radios_at_the_silence_limit() {
    let mut b = Bench::joined();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run(LOSS_MS - 1000, false);
    assert!(b.r.wifi_on && b.r.lora_on);
    b.run(1100, false);
    assert_eq!(b.s.eng.stats.peer_lost, 1);
    assert!(!b.r.wifi_on && !b.r.lora_on);
}

#[test]
fn a_join_that_never_ends_does_not_outlive_its_host() {
    let mut b = Bench::up();
    b.r.takes_ms = NEVER;
    b.join();
    b.run(100, false);
    assert!(b.r.wifi_on);
    b.run(LOSS_MS, false);
    assert!(!b.r.wifi_on);
    assert_eq!(b.r.given_up, [Stop::Unwanted]);
    // the same after a resync, where the station has its 5 s
    let mut b = Bench::up();
    b.r.takes_ms = NEVER;
    b.join();
    b.run(100, true);
    b.resync();
    b.run(LOSS_MS + 100, false);
    assert!(!b.r.wifi_on);
}

#[test]
fn a_scan_ends_with_the_session_that_asked_for_it() {
    for end in [Bench::resync as fn(&mut Bench), |b| b.s.hello()] {
        let mut b = Bench::up();
        b.r.takes_ms = NEVER;
        b.s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
        b.run(100, true);
        assert!(b.r.wifi_on);
        end(&mut b);
        b.run(50, false);
        assert!(!b.r.wifi_on);
    }
}

#[test]
fn a_scan_beside_an_association_does_not_cost_a_reconnecting_host_the_connection() {
    let mut b = Bench::joined();
    b.r.takes_ms = 3000;
    b.s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    b.run(100, true);
    b.resync();
    b.s.hello();
    b.join();
    b.run(2 * LOSS_MS, true);
    assert!(b.r.wifi_on && b.r.given_up.is_empty() && b.r.leaves == 0);
}

#[test]
fn a_quiesce_during_a_join_or_a_scan_is_answered_at_once() {
    for body in [join_body(b"a"), vec![W_SCAN_REQ]] {
        let mut b = Bench::up();
        b.r.takes_ms = NEVER;
        b.s.send(Channel::Wifi, &body).unwrap();
        b.run(100, true);
        assert!(b.r.wifi_on);
        b.quiesce(7);
        assert!(!b.acked(7));
        b.run(100, true);
        assert!(b.acked(7) && !b.r.wifi_on);
    }
}

#[test]
fn a_join_or_a_scan_whose_end_never_comes_is_given_up_at_its_limit() {
    for (body, limit) in [(join_body(b"a"), JOIN_LIMIT_MS), (vec![W_SCAN_REQ], SCAN_LIMIT_MS)] {
        let mut b = Bench::up();
        b.r.takes_ms = NEVER;
        b.s.send(Channel::Wifi, &body).unwrap();
        b.run(limit - 100, true);
        assert!(b.r.wifi_on);
        b.run(200, true);
        assert!(!b.r.wifi_on);
        assert_eq!(b.r.given_up, [Stop::TimeUp]);
    }
}

#[test]
fn lora_goes_off_with_its_session_at_once() {
    for end in [Bench::resync as fn(&mut Bench), |b| b.s.hello()] {
        let mut b = Bench::up();
        b.lora(&Lora::Radio { mode: RadioMode::Rx });
        b.run(100, true);
        assert!(b.r.lora_on);
        end(&mut b);
        b.run(50, false);
        assert!(!b.r.lora_on);
    }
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
    assert!(!b.r.wifi_on);
    b.s.deliver(&hello);
    b.run(100, false);
    assert_eq!(b.s.eng.link().state(), State::Down, "and starts no session");
}

#[test]
fn a_host_without_heartbeats_gets_no_radio() {
    let mut b = Bench::new();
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
    let mut body = [0u8; 64];
    let n = Control::Hello(hello).encode(&mut body).unwrap();
    b.s.deliver(&frame(Channel::Control, 0, 0, &body[..n]));
    b.s.pump();
    assert_eq!(b.s.eng.link().state(), State::Up);
    assert_eq!(b.s.eng.link().caps(), Channel::Control.cap() | Channel::Diag.cap() | Channel::Backlight.cap());
    let session = b.s.eng.link().session();
    b.s.deliver(&frame(Channel::Wifi, session, 0, &join_body(b"a")));
    b.s.deliver(&frame(Channel::Lora, session, 0, &[lichen_link::lora::L_RADIO, 1]));
    b.run(1000, false);
    assert_eq!((b.r.joins, b.r.lora_on), (0, false));
}

/// A frame as a host could build it, right or wrong.
fn frame(channel: Channel, session: u16, seq: u32, payload: &[u8]) -> Vec<u8> {
    let hdr = lichen_link::Header { major: 1, minor: 0, channel, session, seq, ack: 0, credit: 0 };
    let mut out = vec![0u8; 1536];
    let n = lichen_link::encode(&hdr, payload, &mut out).unwrap();
    out.truncate(n);
    out
}

// ---- what the C6 allows while the host is there: band, power, airtime ----

const TX: Lora<'static> = Lora::Tx { seq: 1, class: Class::Mesh, prio: Prio::Message, frame: &[7; 200] };

/// Every frame on air, checked against the band plan and against what the uptime has earned.
fn assert_lawful(r: &Radios) {
    let mut total = 0u64;
    for s in &r.shots {
        // the limits in figures, not by the rule under test
        let p = s.params;
        let (centre, half) = (u64::from(p.freq_khz) * 1000, u64::from(p.bw_hz) / 2);
        assert!(centre - half >= 869_400_000 && centre + half <= 869_650_000 && p.tx_dbm <= 22, "{p:?}");
        total += u64::from(s.us);
        // a boot starts with nothing and earns 0.6 s of air per minute
        assert!(total <= u64::from(s.at_ms / 60_000) * 600_000, "{total} us at {} ms", s.at_ms);
    }
}

#[test]
fn no_frame_leaves_outside_the_band_or_above_the_power() {
    let mut b = Bench::up();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run_by(300_000, 1000, true);
    let d = RadioParams::DEFAULT;
    for p in [
        RadioParams { freq_khz: 868_000, ..d },
        RadioParams { freq_khz: 869_640, ..d },
        RadioParams { freq_khz: 0, ..d },
        RadioParams { freq_khz: u32::MAX, ..d },
        RadioParams { bw_hz: 500_000, ..d },
        RadioParams { bw_hz: 0, ..d },
        RadioParams { sf: 5, ..d },
        RadioParams { cr: 255, ..d },
        RadioParams { tx_dbm: 23, ..d },
        RadioParams { tx_dbm: i8::MAX, ..d },
        RadioParams { tx_dbm: i8::MIN, ..d },
    ] {
        b.lora(&Lora::Params(p));
        b.run(100, true);
        assert_eq!(b.r.chip, Some(d), "{p:?}");
        b.lora(&Lora::Tx { seq: 1, class: Class::Mesh, prio: Prio::Message, frame: &[1] });
        b.run(100, true);
    }
    assert_eq!(b.r.shots.len(), 11);
    assert_lawful(&b.r);
}

#[test]
fn a_flood_gets_the_airtime_its_uptime_earned_whatever_else_the_host_does() {
    let mut b = Bench::up();
    let slow = RadioParams { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 22 };
    for minute in 0..30u32 {
        // a new session, a new preset, a resync: none of them buys anything
        match minute % 4 {
            0 => b.s.hello(),
            1 => {
                b.resync();
                b.s.hello();
            }
            2 => assert!(b.lora(&Lora::Params(slow))),
            _ => assert!(b.lora(&Lora::Params(RadioParams::DEFAULT))),
        }
        b.lora(&Lora::Radio { mode: RadioMode::Rx });
        for _ in 0..60 {
            b.lora(&TX);
            b.run_by(1000, 1000, true);
        }
    }
    assert!(b.r.shots.len() > 15, "{}", b.r.shots.len());
    assert_lawful(&b.r);
}

#[test]
fn no_hour_holds_more_than_the_share_however_the_host_times_its_frames() {
    let mut b = Bench::up();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    // the whole share is there; use it at the end of a minute, then take whatever comes back the moment it does
    b.run_by(65 * 60_000 + 10_000, 1000, true);
    for _ in 0..3 * 3600 {
        b.lora(&TX);
        b.run_by(1000, 1000, true);
    }
    let shots = &b.r.shots;
    let in_hour = |t: u32| -> u64 {
        shots.iter().filter(|s| s.at_ms <= t && t - s.at_ms < 3_600_000).map(|s| u64::from(s.us)).sum()
    };
    let most = shots.iter().map(|s| in_hour(s.at_ms)).max().unwrap();
    assert!(most <= 36_000_000, "{most} us in one hour");
    assert!(most > 35_000_000, "and the share is really there: {most} us");
}

#[test]
fn bulk_is_refused() {
    let mut b = Bench::up();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run_by(300_000, 1000, true);
    b.lora(&Lora::Tx { seq: 1, class: Class::Bulk, prio: Prio::Message, frame: &[1] });
    b.run(100, true);
    assert!(b.r.shots.is_empty());
}

// ---- radios off: QUIESCE ----

#[test]
fn a_quiesce_is_acked_only_when_both_radios_have_stopped() {
    let mut b = Bench::joined();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run(100, true);
    assert!(b.r.wifi_on && b.r.lora_on);
    b.quiesce(7);
    assert!(!b.acked(7));
    b.r.station(&mut b.s);
    b.s.pump();
    assert!(!b.r.wifi_on);
    assert!(!b.acked(7), "LoRa still listens");
    b.r.lora(&mut b.s);
    b.s.pump();
    assert!(!b.r.lora_on);
    assert!(b.acked(7));
}

#[test]
fn a_quiesce_waits_for_the_frame_on_air() {
    let mut b = Bench::up();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run_by(120_000, 1000, true);
    b.r.stuck = true;
    b.lora(&Lora::Tx { seq: 1, class: Class::Mesh, prio: Prio::Message, frame: &[1; 20] });
    b.r.step(&mut b.s);
    b.quiesce(7);
    b.r.station(&mut b.s);
    b.s.pump();
    assert!(!b.acked(7));
    b.r.step(&mut b.s);
    b.s.pump();
    assert!(b.acked(7));
}

#[test]
fn a_quiesce_waits_for_a_scan_that_runs_and_cancels_one_that_does_not() {
    let mut b = Bench::up();
    b.run(100, true);
    // the radio thread is in a scan: it has taken it and does not come back for the LEAVE until it is done
    b.s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    b.s.pump();
    assert!(b.s.eng.take_scan());
    b.quiesce(1);
    assert!(!b.acked(1), "the station reports off, but the radio sends probes");
    b.s.eng.put_scan(&[]);
    b.r.step(&mut b.s);
    b.s.pump();
    assert!(b.acked(1));
    // asked and not started
    b.s.send(Channel::Wifi, &[W_SCAN_REQ]).unwrap();
    b.quiesce(2);
    assert!(!b.s.eng.take_scan());
    b.r.step(&mut b.s);
    b.s.pump();
    assert!(b.acked(2));
}

#[test]
fn after_a_quiesce_nothing_is_sent() {
    let mut b = Bench::joined();
    b.lora(&Lora::Radio { mode: RadioMode::Rx });
    b.run_by(120_000, 1000, true);
    b.quiesce(7);
    b.run(100, true);
    for seq in 0..5 {
        b.lora(&Lora::Tx { seq, class: Class::Mesh, prio: Prio::Message, frame: &[1; 20] });
        b.run(1000, true);
    }
    assert!(!b.r.wifi_on && !b.r.lora_on);
    assert!(b.r.shots.is_empty());
}
