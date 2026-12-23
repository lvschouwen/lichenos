use super::*;
use crate::abi::msg;
use crate::abi::svc::id;
use crate::abi::svc::net::{Reply as NReply, Request as NRequest};
use crate::abi::svc::system::{Reply as SReply, Request as SRequest, TimeInfo};
use crate::client::testutil::{error, reply};
use crate::mock::MockOs;
use core::cell::{Cell, RefCell};
use core::net::{Ipv4Addr, Ipv6Addr};
use std::boxed::Box;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const NONCE: u64 = 0xA1B2_C3D4_E5F6_0718;
/// 2026-12-11 12:00:00 UTC.
const NOW: u64 = 1_797_000_000_000_000;

fn ntp_ts(unix_us: u64) -> u64 {
    let secs = unix_us / 1_000_000 + NTP_TO_UNIX;
    let frac = ((unix_us % 1_000_000) << 32) / 1_000_000;
    ((secs & 0xFFFF_FFFF) << 32) | frac
}

fn packet(t2: u64, t3: u64) -> [u8; LEN] {
    let mut p = [0u8; LEN];
    p[0] = 0b00_100_100; // LI 0, VN 4, mode 4
    p[1] = 2;
    p[24..32].copy_from_slice(&NONCE.to_be_bytes());
    p[32..40].copy_from_slice(&ntp_ts(t2).to_be_bytes());
    p[40..48].copy_from_slice(&ntp_ts(t3).to_be_bytes());
    p
}

fn sample(r: Reply) -> Sample {
    match r {
        Reply::Sample(s) => s,
        o => panic!("{o:?}"),
    }
}

#[test]
fn the_request_is_a_client_packet_carrying_only_our_random_value() {
    let p = request(NONCE);
    assert_eq!(p[0], 0x23, "LI 0, version 4, mode 3");
    assert!(p[1..40].iter().all(|&b| b == 0));
    assert_eq!(&p[40..], &NONCE.to_be_bytes(), "no clock reading leaves the badge");
}

#[test]
fn time_is_the_servers_transmit_plus_half_the_round_trip_less_its_hold_time() {
    // sent at local 1_000, answered at local 201_000: a 200 ms round trip, of which the server held it 10 ms
    let s = sample(parse(&packet(NOW + 5_000, NOW + 15_000), NONCE, 1_000, 201_000));
    assert_eq!(s.delay_us, 190_000);
    assert!(s.utc_us.abs_diff(NOW + 15_000 + 95_000) <= 1, "32.32 fixed point truncates a microsecond: {}", s.utc_us);
    assert_eq!(s.uncertainty_us, 95_000);
    assert_eq!(s.stratum, 2);
}

#[test]
fn root_delay_and_dispersion_widen_the_uncertainty() {
    let mut p = packet(NOW, NOW);
    p[4..8].copy_from_slice(&(1u32 << 16).to_be_bytes()); // 1 s root delay
    p[8..12].copy_from_slice(&(1u32 << 15).to_be_bytes()); // 0.5 s dispersion
    let s = sample(parse(&p, NONCE, 0, 20_000));
    assert_eq!(s.uncertainty_us, 10_000 + 500_000 + 500_000);
}

#[test]
fn a_timestamp_after_2036_is_read_in_the_next_era() {
    let t = 2_240_000_000_000_000; // 2041
    let s = sample(parse(&packet(t, t), NONCE, 0, 2_000));
    assert_eq!(s.utc_us, t + 1_000);
    assert_eq!(ntp_ts(t) >> 32, (t / 1_000_000 + NTP_TO_UNIX) & 0xFFFF_FFFF, "the field wrapped");
}

#[test]
fn everything_that_is_not_an_answer_to_this_request_is_refused() {
    let good = packet(NOW, NOW);
    let t = |p: &[u8]| parse(p, NONCE, 0, 10_000);
    assert_eq!(t(&good[..47]), Reply::Refused(Refusal::Short));
    let mut p = good;
    p[0] = 0b00_100_011;
    assert_eq!(t(&p), Reply::Refused(Refusal::NotServerMode), "a client packet reflected back");
    p[0] = 0b00_010_100;
    assert_eq!(t(&p), Reply::Refused(Refusal::Version));
    let mut p = good;
    p[0] |= 0b11_000_000;
    assert_eq!(t(&p), Reply::Refused(Refusal::LeapAlarm));
    let mut p = good;
    p[1] = 16;
    assert_eq!(t(&p), Reply::Refused(Refusal::Unsynchronized));
    // a forged answer that does not echo our value: even a Kiss-o'-Death
    let mut p = good;
    p[31] ^= 1;
    assert_eq!(t(&p), Reply::Refused(Refusal::Originate));
    p[1] = 0;
    assert_eq!(t(&p), Reply::Refused(Refusal::Originate), "an unechoed KoD is not obeyed");
    let mut p = good;
    p[40..48].fill(0);
    assert_eq!(t(&p), Reply::Refused(Refusal::NoTime));
    assert_eq!(parse(&packet(NOW + 2, NOW), NONCE, 0, 10_000), Reply::Refused(Refusal::Backwards));
    assert_eq!(parse(&good, NONCE, 0, 2_500_000), Reply::Refused(Refusal::Delay), "a 2.5 s round trip");
    assert_eq!(parse(&good, NONCE, 100, 50), Reply::Refused(Refusal::Delay), "time ran backwards locally");
    // the server claims to have held it longer than the whole round trip
    assert_eq!(parse(&packet(NOW, NOW + 50_000), NONCE, 0, 10_000), Reply::Refused(Refusal::Delay));
    let mut p = good;
    p[8..12].copy_from_slice(&(6u32 << 16).to_be_bytes());
    assert_eq!(t(&p), Reply::Refused(Refusal::Dispersion));
    for bad in [1_700_000_000_000_000, 4_200_000_000_000_000] {
        assert_eq!(t(&packet(bad, bad)), Reply::Refused(Refusal::Implausible), "{bad}");
    }
}

#[test]
fn a_kiss_o_death_that_echoes_our_value_carries_its_code() {
    let mut p = packet(NOW, NOW);
    p[1] = 0;
    p[12..16].copy_from_slice(b"RATE");
    assert_eq!(parse(&p, NONCE, 0, 10_000), Reply::Kod(*b"RATE"));
}

fn wall(state: ClockState, utc_us: u64, uncertainty_us: u64) -> WallTime {
    let os = MockOs::new();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, _) = msg::decode::<SRequest>(bytes).unwrap();
        reply(&h, &SReply::Time(TimeInfo { state, source: TimeSource::Network, utc_us, uncertainty_us }), None)
    });
    #[allow(clippy::let_and_return)] // the temporary borrows `os`, which must outlive the call
    let t = System::connect(&os).unwrap().time().unwrap();
    t
}

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

fn smp(utc_us: u64) -> Sample {
    Sample { utc_us, uncertainty_us: 20_000, delay_us: 40_000, stratum: 2 }
}

#[test]
fn an_unknown_clock_takes_a_plausible_sample_and_a_close_one_is_kept() {
    let mut p = Policy::new();
    assert_eq!(p.decide(&wall(ClockState::Unknown, 0, u64::MAX), &smp(NOW), 0, A), Decision::Set);
    let w = wall(ClockState::Estimated, NOW, 100_000);
    assert_eq!(p.decide(&w, &smp(NOW + 90_000), 0, A), Decision::Keep, "inside the clock's own uncertainty");
    assert_eq!(p.decide(&w, &smp(NOW + 400_000), 0, A), Decision::Set, "a step beyond it");
    assert_eq!(p.decide(&wall(ClockState::Estimated, NOW, 1), &smp(NOW + 40_000), 0, A), Decision::Keep, "dead band");
}

#[test]
fn a_far_sample_needs_a_second_server_that_agrees_soon() {
    let w = wall(ClockState::Estimated, NOW, 1_000_000);
    let far = NOW + 3 * 86_400_000_000;
    let mut p = Policy::new();
    assert_eq!(p.decide(&w, &smp(far), 10_000_000, A), Decision::Confirm);
    assert_eq!(p.decide(&w, &smp(far + 300_000), 12_000_000, B), Decision::Set, "two servers agree");
    // a second sample that disagrees starts over; one that comes late does too
    let mut p = Policy::new();
    assert_eq!(p.decide(&w, &smp(far), 10_000_000, A), Decision::Confirm);
    assert_eq!(p.decide(&w, &smp(far + 7_000_000), 11_000_000, B), Decision::Confirm);
    assert_eq!(p.decide(&w, &smp(far + 7_000_000), 12_000_000, A), Decision::Set);
    let mut p = Policy::new();
    assert_eq!(p.decide(&w, &smp(far), 10_000_000, A), Decision::Confirm);
    assert_eq!(p.decide(&w, &smp(far), 80_000_000, B), Decision::Confirm, "after the window");
    // a near sample in between forgets the far one
    let mut p = Policy::new();
    p.decide(&w, &smp(far), 10_000_000, A);
    assert_eq!(p.decide(&w, &smp(NOW), 11_000_000, B), Decision::Keep);
    assert_eq!(p.decide(&w, &smp(far), 12_000_000, A), Decision::Confirm);
}

#[test]
fn the_server_that_caused_it_is_no_second_opinion_on_a_far_sample() {
    let w = wall(ClockState::Estimated, NOW, 1_000_000);
    let far = NOW + 3 * 86_400_000_000;
    let mut p = Policy::new();
    assert_eq!(p.waiting_on(), None);
    assert_eq!(p.decide(&w, &smp(far), 10_000_000, A), Decision::Confirm);
    assert_eq!(p.waiting_on(), Some(A));
    assert_eq!(p.decide(&w, &smp(far), 11_000_000, A), Decision::Another);
    assert_eq!(p.decide(&w, &smp(far + 1_000_000), 12_000_000, B), Decision::Set);
    assert_eq!(p.waiting_on(), None);
}

#[test]
fn one_server_moves_a_set_clock_no_more_than_a_day_in_all() {
    let step = 23 * 3_600_000_000;
    let mut p = Policy::new();
    let first = wall(ClockState::Estimated, NOW, 100_000);
    assert_eq!(p.decide(&first, &smp(NOW + step), 0, A), Decision::Set);
    let next = wall(ClockState::Estimated, NOW + step, 100_000);
    assert_eq!(p.decide(&next, &smp(NOW + 2 * step), 3_600_000_000, A), Decision::Confirm);
    assert_eq!(p.decide(&next, &smp(NOW), 3_601_000_000, A), Decision::Set, "the way back is free");
}

/// A scripted net service: opens one UDP socket, records the request packet, answers from `answers` once per RECVFROM.
struct Fake {
    sent: Sent,
}

type Sets = Rc<RefCell<Vec<(u64, TimeSource, u64)>>>;
type Sent = Rc<RefCell<Vec<(IpAddr, u16, Vec<u8>)>>>;
type Answer = (IpAddr, u16, Box<dyn Fn(u64) -> Vec<u8>>);

fn net_server(os: &MockOs, answers: Vec<Answer>) -> Fake {
    net_server_ntp(os, answers, vec![])
}

/// The same, with DHCP-offered NTP servers.
fn net_server_ntp(os: &MockOs, answers: Vec<Answer>, ntp: Vec<IpAddr>) -> Fake {
    let sent: Sent = Rc::default();
    let s2 = sent.clone();
    let mut next = 0;
    os.serve(id::NET, move |_, bytes| {
        let (h, req) = msg::decode::<NRequest>(bytes).unwrap();
        match req.unwrap() {
            NRequest::Open { .. } => reply(&h, &NReply::Sock(0x0100_0001), None),
            NRequest::SendTo { addr, port, data, .. } => {
                s2.borrow_mut().push((addr, port, data.to_vec()));
                reply(&h, &NReply::SentTo, None)
            }
            NRequest::RecvFrom { .. } => {
                let nonce = s2.borrow().last().map_or(0, |(_, _, d)| u64::from_be_bytes(d[40..48].try_into().unwrap()));
                match answers.get(next) {
                    None => error(&h, crate::abi::err::EAGAIN),
                    Some((from, port, make)) => {
                        next += 1;
                        let d = make(nonce);
                        reply(&h, &NReply::From { addr: *from, port: *port, data: &d }, None)
                    }
                }
            }
            NRequest::NtpServers => {
                let mut l = [None; 4];
                for (s, a) in l.iter_mut().zip(&ntp) {
                    *s = Some(*a);
                }
                reply(&h, &NReply::NtpServers(l), None)
            }
            NRequest::DnsStart { .. } => reply(&h, &NReply::DnsStarted(1), None),
            NRequest::DnsPoll { .. } => reply(
                &h,
                &NReply::DnsDone([
                    Some(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 123))),
                    None,
                    None,
                    None,
                ]),
                None,
            ),
            NRequest::DnsCancel { .. } => reply(&h, &NReply::DnsCancelled, None),
            NRequest::Release { .. } => reply(&h, &NReply::Released, None),
            _ => error(&h, crate::abi::err::ENOSYS),
        }
    });
    Fake { sent }
}

fn answer(nonce: u64, t: u64) -> Vec<u8> {
    let mut p = packet(t, t);
    p[24..32].copy_from_slice(&nonce.to_be_bytes());
    p.to_vec()
}

const SERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 123));

#[test]
fn an_exchange_waits_ignores_strangers_and_returns_the_real_answer() {
    let os = MockOs::new();
    let stranger = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66));
    let fake = net_server(
        &os,
        vec![
            (stranger, PORT, Box::new(|n| answer(n, NOW))), // another host answering: ignored
            (SERVER, 40_000, Box::new(|n| answer(n, NOW))), // right host, wrong port: ignored
            (SERVER, PORT, Box::new(|_| answer(0xDEAD, NOW))), // an old or forged answer: ignored
            (SERVER, PORT, Box::new(|n| answer(n, NOW + 7))), // the answer
        ],
    );
    let mut net = Net::connect(&os).unwrap();
    let sock = net.udp(Family::V4).unwrap();
    let clock = Cell::new(0u64);
    let waits = Cell::new(0);
    let r = exchange(
        &mut net,
        sock,
        SERVER,
        NONCE,
        || {
            clock.set(clock.get() + 20_000);
            clock.get()
        },
        || waits.set(waits.get() + 1),
        8,
    )
    .unwrap();
    let s = sample(r);
    assert!(s.utc_us > NOW + 7 && s.utc_us < NOW + 7 + 100_000, "{s:?}");
    let sent = fake.sent.borrow();
    assert_eq!((sent[0].0, sent[0].1), (SERVER, PORT));
    assert_eq!(sent[0].2, request(NONCE).to_vec());
}

#[test]
fn no_answer_is_a_timeout_and_a_kiss_o_death_is_reported() {
    let os = MockOs::new();
    net_server(&os, vec![]);
    let mut net = Net::connect(&os).unwrap();
    let sock = net.udp(Family::V4).unwrap();
    let mut w = 0;
    assert_eq!(exchange(&mut net, sock, SERVER, NONCE, || 0, || w += 1, 3), Err(Error::TIMEDOUT));
    assert_eq!(w, 3);
    let os = MockOs::new();
    net_server(
        &os,
        vec![(
            SERVER,
            PORT,
            Box::new(|n| {
                let mut p = answer(n, NOW);
                p[1] = 0;
                p[12..16].copy_from_slice(b"DENY");
                p
            }),
        )],
    );
    let mut net = Net::connect(&os).unwrap();
    let sock = net.udp(Family::V4).unwrap();
    assert_eq!(exchange(&mut net, sock, SERVER, NONCE, || 0, || {}, 3), Ok(Reply::Kod(*b"DENY")));
}

#[test]
fn query_resolves_the_name_and_uses_the_family_of_the_first_address() {
    let os = MockOs::new();
    let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 123));
    let fake = net_server(&os, vec![(v6, PORT, Box::new(|n| answer(n, NOW)))]);
    let mut net = Net::connect(&os).unwrap();
    let (from, r) = query(&mut net, "ntp.example", None, NONCE, || 0, || {}, 4).unwrap();
    assert_eq!(from, v6);
    assert!(matches!(r, Reply::Sample(_)));
    assert_eq!(fake.sent.borrow()[0].0, v6, "the lookup's IPv6 address was the server");
}

#[test]
fn apply_sets_the_network_clock_only_when_the_policy_says_so() {
    let os = MockOs::new();
    let set: Sets = Rc::default();
    let s2 = set.clone();
    let have = Rc::new(Cell::new(TimeInfo {
        state: ClockState::Unknown,
        source: TimeSource::None,
        utc_us: 0,
        uncertainty_us: u64::MAX,
    }));
    let h2 = have.clone();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<SRequest>(bytes).unwrap();
        match req.unwrap() {
            SRequest::TimeGet => reply(&h, &SReply::Time(h2.get()), None),
            SRequest::TimeSet { utc_us, source, uncertainty_us } => {
                s2.borrow_mut().push((utc_us, source, uncertainty_us));
                let t = TimeInfo { state: ClockState::Estimated, source, utc_us, uncertainty_us };
                h2.set(t);
                reply(&h, &SReply::TimeSet(t), None)
            }
            _ => error(&h, crate::abi::err::ENOSYS),
        }
    });
    let mut sys = System::connect(&os).unwrap();
    let mut pol = Policy::new();
    let s = smp(NOW);
    assert!(apply(&mut sys, &mut pol, &s, 0, A).unwrap().is_some());
    assert_eq!(set.borrow().as_slice(), &[(NOW, TimeSource::Network, 20_000)], "never NetworkAuth");
    assert!(apply(&mut sys, &mut pol, &smp(NOW + 1_000), 1, A).unwrap().is_none(), "already agrees");
    assert_eq!(set.borrow().len(), 1);
}

#[test]
fn the_networks_own_server_is_asked_first_and_the_name_only_when_it_fails() {
    // offered server answers: no lookup happens
    let os = MockOs::new();
    let fake = net_server_ntp(&os, vec![(SERVER, PORT, Box::new(|n| answer(n, NOW)))], vec![SERVER]);
    let mut net = Net::connect(&os).unwrap();
    let (from, r) = query_sources(&mut net, "ntp.example", None, NONCE, || 0, || {}, 4).unwrap();
    assert_eq!(from, SERVER);
    assert!(matches!(r, Reply::Sample(_)));
    assert_eq!(fake.sent.borrow().len(), 1);
    assert_eq!(fake.sent.borrow()[0].0, SERVER);
    // the offered server is silent (a timeout): the carried name is tried
    let os = MockOs::new();
    let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 123));
    let stranger = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66));
    let fake = net_server_ntp(
        &os,
        vec![(stranger, PORT, Box::new(|n| answer(n, NOW))), (v6, PORT, Box::new(|n| answer(n, NOW)))],
        vec![SERVER],
    );
    let mut net = Net::connect(&os).unwrap();
    // one try each: the offered server is only heard from a stranger (a timeout), then the name's server answers
    let (from, r) = query_sources(&mut net, "ntp.example", None, NONCE, || 0, || {}, 1).unwrap();
    assert_eq!(from, v6);
    assert!(matches!(r, Reply::Sample(_)));
    let sent = fake.sent.borrow();
    assert_eq!((sent[0].0, sent[1].0), (SERVER, v6));
}

#[test]
fn a_server_that_is_waited_on_is_asked_only_when_no_other_answers() {
    let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 123));
    let os = MockOs::new();
    let fake = net_server_ntp(&os, vec![(v6, PORT, Box::new(|n| answer(n, NOW)))], vec![SERVER]);
    let mut net = Net::connect(&os).unwrap();
    let (from, r) = query_sources(&mut net, "ntp.example", Some(SERVER), NONCE, || 0, || {}, 4).unwrap();
    assert!(matches!(r, Reply::Sample(_)));
    assert_eq!((from, fake.sent.borrow().len()), (v6, 1), "the offered server was not asked");
    // the name leads to the same address: it is asked, once
    let os = MockOs::new();
    let fake = net_server_ntp(&os, vec![(v6, PORT, Box::new(|n| answer(n, NOW)))], vec![]);
    let mut net = Net::connect(&os).unwrap();
    let (from, _) = query_sources(&mut net, "ntp.example", Some(v6), NONCE, || 0, || {}, 4).unwrap();
    assert_eq!((from, fake.sent.borrow().len()), (v6, 1));
}

#[test]
fn a_service_without_the_op_means_no_offered_servers() {
    let os = MockOs::new();
    os.serve(id::NET, |_, bytes| {
        let (h, req) = msg::decode::<NRequest>(bytes).unwrap();
        match req.unwrap() {
            NRequest::NtpServers => error(&h, crate::abi::err::ENOSYS),
            NRequest::Open { .. } => reply(&h, &NReply::Sock(0x0100_0001), None),
            NRequest::DnsStart { .. } => reply(&h, &NReply::DnsStarted(1), None),
            NRequest::DnsPoll { .. } => reply(&h, &NReply::DnsDone([Some(SERVER), None, None, None]), None),
            NRequest::SendTo { .. } => reply(&h, &NReply::SentTo, None),
            NRequest::Release { .. } => reply(&h, &NReply::Released, None),
            _ => error(&h, crate::abi::err::EAGAIN),
        }
    });
    let mut net = Net::connect(&os).unwrap();
    assert_eq!(query_sources(&mut net, "ntp.example", None, NONCE, || 0, || {}, 2), Err(Error::TIMEDOUT));
}
