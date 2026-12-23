//! The time sync against the scripted far end: an NTP server on UDP 123 that can answer well or hostilely.
use super::*;
use crate::sntp::schedule::Outcome;
use crate::sntp::Wall;

/// 2026-12-11 12:00:00 UTC.
const UTC0: u64 = 1_797_000_000_000_000;
const UNKNOWN: Wall = Wall { known: false, utc_us: 0, uncertainty_us: u64::MAX };

fn script(mode: NtpMode) -> Option<NtpScript> {
    Some(NtpScript { mode, utc_at_zero_us: UTC0 })
}

fn ntp_lab(mode: NtpMode, offered: &[Ipv4Addr]) -> Lab {
    let ntp: std::vec::Vec<u8> = offered.iter().flat_map(|a| a.octets()).collect();
    let pc = PeerCfg { v6: false, dns: names(), ntp, ntp_server: script(mode), ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    TimeSync::register(&mut l.net).unwrap();
    l.online();
    l
}

/// Runs the machine for up to `ms`, returning every event it raised. `wall` is the clock the sync reads; `nonce` the random value.
fn drive(l: &mut Lab, ts: &mut TimeSync, ms: u64, nonce: Option<u64>, wall: Wall) -> std::vec::Vec<SyncEvent> {
    let mut ev = std::vec::Vec::new();
    for _ in 0..ms / 5 {
        l.run(5);
        let now = l.now;
        if let Some(e) = ts.poll(&mut l.net, now, &mut || nonce, &mut || Some(wall)) {
            ev.push(e);
            // the process answers a Set at once, as a successful TIME_SET
        }
    }
    ev
}

fn first_try(l: &mut Lab) {
    // the first try waits FIRST_US after boot; the lab is already past it only if it ran that long
    let wait = 5_500u64.saturating_sub(l.now);
    l.run(wait);
}

const NONCE: Option<u64> = Some(0xA1B2_C3D4_E5F6_0718);

#[test]
fn a_dhcp_offered_server_sets_an_unknown_clock() {
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let ev = drive(&mut l, &mut ts, 6_000, NONCE, UNKNOWN);
    let Some(SyncEvent::Set { utc_us, uncertainty_us }) = ev.first().copied() else { panic!("{ev:?}") };
    // the reply came after the 5 s wait and before the run ended; the server's clock runs with the lab's
    assert!((UTC0 + 5_000_000..=UTC0 + l.now * 1000).contains(&utc_us), "{utc_us}");
    assert!(uncertainty_us < 2_000_000);
    assert_eq!(l.peer.ntp_seen, 1, "one request, no retry storm");
    ts.applied(l.now);
    assert_eq!(ts.last().0, Outcome::Set);
}

#[test]
fn a_clock_that_already_agrees_is_kept_and_asked_again_in_an_hour() {
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let w = Wall { known: true, utc_us: UTC0 + l.now * 1000 + 6_000_000, uncertainty_us: 200_000 };
    // the wall the sync reads is what TIME_GET says at that moment: close enough to the server's
    let w = Wall { utc_us: w.utc_us - 6_000_000, ..w };
    let ev = drive(&mut l, &mut ts, 5_000, NONCE, w);
    assert_eq!(ev, [SyncEvent::Done(Outcome::Kept)]);
    let seen = l.peer.ntp_seen;
    drive(&mut l, &mut ts, 60_000, NONCE, w);
    assert_eq!(l.peer.ntp_seen, seen, "nothing more for an hour");
}

#[test]
fn hostile_answers_never_set_the_clock() {
    for (mode, outcome) in [
        (NtpMode::ZeroTime, Outcome::Failed),
        (NtpMode::Kod, Outcome::Kod),
        (NtpMode::WrongOrigin, Outcome::Failed),
        (NtpMode::Stratum16, Outcome::Failed),
        (NtpMode::Silent, Outcome::Failed),
    ] {
        let mut l = ntp_lab(mode, &[REMOTE4]);
        let mut ts = TimeSync::new();
        first_try(&mut l);
        let ev = drive(&mut l, &mut ts, 20_000, NONCE, UNKNOWN);
        assert!(!ev.iter().any(|e| matches!(e, SyncEvent::Set { .. })), "{mode:?}: {ev:?}");
        assert!(ev.contains(&SyncEvent::Done(outcome)), "{mode:?}: {ev:?}");
    }
}

#[test]
fn an_answer_from_a_source_that_was_not_asked_is_ignored() {
    let mut l = ntp_lab(NtpMode::Decoy, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let ev = drive(&mut l, &mut ts, 6_000, NONCE, UNKNOWN);
    assert!(matches!(ev.first(), Some(SyncEvent::Set { .. })), "{ev:?}: the real answer after the decoy's");
}

#[test]
fn a_far_sample_needs_a_second_server_that_agrees() {
    // the clock thinks it is three days earlier: a step too big for one server's word
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4, ROUTER4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let behind =
        |l: &Lab| Wall { known: true, utc_us: UTC0 + l.now * 1000 - 3 * 86_400_000_000, uncertainty_us: 100_000 };
    let w = behind(&l);
    let ev = drive(&mut l, &mut ts, 4_000, NONCE, w);
    assert_eq!(ev, [SyncEvent::Done(Outcome::Kept)], "the first far sample only waits for a second opinion");
    let w = behind(&l);
    let ev = drive(&mut l, &mut ts, 14_000, NONCE, w);
    assert!(matches!(ev.first(), Some(SyncEvent::Set { .. })), "{ev:?}: the second server agrees");
    assert_eq!(l.peer.ntp_seen, 2);
}

/// #965: one offered server, a clock three days behind it, and what else can be asked.
fn one_server_far_off(fallback: Option<Ipv4Addr>) -> (std::vec::Vec<SyncEvent>, u32) {
    let pc = PeerCfg {
        v6: false,
        dns: std::vec![("2.pool.ntp.org", fallback, None)],
        ntp: REMOTE4.octets().to_vec(),
        ntp_server: script(NtpMode::Good),
        ..PeerCfg::default()
    };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    TimeSync::register(&mut l.net).unwrap();
    l.online();
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let mut all = std::vec::Vec::new();
    for _ in 0..120 {
        let w = Wall { known: true, utc_us: UTC0 + l.now * 1000 - 3 * 86_400_000_000, uncertainty_us: 100_000 };
        all.extend(drive(&mut l, &mut ts, 1_000, NONCE, w));
        if matches!(all.last(), Some(SyncEvent::Set { .. })) {
            break;
        }
    }
    (all, l.peer.ntp_seen)
}

#[test]
fn one_server_cannot_give_the_second_opinion_on_its_own_far_sample() {
    for fallback in [None, Some(REMOTE4)] {
        let (ev, seen) = one_server_far_off(fallback);
        assert!(!ev.iter().any(|e| matches!(e, SyncEvent::Set { .. })), "{fallback:?}: {ev:?}");
        assert!(ev.contains(&SyncEvent::Done(Outcome::Failed)), "{ev:?}");
        assert!((2..=12).contains(&seen), "it backs off: {seen}");
    }
}

#[test]
fn with_one_server_offered_the_public_name_gives_the_second_opinion() {
    let (ev, seen) = one_server_far_off(Some(ROUTER4));
    assert_eq!(ev.first(), Some(&SyncEvent::Done(Outcome::Kept)));
    assert!(matches!(ev.last(), Some(SyncEvent::Set { .. })), "{ev:?}");
    assert_eq!(seen, 3, "the offered one twice, then the other");
}

/// #965: the offered server and the public one disagree, and both are far from a clock that is set.
fn disagreeing_lab() -> Lab {
    let pc = PeerCfg {
        v6: false,
        dns: std::vec![("2.pool.ntp.org", Some(ROUTER4), None)],
        ntp: REMOTE4.octets().to_vec(),
        ntp_server: script(NtpMode::Good),
        ntp_other: Some((ROUTER4, UTC0 + 10 * 86_400_000_000)),
        lease_secs: 86_400,
        ..PeerCfg::default()
    };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    TimeSync::register(&mut l.net).unwrap();
    l.online();
    l
}

/// Runs the sync for `secs` with a clock that stays three days behind.
fn run_behind(l: &mut Lab, ts: &mut TimeSync, secs: u64) {
    for _ in 0..secs {
        let w = Wall { known: true, utc_us: UTC0 + l.now * 1000 - 3 * 86_400_000_000, uncertainty_us: 100_000 };
        let ev = drive(l, ts, 1_000, NONCE, w);
        assert!(!ev.iter().any(|e| matches!(e, SyncEvent::Set { .. })), "{ev:?}");
    }
}

#[test]
fn servers_that_disagree_are_asked_less_and_less_often() {
    let mut l = disagreeing_lab();
    let mut ts = TimeSync::new();
    first_try(&mut l);
    run_behind(&mut l, &mut ts, 3_600);
    let (all, public) = (l.peer.ntp_seen, l.peer.ntp_other_seen);
    assert!(public >= 2, "the public name is still asked: {public}");
    assert!(all <= 40 && public <= 15, "requests in an hour: {all}, {public} of them public");
    run_behind(&mut l, &mut ts, 3_600);
    let second = l.peer.ntp_seen - all;
    assert!(second <= 8, "the pause reaches about an hour: {second}");
}

#[test]
fn a_new_network_is_asked_soon_after_a_long_pause() {
    let mut l = disagreeing_lab();
    let mut ts = TimeSync::new();
    first_try(&mut l);
    run_behind(&mut l, &mut ts, 3_600);
    l.wire.borrow_mut().up = false;
    run_behind(&mut l, &mut ts, 2);
    l.wire.borrow_mut().up = true;
    l.online();
    let seen = l.peer.ntp_seen;
    run_behind(&mut l, &mut ts, 30);
    assert!(l.peer.ntp_seen >= seen + 2, "both asked again: {}", l.peer.ntp_seen - seen);
}

/// Drops the link for 5 s of every 25 while `run` goes on a second at a time, for an hour.
fn flap_for_an_hour(l: &mut Lab, ts: &mut TimeSync, run: fn(&mut Lab, &mut TimeSync, u64)) {
    for sec in 0..3_600u64 {
        l.wire.borrow_mut().up = sec % 25 < 20;
        run(l, ts, 1);
    }
}

/// #965: a link that keeps coming back shortens the pause only now and then.
#[test]
fn a_flapping_link_does_not_keep_the_pause_short() {
    let mut l = disagreeing_lab();
    let mut ts = TimeSync::new();
    first_try(&mut l);
    flap_for_an_hour(&mut l, &mut ts, run_behind);
    let (all, public) = (l.peer.ntp_seen, l.peer.ntp_other_seen);
    assert!(all <= 100 && public <= 35, "disagreeing, requests in an hour: {all}, {public} of them public");

    let mut l = ntp_lab(NtpMode::Silent, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    flap_for_an_hour(&mut l, &mut ts, |l, ts, secs| {
        drive(l, ts, secs * 1_000, NONCE, UNKNOWN);
    });
    assert!(l.peer.ntp_requests <= 60, "silent, requests in an hour: {}", l.peer.ntp_requests);
}

/// #965: no internet yet and no clock: the pause stays a quarter of an hour, so the time arrives soon after it can.
#[test]
fn an_unknown_clock_that_fails_is_asked_every_quarter_of_an_hour() {
    for (wall, expect) in [(UNKNOWN, 7..=20), (Wall { known: true, utc_us: UTC0, uncertainty_us: 1 }, 0..=3)] {
        let mut l = ntp_lab(NtpMode::Silent, &[REMOTE4]);
        let mut ts = TimeSync::new();
        first_try(&mut l);
        drive(&mut l, &mut ts, 3 * 3_600_000, NONCE, wall);
        let before = l.peer.ntp_requests;
        drive(&mut l, &mut ts, 2 * 3_600_000, NONCE, wall);
        let n = l.peer.ntp_requests - before;
        assert!(expect.contains(&n), "{}: {n} requests in two hours", wall.known);
    }
}

#[test]
fn a_clock_that_never_takes_the_time_is_asked_less_and_less_often() {
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    for _ in 0..600 {
        if drive(&mut l, &mut ts, 1_000, NONCE, UNKNOWN).iter().any(|e| matches!(e, SyncEvent::Set { .. })) {
            let now = l.now;
            ts.failed_to_set(now);
        }
    }
    assert!(l.peer.ntp_seen <= 8, "requests in ten minutes: {}", l.peer.ntp_seen);
}

#[test]
fn with_nothing_offered_the_fallback_name_is_resolved_and_asked() {
    let pc = PeerCfg {
        v6: false,
        dns: std::vec![("2.pool.ntp.org", Some(REMOTE4), None)],
        ntp_server: script(NtpMode::Good),
        ..PeerCfg::default()
    };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    TimeSync::register(&mut l.net).unwrap();
    l.online();
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let ev = drive(&mut l, &mut ts, 8_000, NONCE, UNKNOWN);
    assert!(matches!(ev.first(), Some(SyncEvent::Set { .. })), "{ev:?}");
}

#[test]
fn no_address_is_no_network_and_nothing_is_sent() {
    let pc = PeerCfg { dhcp: false, ntp_server: script(NtpMode::Good), ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    TimeSync::register(&mut l.net).unwrap();
    l.run(5_500);
    let mut ts = TimeSync::new();
    let ev = drive(&mut l, &mut ts, 1_000, NONCE, UNKNOWN);
    assert_eq!(ev, [SyncEvent::Done(Outcome::NoNetwork)]);
    assert_eq!(l.peer.ntp_seen, 0);
}

#[test]
fn without_a_random_nonce_nothing_goes_on_the_air() {
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let ev = drive(&mut l, &mut ts, 6_000, None, UNKNOWN);
    assert_eq!(ev, [SyncEvent::Done(Outcome::Failed)]);
    assert_eq!(l.peer.ntp_seen, 0);
}

#[test]
fn a_clock_the_process_could_not_set_is_a_failure_that_backs_off() {
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut ts = TimeSync::new();
    first_try(&mut l);
    let ev = drive(&mut l, &mut ts, 6_000, NONCE, UNKNOWN);
    assert!(matches!(ev.first(), Some(SyncEvent::Set { .. })));
    let now = l.now;
    assert_eq!(ts.failed_to_set(now), SyncEvent::Done(Outcome::Failed));
    assert_eq!(ts.last().0, Outcome::Failed);
    // not again before the back-off
    let seen = l.peer.ntp_seen;
    drive(&mut l, &mut ts, 5_000, NONCE, UNKNOWN);
    assert_eq!(l.peer.ntp_seen, seen);
}

#[test]
fn the_sync_owner_slot_is_never_a_clients() {
    use lichen_abi::svc::net::{Family as WF, Request as R, SockKind};
    let mut l = ntp_lab(NtpMode::Good, &[REMOTE4]);
    let mut server = Server::new(Quota { sockets: 1, bytes: 4096, dns: 1 });
    let mut b = [0u8; lichen_abi::msg::MSG_MAX];
    let n = lichen_abi::msg::encode(&R::Open { kind: SockKind::Udp, family: WF::Any }, 1, &mut b).unwrap();
    let req = b[..n].to_vec();
    let caps = lichen_abi::manifest::cap::NET;
    let mut out = [0u8; lichen_abi::msg::MSG_MAX];
    for pid in 0..CLIENT_OWNERS as u32 {
        assert!(server.serve(&mut l.net, 1 + pid, 100 + pid, caps, &req, &mut out).is_some());
    }
    assert_eq!(server.clients(), CLIENT_OWNERS);
    // one more client finds no slot: the last owner slot is the sync's
    let n = server.serve(&mut l.net, 999, 999, caps, &req, &mut out).expect("an error reply");
    assert!(matches!(lichen_abi::msg::decode::<lichen_abi::svc::net::Reply>(&out[..n]), Ok((_, Err(_)))));
    assert_eq!(server.clients(), CLIENT_OWNERS);
    assert!(l.net.owner_usage(SERVICE_OWNER).is_some(), "the sync's own slot stays registered");
}
