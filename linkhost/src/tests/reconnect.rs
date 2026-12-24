//! What a disturbed link and a restart of either end cost the user's Wi-Fi (#638), in time: the C6 ends the station when
//! nobody asks for it any more, and none of these is that. The kernel's part is `asks`: a JOIN at every link-up.
use super::*;
use lichen_c6_sdio::engine::LOSS_MS;
use lichen_link::wifi::{Creds, Request, StaState, Status};

/// The kernel on one side and the C6's radio thread on the other.
struct Home {
    r: Rig,
    seen: usize,
    on: bool,
    leaves: u32,
    joins: u32,
}

impl Home {
    fn joined() -> Home {
        let mut h = Home { r: Rig::new(), seen: 0, on: false, leaves: 0, joins: 0 };
        h.until("the first join", 500, |h| h.on);
        h.run(100);
        h
    }

    fn step(&mut self) {
        self.r.step();
        let ups = self.r.events.iter().skip(self.seen).filter(|e| matches!(e, HostEvent::Up { .. })).count();
        self.seen = self.r.events.len();
        if ups > 0 {
            let _ = self.r.h.request_wifi(&Request::Join(Creds::new(b"lab", b"passphrase").unwrap()));
        }
        while let Some(w) = self.r.s.eng.take_wifi() {
            let state = match w {
                Request::Join(_) => {
                    self.joins += 1;
                    self.on = true;
                    StaState::Up
                }
                Request::Leave => {
                    self.leaves += 1;
                    self.on = false;
                    StaState::Off
                }
                _ => continue,
            };
            self.r.s.eng.set_wifi_status(Status { state, ..Status::OFF });
        }
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.step();
        }
    }

    /// Steps until `f`; the time it took.
    fn until(&mut self, what: &str, limit_ms: u32, f: impl Fn(&Home) -> bool) -> u32 {
        for t in 0..limit_ms {
            if f(self) {
                return t;
            }
            self.step();
        }
        panic!("timed out waiting for {what}");
    }

    /// Until the host has asked again (the join after `n`).
    fn asked_again(&mut self, n: u32) -> u32 {
        self.until("the next join", 30_000, |h| h.joins > n)
    }
}

#[test]
fn a_bus_error_costs_no_connection() {
    let mut h = Home::joined();
    h.r.s.fail_ops = 1;
    let took = h.asked_again(1);
    // here without the card's own pause (`kernel/src/c6/wire.rs`: 0.7 s, then doubling)
    assert!(took < 100, "{took} ms");
    h.run(2 * LOSS_MS);
    assert_eq!((h.on, h.leaves, h.joins), (true, 0, 2));
}

#[test]
fn a_card_that_answers_again_within_the_limit_costs_no_connection() {
    let mut h = Home::joined();
    // the C6 runs on and hears nothing: 0.7 s and then 1.4 s of the card's pause, with room to spare
    h.r.s.fail_ops = u32::MAX;
    h.run(3000);
    h.r.s.fail_ops = 0;
    h.asked_again(1);
    h.run(2 * LOSS_MS);
    assert_eq!((h.on, h.leaves), (true, 0));
}

#[test]
fn a_host_that_restarts_beside_a_running_c6_costs_no_connection() {
    let mut h = Home::joined();
    h.r.h = Session::new(0x1234_5678);
    let took = h.asked_again(1);
    assert!(took < 100, "{took} ms");
    h.run(2 * LOSS_MS);
    assert_eq!((h.on, h.leaves), (true, 0));
}

#[test]
fn after_a_restart_of_both_ends_the_join_is_there_as_soon_as_the_link() {
    let mut h = Home::joined();
    // the way a P4 restart goes on the badge: it pulses the C6's reset, whose slave answers after `BOOT_WAIT_US`
    h.r.h = Session::new(0x1234_5678);
    h.r.s.reset_c6(700);
    h.on = false;
    let took = h.asked_again(1);
    assert!((700..850).contains(&took), "{took} ms");
    assert!(h.on);
}

/// A frame that crosses the bus and arrives damaged leaves a hole in the sequence, which nothing fills. The host starts
/// over while the C6 still holds the station.
#[test]
fn a_frame_damaged_on_its_way_to_the_c6_costs_two_seconds_and_no_connection() {
    let mut h = Home::joined();
    h.r.s.lose_frames = 1;
    h.r.h.request_wifi(&Request::StatusReq).unwrap();
    h.until("the frame gone", 100, |h| h.r.s.lose_frames == 0);
    let took = h.asked_again(1);
    assert!((STUCK_MS..STUCK_MS + 100).contains(&took), "{took} ms");
    h.run(2 * LOSS_MS);
    assert_eq!((h.on, h.leaves), (true, 0));
}

#[test]
fn a_frame_damaged_on_its_way_to_the_host_costs_no_connection() {
    let mut h = Home::joined();
    h.r.s.lose_reads = 1;
    h.r.h.request_wifi(&Request::StatusReq).unwrap();
    h.r.s.eng.set_wifi_status(Status { state: StaState::Up, ..Status::OFF });
    h.until("the frame gone", 100, |h| h.r.s.lose_reads == 0);
    // the hole shows with the next frame, a heartbeat at the latest
    let took = h.asked_again(1);
    assert!(took < 1100, "{took} ms");
    h.run(2 * LOSS_MS);
    assert_eq!((h.on, h.leaves), (true, 0));
}

#[test]
fn an_idle_link_and_a_busy_one_are_not_taken_for_a_stuck_one() {
    let mut h = Home::joined();
    h.run(3 * STUCK_MS);
    for _ in 0..3 * STUCK_MS / 10 {
        let _ = h.r.h.request_wifi(&Request::StatusReq);
        h.run(10);
    }
    assert_eq!((h.joins, h.r.s.eng.stats.up), (1, 1));
}

/// Core 0 does not look at the link for a while. A frame the C6 built before it saw ours waits on the wire and carries an
/// older ack; the right one is a frame behind it.
#[test]
fn a_host_that_stalls_with_an_older_ack_waiting_does_not_take_the_link_for_stuck() {
    // the host reads every other step: one of the two finds its frame leaving before it reads
    for offset in 0..2 {
        let mut h = Home::joined();
        h.run(offset);
        h.r.s.eng.set_wifi_status(Status { state: StaState::Up, channel: 6, ..Status::OFF });
        h.r.s.service();
        assert!(h.r.s.inflight.is_some());
        h.r.s.frozen = true;
        let sent = h.r.s.host_frames;
        h.r.h.request_wifi(&Request::StatusReq).unwrap();
        h.until("our frame out", 10, |h| h.r.s.host_frames > sent);
        h.r.s.frozen = false;
        for _ in 0..STUCK_MS + 500 {
            h.r.s.now += 1;
            h.r.s.service();
        }
        h.run(2 * LOSS_MS);
        assert_eq!((h.joins, h.leaves, h.r.s.eng.stats.up), (1, 0, 1), "offset {offset}");
    }
}

#[test]
fn a_host_that_goes_away_ends_the_station_and_comes_back_to_it() {
    let mut h = Home::joined();
    h.r.s.fail_ops = u32::MAX;
    let took = h.until("the station off", 30_000, |h| !h.on);
    assert!((LOSS_MS - 1000..=LOSS_MS).contains(&took), "{took} ms after the last bus error");
    h.r.s.fail_ops = 0;
    h.asked_again(1);
    assert!(h.on);
}
