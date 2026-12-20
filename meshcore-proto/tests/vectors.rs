//! Vectors printed by the MeshCore C++ code itself (meshcore-fw `Utils::encryptThenMAC`, `Packet::writeTo`,
//! `calculatePacketHash`, built unmodified against the firmware's Crypto library for fixed inputs; `vectors.txt`), and the
//! properties the codec must keep for any input.
use meshcore_proto::advert::{Advert, AdvertError};
use meshcore_proto::group::{Channel, GroupError};
use meshcore_proto::packet::*;
use meshcore_proto::scope::ScopeKey;
use meshcore_proto::seen::SeenTable;
use meshcore_proto::trace::{self, Trace, TraceError};
use meshcore_proto::{MAX_ADVERT_DATA_SIZE, MAX_GROUP_DATA_LENGTH};
use proptest::prelude::*;

const VECTORS: &str = include_str!("vectors.txt");

fn hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}

fn v(name: &str) -> Vec<u8> {
    let line =
        VECTORS.lines().find(|l| l.starts_with(&format!("{name}="))).unwrap_or_else(|| panic!("no vector {name}"));
    hex(&line[name.len() + 1..])
}

fn chan16() -> Channel {
    Channel::from_key16(v("secret16")[..16].try_into().unwrap())
}
fn chan32() -> Channel {
    Channel::from_key32(&v("secret32").try_into().unwrap())
}

/// (vector name, channel, data type, blob)
fn cases() -> Vec<(&'static str, Channel, u16, Vec<u8>)> {
    vec![
        ("a16", chan16(), 0x0001, vec![]),
        ("b16", chan16(), 0x1234, vec![1, 2, 3, 4, 5]),
        ("c32", chan32(), 0xBEEF, vec![0x77; 13]),
        ("d32", chan32(), 0x0102, vec![0x5A; MAX_GROUP_DATA_LENGTH]),
    ]
}

#[test]
fn channel_hashes_are_the_firmwares() {
    assert_eq!(chan16().hash(), v("hash16")[0]);
    assert_eq!(chan32().hash(), v("hash32")[0]);
}

#[test]
fn grp_data_payloads_equal_what_the_firmware_encrypted() {
    for (name, ch, ty, blob) in cases() {
        let mut payload = [0u8; 184];
        let n = ch.seal_data(&mut payload, ty, &blob).unwrap();
        assert_eq!(&payload[..n], &v(&format!("{name}_payload"))[..], "{name}");
    }
}

#[test]
fn grp_data_the_firmware_sealed_opens_to_its_data() {
    for (name, ch, ty, blob) in cases() {
        let raw = v(&format!("{name}_raw"));
        let p = Packet::read_from(&raw).unwrap();
        assert_eq!((p.payload_type(), p.route_type(), p.path()), (TYPE_GRP_DATA, ROUTE_FLOOD, &[0xAA, 0xBB][..]));
        let mut buf = [0u8; 184];
        let (t, b) = ch.open_data(&mut buf, p.payload()).unwrap();
        assert_eq!((t, b), (ty, &blob[..]), "{name}");
        // and the packet we write is the firmware's byte for byte
        let mut out = [0u8; 255];
        let n = p.write_to(&mut out).unwrap();
        assert_eq!(&out[..n], &raw[..]);
    }
}

#[test]
fn another_channel_or_a_damaged_payload_never_opens() {
    let (_, ch, _, _) = cases().remove(1);
    let payload = v("b16_payload");
    let mut buf = [0u8; 184];
    assert_eq!(chan32().open(&mut buf, &payload), Err(GroupError::OtherChannel));
    for i in 1..payload.len() {
        let mut bad = payload.clone();
        bad[i] ^= 1;
        assert_eq!(ch.open(&mut buf, &bad), Err(GroupError::BadMac), "byte {i}");
    }
    // the right hash byte under a key that is not the channel's: the MAC says no
    let other = Channel::from_key16(&[9; 16]);
    let mut forged = payload.clone();
    forged[0] = other.hash();
    assert_eq!(other.open(&mut buf, &forged), Err(GroupError::BadMac));
    assert_eq!(ch.open(&mut buf, &[]), Err(GroupError::BadMac));
    assert_eq!(ch.open(&mut buf, &payload[..payload.len() - 1]), Err(GroupError::BadMac));
    let mut small = [0u8; 4];
    assert_eq!(ch.open(&mut small, &payload), Err(GroupError::NoRoom));
}

#[test]
fn a_data_header_that_overruns_its_plaintext_is_malformed() {
    let ch = chan16();
    let mut payload = [0u8; 184];
    // type 1, claims 200 bytes of blob, holds none
    let n = ch.seal(&mut payload, &[1, 0, 200]).unwrap();
    let mut buf = [0u8; 184];
    assert_eq!(ch.open_data(&mut buf, &payload[..n]), Err(GroupError::Malformed));
    let n = ch.seal(&mut payload, &[1, 0]).unwrap();
    // a block holding two bytes and zeros reads as a header whose length is 0: shorter than the header only below 3
    assert_eq!(ch.open_data(&mut buf, &payload[..n]).map(|(t, b)| (t, b.len())), Ok((1, 0)));
    assert_eq!(ch.seal_data(&mut payload, 1, &[0; MAX_GROUP_DATA_LENGTH + 1]), Err(GroupError::NoRoom));
}

#[test]
fn transport_and_direct_packets_equal_the_firmwares_bytes_and_hashes() {
    let raw = v("transport_raw");
    let p = Packet::read_from(&raw).unwrap();
    assert!(p.has_transport_codes() && p.is_flood());
    assert_eq!(
        (p.transport_codes, p.path_len, p.path(), p.payload()),
        ([0x1234, 0xABCD], 0x42, &[0, 0x80, 1, 0x81][..], &[9, 8, 7, 6][..])
    );
    assert_eq!(p.hash().to_vec(), v("transport_hash"));
    let mut out = [0u8; 255];
    let n = p.write_to(&mut out).unwrap();
    assert_eq!(&out[..n], &raw[..]);

    let raw = v("direct_raw");
    let p = Packet::read_from(&raw).unwrap();
    assert!(p.is_direct() && !p.has_transport_codes());
    assert_eq!((p.payload_type(), p.path(), p.payload()), (TYPE_TXT_MSG, &[1, 2, 3][..], &[0xDE, 0xAD][..]));
    assert_eq!(p.hash().to_vec(), v("direct_hash"));
}

#[test]
fn the_parser_refuses_what_the_firmware_refuses() {
    for bad in [&[][..], &[0x0d], &[0x0c], &[0x0c, 0, 0, 0], &[0x0c, 0, 0, 0, 0], &[0x0d, 0x01]] {
        assert_eq!(Packet::read_from(bad), Err(PacketError::Truncated), "{bad:02x?}");
    }
    assert_eq!(Packet::read_from(&[0x3e, 0xc0]), Err(PacketError::BadPathLen));
    // 63 hashes of 2 bytes is 126 > 64
    assert_eq!(Packet::read_from(&[0x0d, 0x7f]), Err(PacketError::BadPathLen));
    // payload version and contents are opaque
    let p = Packet::read_from(&[0xfe, 0x00, 0xaa, 0xbb, 0xcc]).unwrap();
    assert_eq!((p.payload_ver(), p.payload()), (3, &[0xaa, 0xbb, 0xcc][..]));
    // a payload over 184 bytes, and a frame over the MTU
    let mut big = vec![0x0d, 0x00];
    big.extend(vec![0u8; 185]);
    assert_eq!(Packet::read_from(&big), Err(PacketError::PayloadTooLong));
    big.extend(vec![0u8; 100]);
    assert_eq!(Packet::read_from(&big), Err(PacketError::Truncated));
    let p = Packet::new(0x0d, 0, &[], &[1, 2]).unwrap();
    assert_eq!(p.write_to(&mut [0u8; 3]), Err(PacketError::NoRoom));
}

#[test]
fn a_trace_hash_covers_the_path_length_and_others_do_not() {
    let a = Packet::new(TYPE_TRACE << 2 | ROUTE_DIRECT, 0, &[], &[1, 2, 3]).unwrap();
    let b = Packet::new(TYPE_TRACE << 2 | ROUTE_DIRECT, 1, &[7], &[1, 2, 3]).unwrap();
    assert_ne!(a.hash(), b.hash());
    let c = Packet::new(TYPE_ACK << 2 | ROUTE_FLOOD, 0, &[], &[1, 2, 3]).unwrap();
    let d = Packet::new(TYPE_ACK << 2 | ROUTE_DIRECT, 1, &[7], &[1, 2, 3]).unwrap();
    assert_eq!(c.hash(), d.hash(), "the same ACK by another route is the same packet");
}

#[test]
fn the_seen_table_remembers_n_packets_and_counts_duplicates() {
    let mk = |b: u8| Packet::new(TYPE_ACK << 2 | ROUTE_FLOOD, 0, &[], &[b, 1, 2, 3]).unwrap();
    let mut t = SeenTable::<4>::new();
    assert!(!t.was_seen(&mk(0)));
    t.mark_seen(&mk(0));
    assert!(t.was_seen(&mk(0)) && t.duplicates() == 1);
    for b in 1..=4 {
        t.mark_seen(&mk(b));
    }
    assert!(!t.was_seen(&mk(0)), "the oldest of five fell out of a table of four");
    assert!(t.was_seen(&mk(4)));
    t.clear(&mk(4));
    assert!(!t.was_seen(&mk(4)));
}

#[test]
fn an_advert_verifies_only_as_signed() {
    use ed25519_compact::{KeyPair, Seed};
    let kp = KeyPair::from_seed(Seed::new([5; 32]));
    let app = b"node name";
    let ts = 1_700_000_000u32;
    let mut msg = Vec::new();
    msg.extend_from_slice(&*kp.pk);
    msg.extend_from_slice(&ts.to_le_bytes());
    msg.extend_from_slice(app);
    let sig = kp.sk.sign(&msg, None);
    let mut payload = Vec::new();
    payload.extend_from_slice(&*kp.pk);
    payload.extend_from_slice(&ts.to_le_bytes());
    payload.extend_from_slice(&*sig);
    payload.extend_from_slice(app);
    let a = Advert::parse(&payload).unwrap();
    assert_eq!((a.timestamp, a.app_data), (ts, &app[..]));
    assert_eq!(a.verify(), Ok(()));
    for i in 0..payload.len() {
        let mut bad = payload.clone();
        bad[i] ^= 1;
        assert!(Advert::parse(&bad).map_or(true, |a| a.verify().is_err()), "byte {i}");
    }
    assert_eq!(Advert::parse(&payload[..99]), Err(AdvertError::Short));
    // app data past 32 bytes is cut, and what is signed is the cut data
    let mut long = payload.clone();
    long.extend_from_slice(&[0xEE; 40]);
    assert_eq!(Advert::parse(&long).unwrap().app_data.len(), MAX_ADVERT_DATA_SIZE);
}

proptest! {
    #[test]
    fn any_bytes_parse_or_refuse_and_what_parses_writes_back_as_given(raw in proptest::collection::vec(any::<u8>(), 0..300)) {
        if let Ok(p) = Packet::read_from(&raw) {
            let mut out = [0u8; 300];
            let n = p.write_to(&mut out).unwrap();
            prop_assert_eq!(&out[..n], &raw[..]);
        }
    }

    #[test]
    fn a_sealed_group_datagram_opens_to_what_was_sealed(
        key in any::<[u8; 16]>(), ty in any::<u16>(), blob in proptest::collection::vec(any::<u8>(), 0..=MAX_GROUP_DATA_LENGTH)) {
        let ch = Channel::from_key16(&key);
        let mut payload = [0u8; 184];
        let n = ch.seal_data(&mut payload, ty, &blob).unwrap();
        prop_assert!(n <= 184);
        let mut buf = [0u8; 184];
        let (t, b) = ch.open_data(&mut buf, &payload[..n]).unwrap();
        prop_assert_eq!((t, b), (ty, &blob[..]));
    }

    #[test]
    fn arbitrary_payloads_never_panic_a_channel(key in any::<[u8; 32]>(), payload in proptest::collection::vec(any::<u8>(), 0..200)) {
        let ch = Channel::from_key32(&key);
        let mut buf = [0u8; 200];
        let _ = ch.open_data(&mut buf, &payload);
        let _ = Advert::parse(&payload).map(|a| a.verify());
    }
}

/// The payload the generator (`gen_scope.cpp`) gave a scope case: `i * 7 + 3 + region` for each byte.
fn scope_payload(len: usize, region: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7).wrapping_add(3 + region)).collect()
}

#[test]
fn the_scope_keys_and_transport_codes_are_the_firmwares() {
    let regions = [("a", "nl-hhw-badgetest", 0u8), ("b", "badgetest", 1)];
    let cases =
        [("grp", TYPE_GRP_TXT, 21usize, false), ("txt", TYPE_TXT_MSG, 40, false), ("adv", TYPE_ADVERT, 105, true)];
    for (tag, name, r) in regions {
        let key = ScopeKey::from_name(name);
        assert_eq!(key.as_bytes().to_vec(), v(&format!("scope_{tag}_key")), "{name}");
        // the leading # is optional: it is the same region
        assert_eq!(key, ScopeKey::from_name(&format!("#{name}")));
        for (ct, ty, len, zero_hop) in cases {
            let payload = scope_payload(len, r);
            let code = key.code(ty, &payload);
            assert_eq!(code.to_le_bytes().to_vec(), v(&format!("scope_{tag}_{ct}_code")), "{name} {ct}");
            let p = Packet::new(ty << 2, 0, &[], &payload).unwrap();
            let p = if zero_hop { p.into_scoped_zero_hop(&key) } else { p.into_scoped_flood(&key) };
            let mut out = [0u8; 255];
            let n = p.write_to(&mut out).unwrap();
            assert_eq!(out[..n].to_vec(), v(&format!("scope_{tag}_{ct}_raw")), "{name} {ct}");
        }
    }
}

#[test]
fn another_region_or_payload_gives_another_code_and_the_scoped_packet_reads_back() {
    let (a, b) = (ScopeKey::from_name("nl-hhw-badgetest"), ScopeKey::from_name("nl-hhw"));
    assert_ne!(a, b);
    assert_ne!(a.code(TYPE_GRP_TXT, b"x"), b.code(TYPE_GRP_TXT, b"x"));
    assert_ne!(a.code(TYPE_GRP_TXT, b"x"), a.code(TYPE_TXT_MSG, b"x"));
    assert_ne!(a.code(TYPE_GRP_TXT, b"x"), a.code(TYPE_GRP_TXT, b"y"));
    let p = Packet::new(TYPE_GRP_TXT << 2 | ROUTE_FLOOD, 0, &[], b"payload").unwrap().into_scoped_flood(&a);
    assert!(p.has_transport_codes() && p.is_flood() && p.path_len == 0);
    let mut out = [0u8; 255];
    let n = p.write_to(&mut out).unwrap();
    assert_eq!(Packet::read_from(&out[..n]).unwrap(), p);
}

#[test]
fn zero_hop_and_unscoped_routes_are_the_firmwares() {
    let adv = || Packet::new(TYPE_ADVERT << 2 | ROUTE_FLOOD, 0, &[], &[1, 2, 3]).unwrap();
    let z = adv().into_zero_hop();
    assert!(z.is_direct() && !z.has_transport_codes() && z.path_len == 0 && z.payload_type() == TYPE_ADVERT);
    let f = z.into_flood();
    assert!(f.is_flood() && !f.has_transport_codes());
    let s = adv().into_scoped_zero_hop(&ScopeKey::from_name("x"));
    assert!(s.is_direct() && s.has_transport_codes() && s.path_len == 0);
}

#[test]
fn a_trace_out_and_back_is_the_firmwares_bytes() {
    let out = trace::build(0x1122_3344, 0x5566_7788, 0, &[0xA1, 0xB2, 0xC3]).unwrap();
    let mut raw = [0u8; 255];
    let n = out.write_to(&mut raw).unwrap();
    assert_eq!(raw[..n].to_vec(), v("trace_out_raw"));
    assert!(trace::returned(&out).is_none(), "not back: no hop has measured anything");
    // what the firmware wrote after two hops: not back yet, three hashes on the route
    let two = Packet::read_from(&v("trace_back_raw")).unwrap();
    assert!(two.is_direct() && two.path_len == 2 && trace::returned(&two).is_none());
    assert_eq!(two.path(), &[25, 0xf2][..], "SNRs in quarter dB: +6.25 and -3.5 dB");
    // a route of two hashes with those two SNRs is a trace that is back
    let two_hop = {
        let p = trace::build(1, 2, 0, &[0xA1, 0xB2]).unwrap();
        Packet::new(p.header, 2, &[25, (-14i8) as u8], p.payload()).unwrap()
    };
    let (t, snr) = trace::returned(&two_hop).unwrap();
    assert_eq!((t.tag, t.auth, t.hops(), t.hop(1)), (1, 2, 2, Some(&[0xB2][..])));
    assert_eq!(snr.collect::<Vec<_>>(), [25, -14]);
}

#[test]
fn trace_payloads_are_parsed_strictly() {
    assert_eq!(Trace::parse(&[0; 8]), Err(TraceError::Malformed));
    // flags 1: two bytes per hash, so three bytes of route is not a whole number of hashes
    let mut p = vec![0u8; 8];
    p.extend([1, 0xAA, 0xBB, 0xCC]);
    assert_eq!(Trace::parse(&p), Err(TraceError::Malformed));
    p.push(0xDD);
    let t = Trace::parse(&p).unwrap();
    assert_eq!((t.hash_size(), t.hops(), t.hop(1)), (2, 2, Some(&[0xCC, 0xDD][..])));
    assert!(trace::build(0, 0, 0, &[0u8; 200]).is_err());
    assert!(trace::returned(&Packet::new(TYPE_ACK << 2 | ROUTE_DIRECT, 0, &[], &[1; 9]).unwrap()).is_none());
}

// ---- remote admin: what the firmware's repeater and client put on air ----

mod admin_vectors {
    use super::*;
    use meshcore_proto::admin::*;
    use meshcore_proto::MAX_PACKET_PAYLOAD;

    fn key(name: &str) -> [u8; 32] {
        v(name).try_into().unwrap()
    }

    fn payload(f: impl FnOnce(&mut [u8; MAX_PACKET_PAYLOAD]) -> usize) -> Vec<u8> {
        let mut out = [0u8; MAX_PACKET_PAYLOAD];
        let n = f(&mut out);
        out[..n].to_vec()
    }

    #[test]
    fn a_login_equals_what_the_firmware_sends_and_opens_to_its_password() {
        let (secret, mine, theirs) = (key("admin_secret"), key("admin_mine"), key("admin_theirs"));
        let mut plain = [0u8; 32];
        let n = login_plain(&mut plain, 0x6543_2100, "hunter2").unwrap();
        let sent = payload(|o| seal_anon(o, &secret, &mine, &theirs, &plain[..n]).unwrap());
        assert_eq!(sent, v("admin_login_anon"));
        // the repeater's side: the sender's whole key is in the packet, the plaintext is timestamp and password
        let (dest, from, _) = parse_anon(&sent).unwrap();
        assert_eq!((dest, from), (theirs[0], mine));
        let mut out = [0u8; 64];
        let m = open_anon(&mut out, &secret, &sent).unwrap();
        assert_eq!(&out[..8], &[0x00, 0x21, 0x43, 0x65, b'h', b'u', b'n', b't']);
        assert!(out[..m].starts_with(b"\x00\x21\x43\x65hunter2") && out[11..m].iter().all(|&b| b == 0));
        // a blank password is the timestamp alone
        let n = login_plain(&mut plain, 0x6543_2101, "").unwrap();
        assert_eq!(
            payload(|o| seal_anon(o, &secret, &mine, &theirs, &plain[..n]).unwrap()),
            v("admin_login_blank_anon")
        );
        // another secret does not open it
        let mut wrong = secret;
        wrong[0] ^= 1;
        assert_eq!(open_anon(&mut out, &wrong, &sent), Err(AdminError::BadMac));
    }

    #[test]
    fn a_password_is_cut_where_the_firmware_cuts_it() {
        let mut out = [0u8; 32];
        let n = login_plain(&mut out, 1, "0123456789abcdefXYZ").unwrap();
        assert_eq!(&out[4..n], b"0123456789abcde");
        let n = login_plain(&mut out, 1, "ab\0cd").unwrap();
        assert_eq!(&out[4..n], b"ab", "a NUL ends the string the repeater reads");
        assert_eq!(login_plain(&mut out[..6], 1, "abc"), Err(AdminError::NoRoom));
    }

    #[test]
    fn requests_equal_what_the_firmware_builds() {
        let (secret, mine, theirs) = (key("admin_secret"), key("admin_mine"), key("admin_theirs"));
        let mut plain = [0u8; 13];
        request_plain(&mut plain, 0x1122_3344, REQ_GET_STATUS, [0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(payload(|o| seal_peer(o, &secret, &mine, &theirs, &plain).unwrap()), v("admin_req_status"));
        request_plain(&mut plain, 0x1122_3344, REQ_GET_TELEMETRY, [0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(payload(|o| seal_peer(o, &secret, &mine, &theirs, &plain).unwrap()), v("admin_req_telemetry"));
        let mut n = [0u8; 15];
        neighbours_request_plain(&mut n, 0x5566_7788, 8, 2, Order::StrongestFirst, 4, [1, 2, 3, 4]);
        assert_eq!(payload(|o| seal_peer(o, &secret, &mine, &theirs, &n).unwrap()), v("admin_req_neighbours"));
        // the hashes are who it is for and who sent it
        assert_eq!(peer_hashes(&v("admin_req_status")), Some((theirs[0], mine[0])));
    }

    #[test]
    fn the_login_answer_the_firmware_wrote_is_read_and_a_refusal_is_not_an_answer() {
        let (secret, mine, theirs) = (key("admin_secret"), key("admin_mine"), key("admin_theirs"));
        let plain = v("admin_resp_login_plain");
        let sealed = payload(|o| seal_peer(o, &secret, &theirs, &mine, &plain).unwrap());
        assert_eq!(sealed, v("admin_resp_login"));
        let mut out = [0u8; 64];
        let n = open_peer(&mut out, &secret, &sealed).unwrap();
        let r = Response::parse(&out[..n]).unwrap();
        assert_eq!(r.tag, 0x6543_2200, "a login's tag is the repeater's clock");
        assert_eq!(
            LoginReply::parse(r.body).unwrap(),
            LoginReply { is_admin: true, permissions: 3, firmware_level: 2 }
        );
        assert_eq!(LoginReply::parse(&[1, 0, 0, 0, 0, 0, 0, 0]), Err(AdminError::Malformed));
        assert_eq!(LoginReply::parse(&[0, 0, 0]), Err(AdminError::Short));
        // a guest: not admin, older firmware without the level
        assert_eq!(
            LoginReply::parse(&[0, 0, 0, 0, 1, 2, 3, 4]).unwrap(),
            LoginReply { is_admin: false, permissions: 0, firmware_level: 0 }
        );
    }

    #[test]
    fn the_statistics_the_firmware_wrote_are_read_field_by_field() {
        let (secret, mine, theirs) = (key("admin_secret"), key("admin_mine"), key("admin_theirs"));
        assert_eq!(v("admin_stats_size"), [STATS_LEN as u8]);
        let plain = v("admin_resp_status_plain");
        assert_eq!(payload(|o| seal_peer(o, &secret, &theirs, &mine, &plain).unwrap()), v("admin_resp_status"));
        let mut out = [0u8; 128];
        let n = open_peer(&mut out, &secret, &v("admin_resp_status")).unwrap();
        let r = Response::parse(&out[..n]).unwrap();
        assert_eq!(r.tag, 0x1122_3344);
        let s = Stats::parse(r.body).unwrap();
        assert_eq!(
            (s.battery_mv, s.tx_queue, s.noise_floor_dbm, s.last_rssi_dbm, s.packets_recv, s.packets_sent),
            (4012, 3, -118, -97, 1234, 567)
        );
        assert_eq!((s.air_time_s, s.uptime_s, s.sent_flood, s.sent_direct), (890, 86400 * 3 + 5, 11, 22));
        assert_eq!((s.recv_flood, s.recv_direct, s.err_events, s.last_snr_q4), (33, 44, 5, -14));
        assert_eq!((s.direct_dups, s.flood_dups, s.rx_air_time_s, s.recv_errors), (6, 7, 8000, 99));
        assert_eq!(Stats::parse(&r.body[..STATS_LEN - 1]), Err(AdminError::Short));
    }

    #[test]
    fn the_neighbour_list_the_firmware_wrote_is_read_with_its_prefix_length() {
        let plain = v("admin_resp_neighbours_plain");
        let r = Response::parse(&plain).unwrap();
        assert_eq!(r.tag, 0x5566_7788);
        let n = Neighbours::parse(r.body, 4).unwrap();
        assert_eq!((n.total, n.count), (5, 2));
        let list: Vec<_> = n.iter().map(|e| (e.prefix.to_vec(), e.heard_s_ago, e.snr_q4)).collect();
        assert_eq!(list, [(vec![0x10, 0x11, 0x12, 0x13], 30, 26), (vec![0x20, 0x21, 0x22, 0x23], 630, -22)]);
        // the wrong prefix length reads garbage or refuses, but never past the data
        assert_eq!(Neighbours::parse(r.body, 32), Err(AdminError::Malformed));
        assert!(Neighbours::parse(&r.body[..3], 4).is_err());
        assert_eq!(Neighbours::parse(&[0, 0, 0, 0], 4).unwrap().iter().count(), 0);
    }

    #[test]
    fn the_telemetry_the_cayenne_library_wrote_is_read_and_padding_ends_it() {
        let plain = v("admin_resp_telemetry_plain");
        let r = Response::parse(&plain).unwrap();
        assert_eq!(r.tag, 0x1122_3344);
        let got: Vec<_> = telemetry(r.body).map(|x| (x.channel, x.value)).collect();
        assert_eq!(
            got,
            [
                (1, Value::VoltageMv(4010)),
                (1, Value::TemperatureDeci(215)),
                (2, Value::HumidityHalfPercent(91)),
                (2, Value::PressureDeciHpa(10132)),
                (3, Value::Gps { lat_e4: 526_321, lon_e4: 48_212, alt_cm: 350 }),
                (4, Value::Luminosity(1234)),
            ]
        );
        // the cipher pads with zeros: they end the list instead of reading as a digital input
        let mut padded = r.body.to_vec();
        padded.extend([0; 7]);
        assert_eq!(telemetry(&padded).count(), 6);
        // a negative temperature, a type this reader skips by size, one it cannot size
        let t: Vec<_> = telemetry(&[1, 103, 0xFF, 0x38, 5, 117, 0x01, 0x02, 9, 250, 1, 2]).collect();
        assert_eq!(
            t,
            [
                Reading { channel: 1, value: Value::TemperatureDeci(-200) },
                Reading { channel: 5, value: Value::Other { lpp_type: 117, data: &[1, 2] } },
            ]
        );
        // cut in the middle of a value
        assert_eq!(telemetry(&[1, 116, 1]).count(), 0);
    }

    #[test]
    fn requests_too_long_for_a_packet_are_refused() {
        let mut out = [0u8; MAX_PACKET_PAYLOAD];
        let k = [1u8; 32];
        assert_eq!(seal_peer(&mut out, &k, &k, &k, &[0; MAX_PACKET_PAYLOAD]), Err(AdminError::TooLong));
        assert_eq!(seal_anon(&mut out, &k, &k, &k, &[0; MAX_PACKET_PAYLOAD - 40]), Err(AdminError::TooLong));
        assert_eq!(open_peer(&mut [0u8; 64], &k, &[1]), Err(AdminError::Short));
        assert_eq!(parse_anon(&[1; 20]), Err(AdminError::Short));
    }
}

#[test]
fn a_trace_is_back_by_the_hops_counted_not_by_the_raw_path_length_byte() {
    let route = [0xA1, 0xB2];
    let out = trace::build(7, 0, 0, &route).unwrap();
    // size bits set (hash size 2 above a count of 1): raw 0x41 is 65, but one hop is measured and two are needed
    let one = Packet::new(out.header, 0x41, &[10, 11], out.payload()).unwrap();
    assert_eq!(one.path_len, 0x41);
    assert!(trace::returned(&one).is_none(), "one SNR of two hops is not back");
    // two hops counted with the size bits set: back, and only the two counted SNRs are read (the path holds 4 bytes)
    let two = Packet::new(out.header, 0x42, &[10, 11, 12, 13], out.payload()).unwrap();
    let (t, snr) = trace::returned(&two).unwrap();
    assert_eq!(t.hops(), 2);
    assert_eq!(snr.collect::<Vec<_>>(), [10, 11]);
}
