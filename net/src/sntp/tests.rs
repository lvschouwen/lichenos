use super::*;
use core::net::Ipv4Addr;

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

fn wall(known: bool, utc_us: u64, uncertainty_us: u64) -> Wall {
    Wall { known, utc_us, uncertainty_us }
}

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

fn smp(utc_us: u64) -> Sample {
    Sample { utc_us, uncertainty_us: 20_000, delay_us: 40_000, stratum: 2 }
}

#[test]
fn an_unknown_clock_takes_a_plausible_sample_and_a_close_one_is_kept() {
    let mut p = Policy::new();
    assert_eq!(p.decide(&wall(false, 0, u64::MAX), &smp(NOW), 0, A), Decision::Set);
    let w = wall(true, NOW, 100_000);
    assert_eq!(p.decide(&w, &smp(NOW + 90_000), 0, A), Decision::Keep, "inside the clock's own uncertainty");
    assert_eq!(p.decide(&w, &smp(NOW + 400_000), 0, A), Decision::Set, "a step beyond it");
    assert_eq!(p.decide(&wall(true, NOW, 1), &smp(NOW + 40_000), 0, A), Decision::Keep, "dead band");
}

#[test]
fn a_far_sample_needs_a_second_server_that_agrees_soon() {
    let w = wall(true, NOW, 1_000_000);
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
    let w = wall(true, NOW, 1_000_000);
    let far = NOW + 3 * 86_400_000_000;
    let mut p = Policy::new();
    assert_eq!(p.decide(&w, &smp(far), 10_000_000, A), Decision::Confirm);
    for n in 1..20 {
        assert_eq!(p.decide(&w, &smp(far + n * 10_000_000), (n + 1) * 10_000_000, A), Decision::Another, "{n}");
    }
    // it said the same all along, so another server's word settles it
    assert_eq!(p.decide(&w, &smp(far + 191_000_000), 201_000_000, B), Decision::Set);
    // and one that knows better ends it
    let mut p = Policy::new();
    p.decide(&w, &smp(far), 10_000_000, A);
    p.decide(&w, &smp(far + 10_000_000), 20_000_000, A);
    assert_eq!(p.decide(&w, &smp(NOW), 21_000_000, B), Decision::Keep);
}

/// Hourly syncs against servers that each time are `step` ahead of the clock. Returns how far the clock got.
fn walk(p: &mut Policy, step: i64, from: IpAddr, syncs: u64, moved: &mut i64) {
    for n in 0..syncs {
        let have = NOW.saturating_add_signed(*moved);
        let s = smp(have.saturating_add_signed(step));
        if p.decide(&wall(true, have, 100_000), &s, n * 3_600_000_000, from) == Decision::Set {
            *moved += step;
        }
    }
}

#[test]
fn one_server_moves_a_set_clock_no_more_than_a_day_in_all() {
    let (hour, day) = (3_600_000_000i64, STEP_LIMIT_US as i64);
    let mut p = Policy::new();
    let mut moved = 0;
    walk(&mut p, 23 * hour, A, 48, &mut moved);
    assert_eq!(moved, 23 * hour, "48 syncs took it {} hours", moved / hour);
    // the way back is free: it ends nearer where it began
    walk(&mut p, -20 * hour, A, 1, &mut moved);
    assert_eq!(moved, 3 * hour);
    walk(&mut p, 20 * hour, A, 1, &mut moved);
    assert_eq!(moved, 23 * hour);
    // past the day, a second server that agrees settles it, and the count starts again
    let have = NOW.saturating_add_signed(moved);
    let w = wall(true, have, 100_000);
    let next = have + 2 * hour as u64;
    assert_eq!(p.decide(&w, &smp(next), 10, A), Decision::Confirm);
    assert_eq!(p.decide(&w, &smp(next), 20, B), Decision::Set);
    moved += 2 * hour;
    walk(&mut p, day, A, 1, &mut moved);
    assert_eq!(moved, 25 * hour + day);
}
