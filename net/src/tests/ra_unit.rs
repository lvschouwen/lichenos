//! The frame inspectors face the air: well-formed frames are used, malformed ones are ignored.

use super::*;
use crate::ra;

fn collect(f: &[u8]) -> std::vec::Vec<(Ipv6Addr, u32)> {
    let mut v = std::vec::Vec::new();
    ra::rdnss(f, |a, l| v.push((a, l)));
    v
}

/// Router advertisement frame with the given option bytes after the fixed part.
fn ra_frame(opts: &[u8], hop: u8, src: Ipv6Addr, fix_sum: bool) -> std::vec::Vec<u8> {
    let mut icmp = std::vec![134u8, 0, 0, 0, 64, 0, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    icmp.extend_from_slice(opts);
    let dst = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    let mut f = std::vec![0u8; 54 + icmp.len()];
    f[..6].copy_from_slice(&[0x33, 0x33, 0, 0, 0, 1]);
    f[6..12].copy_from_slice(&PEER_MAC);
    f[12..14].copy_from_slice(&[0x86, 0xdd]);
    f[14] = 0x60;
    f[18..20].copy_from_slice(&(icmp.len() as u16).to_be_bytes());
    f[20] = 58;
    f[21] = hop;
    f[22..38].copy_from_slice(&src.octets());
    f[38..54].copy_from_slice(&dst.octets());
    f[54..].copy_from_slice(&icmp);
    if fix_sum {
        smoltcp::wire::Icmpv6Packet::new_unchecked(&mut f[54..]).fill_checksum(&src, &dst);
    }
    f
}

fn rdnss_opt(life: u32, servers: &[Ipv6Addr]) -> std::vec::Vec<u8> {
    let mut o = std::vec![25u8, (1 + 2 * servers.len()) as u8, 0, 0];
    o.extend_from_slice(&life.to_be_bytes());
    for s in servers {
        o.extend_from_slice(&s.octets());
    }
    o
}

#[test]
fn parses_servers_and_lifetime_zero() {
    let s = [REMOTE6, Ipv6Addr::LOCALHOST];
    let f = ra_frame(&rdnss_opt(600, &s), 255, peer_ll(), true);
    assert_eq!(collect(&f), std::vec![(s[0], 600), (s[1], 600)]);
    let f = ra_frame(&rdnss_opt(0, &s[..1]), 255, peer_ll(), true);
    assert_eq!(collect(&f), std::vec![(s[0], 0)]);
}

#[test]
fn ignores_off_link_forged_and_malformed_advertisements() {
    let opt = rdnss_opt(600, &[REMOTE6]);
    assert!(collect(&ra_frame(&opt, 64, peer_ll(), true)).is_empty(), "hop limit != 255");
    assert!(collect(&ra_frame(&opt, 255, REMOTE6, true)).is_empty(), "source not link-local");
    assert!(collect(&ra_frame(&opt, 255, peer_ll(), false)).is_empty(), "bad checksum");
    let mut bad = std::vec![25u8, 0, 0, 0];
    bad.extend_from_slice(&opt);
    assert!(collect(&ra_frame(&bad, 255, peer_ll(), true)).is_empty(), "zero-length option");
    let mut short = opt.clone();
    short[1] = 9;
    assert!(collect(&ra_frame(&short, 255, peer_ll(), true)).is_empty(), "option longer than the message");
    let mut even = rdnss_opt(600, &[REMOTE6, REMOTE6]);
    even[1] = 4;
    even.truncate(32);
    assert!(collect(&ra_frame(&even, 255, peer_ll(), true)).is_empty(), "length must be odd");
    assert!(collect(&[0u8; 5]).is_empty());
}

#[test]
fn dad_probe_roundtrips_through_the_conflict_check() {
    let ll = ra::link_local(HOST_MAC);
    let mut f = [0u8; 80];
    let n = ra::dad_probe(HOST_MAC, &ll, &mut f).unwrap();
    // Our own probe is no conflict; the same probe from another MAC is.
    assert!(!ra::dad_conflict(&f[..n], &ll, HOST_MAC));
    assert!(ra::dad_conflict(&f[..n], &ll, PEER_MAC));
    assert!(!ra::dad_conflict(&f[..n], &REMOTE6, PEER_MAC), "other target");
    assert!(ra::dad_probe(HOST_MAC, &ll, &mut f[..10]).is_none());
}
