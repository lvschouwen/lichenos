extern crate std;
use super::*;
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use std::vec::Vec;

fn hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pk(kp: &KeyPair) -> FirmwareKey {
    FirmwareKey(*kp.pk)
}

struct Spec {
    key_id: u8,
    link: u16,
    version: u32,
    min: u32,
}

const P4: Image = Image { len: 1000, sha256: [1; 32] };
const C6: Image = Image { len: 2000, sha256: [2; 32] };
const STAGE: Image = Image { len: 300, sha256: [3; 32] };

fn manifest(s: &Spec) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(b"LSUM");
    m.push(1);
    m.push(s.key_id);
    m.extend_from_slice(&s.link.to_le_bytes());
    m.extend_from_slice(&s.version.to_le_bytes());
    m.extend_from_slice(&s.min.to_le_bytes());
    for i in [P4, C6, STAGE] {
        m.extend_from_slice(&i.len.to_le_bytes());
        m.extend_from_slice(&i.sha256);
    }
    assert_eq!(m.len(), MANIFEST_LEN);
    m
}

fn sign(kp: &KeyPair, m: &[u8]) -> Vec<u8> {
    let mut buf = [0u8; crate::sigdomain::MSG_MAX];
    let tagged = crate::sigdomain::tagged(Domain::Firmware, m, &mut buf).unwrap();
    kp.sk.sign(tagged, None).to_vec()
}

fn keys() -> TrustedKeys {
    [Some(pk(&pair(1))), Some(pk(&pair(2)))]
}

const OK: Spec = Spec { key_id: 0, link: 3, version: 10, min: 0 };

#[test]
fn rfc8032_known_answers() {
    // RFC 8032 section 7.1, tests 1 and 2: the signer side (seed -> public key -> signature) and the verifier.
    let cases = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
    ];
    for (seed, public, msg, sig) in cases {
        let seed: [u8; 32] = hex(seed).try_into().unwrap();
        let kp = KeyPair::from_seed(Seed::new(seed));
        assert_eq!(&kp.pk[..], &hex(public)[..]);
        assert_eq!(kp.sk.sign(hex(msg), None).to_vec(), hex(sig));
        let pk = PublicKey::from_slice(&hex(public)).unwrap();
        assert!(pk.verify(hex(msg), &Signature::from_slice(&hex(sig)).unwrap()).is_ok());
    }
}

#[test]
fn a_valid_manifest_verifies_and_yields_its_hashes() {
    let m = manifest(&OK);
    let v = verify(&m, &sign(&pair(1), &m), &keys(), 7).unwrap();
    assert_eq!((v.key_id(), v.link_major(), v.version()), (0, 3, 10));
    assert_eq!(v.p4_expect(), Expect { len: 1000, sha256: [1; 32] });
    assert_eq!((v.c6(), v.stage()), (C6, STAGE));
}

#[test]
fn both_key_slots_verify_and_a_rotation_drops_one() {
    for (id, seed) in [(0u8, 1u8), (1, 2)] {
        let m = manifest(&Spec { key_id: id, ..OK });
        assert!(verify(&m, &sign(&pair(seed), &m), &keys(), 0).is_ok(), "slot {id}");
    }
    // key 1 retired: its slot is empty, a manifest naming it is refused
    let m = manifest(&Spec { key_id: 1, ..OK });
    let s = sign(&pair(2), &m);
    assert_eq!(verify(&m, &s, &[Some(pk(&pair(1))), None], 0), Err(Error::UnknownKey));
}

#[test]
fn a_signature_from_the_other_slots_key_is_refused() {
    // signed by key 2 but naming key 0: the key id is covered by the signature and picks the verifier
    let m = manifest(&OK);
    assert_eq!(verify(&m, &sign(&pair(2), &m), &keys(), 0), Err(Error::BadSignature));
}

#[test]
fn a_wrong_key_is_refused() {
    let m = manifest(&OK);
    assert_eq!(verify(&m, &sign(&pair(9), &m), &keys(), 0), Err(Error::BadSignature));
}

#[test]
fn a_flipped_bit_anywhere_is_refused() {
    let m = manifest(&OK);
    let s = sign(&pair(1), &m);
    for i in 0..MANIFEST_LEN {
        let mut bad = m.clone();
        bad[i] ^= 1;
        let r = verify(&bad, &s, &keys(), 0);
        assert!(r.is_err(), "byte {i}");
    }
    for i in 0..SIG_LEN {
        let mut bad = s.clone();
        bad[i] ^= 0x80;
        assert!(verify(&m, &bad, &keys(), 0).is_err(), "sig byte {i}");
    }
}

#[test]
fn truncated_and_extended_input_is_refused() {
    let m = manifest(&OK);
    let s = sign(&pair(1), &m);
    for n in [0, 1, 4, MANIFEST_LEN - 1] {
        assert_eq!(verify(&m[..n], &s, &keys(), 0), Err(Error::Length));
    }
    let mut long = m.clone();
    long.push(0);
    assert_eq!(verify(&long, &s, &keys(), 0), Err(Error::Length));
    assert_eq!(verify(&m, &s[..63], &keys(), 0), Err(Error::Length));
    assert_eq!(verify_signed(&[], &keys(), 0), Err(Error::Length));
}

#[test]
fn magic_format_and_key_id_are_checked() {
    let kp = pair(1);
    let mut m = manifest(&OK);
    m[0] = b'X';
    assert_eq!(verify(&m, &sign(&kp, &m), &keys(), 0), Err(Error::Format));
    let mut m = manifest(&OK);
    m[4] = 2;
    assert_eq!(verify(&m, &sign(&kp, &m), &keys(), 0), Err(Error::Format));
    let m = manifest(&Spec { key_id: 2, ..OK });
    assert_eq!(verify(&m, &sign(&kp, &m), &keys(), 0), Err(Error::UnknownKey));
}

#[test]
fn an_empty_slot_or_an_all_zero_key_never_verifies() {
    let m = manifest(&OK);
    let s = sign(&pair(1), &m);
    assert_eq!(verify(&m, &s, &[None, None], 0), Err(Error::UnknownKey));
    // a degenerate key (the identity point) must not accept a forged all-zero signature
    let zero = [Some(FirmwareKey([0u8; 32])), None];
    assert!(verify(&m, &[0u8; 64], &zero, 0).is_err());
    assert!(verify(&m, &s, &zero, 0).is_err());
}

#[test]
fn an_older_version_is_a_rollback_and_the_same_or_newer_is_not() {
    let m = manifest(&Spec { min: 5, ..OK }); // version 10, min 5
    let s = sign(&pair(1), &m);
    assert_eq!(verify(&m, &s, &keys(), 11), Err(Error::Rollback));
    assert!(verify(&m, &s, &keys(), 10).is_ok());
    assert!(verify(&m, &s, &keys(), 5).is_ok());
    assert_eq!(verify(&m, &s, &keys(), 4), Err(Error::TooOld));
}

#[test]
fn the_signed_hashes_gate_the_bytes() {
    let m = manifest(&OK);
    let v = verify(&m, &sign(&pair(1), &m), &keys(), 0).unwrap();
    assert_eq!(v.c6().matches(2000, &[2; 32]), Ok(()));
    assert_eq!(v.c6().matches(2000, &[9; 32]), Err(Error::HashMismatch));
    assert_eq!(v.c6().matches(2001, &[2; 32]), Err(Error::HashMismatch));
    let data = [7u8; 300];
    let want = Image { len: 300, sha256: Sha256::digest(data).into() };
    let mut c = ImageCheck::new(want);
    c.update(&data[..100]);
    c.update(&data[100..]);
    assert_eq!(c.finish(), Ok(()));
    let mut c = ImageCheck::new(want);
    c.update(&data[..299]);
    assert_eq!(c.finish(), Err(Error::HashMismatch));
    let mut tampered = data;
    tampered[5] ^= 1;
    let mut c = ImageCheck::new(want);
    c.update(&tampered);
    assert_eq!(c.finish(), Err(Error::HashMismatch));
}

#[test]
fn gathered_chunks_verify_once() {
    let m = manifest(&OK);
    let mut all = m.clone();
    all.extend(sign(&pair(1), &m));
    let mut g = Gather::new();
    for c in all.chunks(40) {
        g.push(c).unwrap();
    }
    assert_eq!(g.len(), SIGNED_LEN);
    assert!(g.take_verified(&keys(), 0).is_ok());
    // one start per signed manifest
    assert!(g.is_empty());
    assert_eq!(g.take_verified(&keys(), 0), Err(Error::Length));
    // too much drops what was gathered
    g.push(&all).unwrap();
    assert_eq!(g.push(&[0]), Err(Error::Length));
    assert!(g.is_empty());
    // too little
    g.push(&all[..SIGNED_LEN - 1]).unwrap();
    assert_eq!(g.take_verified(&keys(), 0), Err(Error::Length));
}

#[test]
fn the_python_signer_output_verifies() {
    // tools/sign_update.py (key id 1, version 3, min 2, link 4; p4 = "a"*10, c6 = "b"*20, stage = "c"*5): the host tool
    // and this verifier agree on the domain tag and the layout byte for byte.
    let signed = hex(
        "4c53554d0101040003000000020000000a000000bf2cb58a68f684d95a3b78ef8f661c9a4e5b09e82cc8f9cc88cce90528caeb2714000000efbe42620ff99f5929a6316de76740a3a55aa641f6e69538c83995156933d7d0050000006304fbfe2b22557c34c42a70056616786a733b3d09fb326308c813d6ab712ec08ddc9bb5098076a9056574e7b2c645180c3c351d4fc951b241cc852c7438465d972ac1deccca5ed214a23df84ad58b8e931f906d0b80a685cc0c3d6005a2100f",
    );
    let mut pk = [0u8; 32];
    pk.copy_from_slice(&hex("3ee2a8a7283cb2fd728943daa127ef09e483071a8b4bc699ba4522f09b14cfde"));
    let keys = [None, Some(FirmwareKey(pk))];
    let v = verify_signed(&signed, &keys, 2).unwrap();
    assert_eq!((v.key_id(), v.link_major(), v.version()), (1, 4, 3));
    assert_eq!(v.p4_expect(), Expect { len: 10, sha256: Sha256::digest([b'a'; 10]).into() });
    assert_eq!(v.c6(), Image { len: 20, sha256: Sha256::digest([b'b'; 20]).into() });
    assert_eq!(v.stage(), Image { len: 5, sha256: Sha256::digest([b'c'; 5]).into() });
    assert_eq!(verify_signed(&signed, &keys, 1), Err(Error::TooOld));
}

#[test]
fn a_signature_of_another_domain_never_verifies() {
    // the same key signs the same bytes untagged and under the app domain: neither is a firmware signature
    let kp = pair(1);
    let m = manifest(&OK);
    assert_eq!(verify(&m, &*kp.sk.sign(&m, None), &keys(), 0), Err(Error::BadSignature));
    let mut buf = [0u8; crate::sigdomain::MSG_MAX];
    let app = crate::sigdomain::tagged(Domain::App, &m, &mut buf).unwrap();
    assert_eq!(verify(&m, &*kp.sk.sign(app, None), &keys(), 0), Err(Error::BadSignature));
}

/// The group order L, little endian.
const L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

fn add_l(s: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut carry = 0u16;
    for i in 0..32 {
        let v = u16::from(s[i]) + u16::from(L[i]) + carry;
        out[i] = v as u8;
        carry = v >> 8;
    }
    out
}

#[test]
fn a_non_canonical_s_is_refused() {
    // S + L verifies the same equation (L is the group order) but is a second encoding of one signature: strict
    // verification refuses it, so a signature cannot be re-encoded into another valid blob
    let m = manifest(&OK);
    let good = sign(&pair(1), &m);
    assert!(verify(&m, &good, &keys(), 0).is_ok());
    let mut bad = good.clone();
    bad[32..].copy_from_slice(&add_l(&good[32..]));
    assert_eq!(verify(&m, &bad, &keys(), 0), Err(Error::BadSignature));
}

#[test]
fn a_small_order_key_never_verifies_a_forgery() {
    // the identity point as the key with R = identity and S = 0 satisfies the equation for every message under a lax
    // verifier; so do the other low-order points. A trusted slot holding one must still verify nothing.
    let m = manifest(&OK);
    let mut identity = [0u8; 32];
    identity[0] = 1;
    // y = -1 (order 2) and the order-4 point (y = 0)
    let mut minus_one = [0xffu8; 32];
    minus_one[0] = 0xec;
    minus_one[31] = 0x7f;
    let order4 = [0u8; 32];
    for point in [identity, minus_one, order4] {
        let mut forged = [0u8; 64];
        forged[..32].copy_from_slice(&point);
        let keys: TrustedKeys = [Some(FirmwareKey(point)), None];
        assert!(verify(&m, &forged, &keys, 0).is_err(), "low-order key {point:02x?}");
    }
}

#[test]
fn a_stream_in_order_matches_and_any_repeat_or_gap_poisons_it() {
    let data: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
    let want = Image { len: 300, sha256: Sha256::digest(&data).into() };
    let run = |blocks: &[(u32, &[u8])]| {
        let mut c = StreamCheck::new(want);
        for (o, b) in blocks {
            c.feed(*o, b);
        }
        c.finish()
    };
    assert_eq!(run(&[(0, &data[..100]), (100, &data[100..])]), Ok(()));
    // a retried block (even with the same bytes), a gap, a block out of order: all fail
    assert_eq!(run(&[(0, &data[..100]), (0, &data[..100]), (100, &data[100..])]), Err(Error::HashMismatch));
    assert_eq!(run(&[(0, &data[..100]), (150, &data[150..])]), Err(Error::HashMismatch));
    assert_eq!(run(&[(100, &data[100..]), (0, &data[..100])]), Err(Error::HashMismatch));
    // different bytes under a repeated offset do not slip in
    let mut other = data[..100].to_vec();
    other[3] ^= 1;
    assert_eq!(run(&[(0, &data[..100]), (0, &other), (100, &data[100..])]), Err(Error::HashMismatch));
    // short, and once poisoned always poisoned
    assert_eq!(run(&[(0, &data[..100])]), Err(Error::HashMismatch));
}

#[test]
fn the_version_record_is_found_once_across_any_chunking() {
    let mut img: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
    img.splice(400..400, version_record(7));
    assert_eq!(find_version(&img), Ok(7));
    for size in [1, 5, 23, 24, 25, 100, 399, 1024] {
        let mut s = VersionScan::new();
        for c in img.chunks(size) {
            s.feed(c);
        }
        assert_eq!(s.finish(), Ok(7), "chunks of {size}");
    }
    // none, a stray tag without the complement, and two records (even equal ones)
    assert_eq!(find_version(&[0u8; 100]), Err(VersionError::None));
    let mut stray = Vec::from(&version_record(7)[..16]);
    stray.extend_from_slice(&[1; 8]);
    assert_eq!(find_version(&stray), Err(VersionError::None));
    let mut two = img.clone();
    two.extend(version_record(7));
    assert_eq!(find_version(&two), Err(VersionError::Ambiguous));
    let mut two = img.clone();
    two.extend(version_record(8));
    assert_eq!(find_version(&two), Err(VersionError::Ambiguous));
    assert_eq!(version_record(IMAGE_VERSION)[16..20], IMAGE_VERSION.to_le_bytes());
}

#[test]
fn the_signed_version_must_be_the_compiled_one() {
    let m = manifest(&OK); // version 10
    let v = verify(&m, &sign(&pair(1), &m), &keys(), 0).unwrap();
    assert_eq!(v.check_image_version(10), Ok(()));
    // an image compiled as 1 signed as 10 would accept any older manifest once installed
    assert_eq!(v.check_image_version(1), Err(Error::VersionMismatch));
}

// ---- where the keys come from (#886) ----

/// Whether a manifest signed by `seed` for slot `id` verifies under `keys`.
fn accepts(keys: &TrustedKeys, id: u8, seed: u8) -> Result<(), Error> {
    let m = manifest(&Spec { key_id: id, ..OK });
    verify(&m, &sign(&pair(seed), &m), keys, 0).map(|_| ())
}

#[test]
fn the_stages_keys_verify_and_no_record_verifies_nothing() {
    let (a, b) = (*pair(1).pk, *pair(2).pk);
    let both = trusted([Some(&a), Some(&b)], &[], None);
    assert_eq!((accepts(&both, 0, 1), accepts(&both, 1, 2)), (Ok(()), Ok(())));
    assert_eq!(accepts(&both, 1, 1), Err(Error::BadSignature), "each key in its own slot only");
    let keys = trusted([None, None], &[], None);
    assert_eq!(keys, [None, None]);
    assert_eq!((accepts(&keys, 0, 1), accepts(&keys, 1, 2)), (Err(Error::UnknownKey), Err(Error::UnknownKey)));
}

#[test]
fn a_refused_key_verifies_nothing_in_either_slot_and_the_other_goes_on() {
    let (a, b) = (*pair(1).pk, *pair(2).pk);
    let refused = [pk(&pair(9)), pk(&pair(1))];
    let first = trusted([Some(&a), Some(&b)], &refused, None);
    assert_eq!((accepts(&first, 0, 1), accepts(&first, 1, 2)), (Err(Error::UnknownKey), Ok(())));
    let second = trusted([Some(&b), Some(&a)], &refused, None);
    assert_eq!((accepts(&second, 0, 2), accepts(&second, 1, 1)), (Ok(()), Err(Error::UnknownKey)));
    // the whole key counts: one that differs in its last byte is another key
    let mut near = a;
    near[31] ^= 1;
    assert_eq!(trusted([Some(&a), None], &[FirmwareKey(near)], None), [Some(FirmwareKey(a)), None]);
}

#[test]
fn the_development_key_has_slot_1_whatever_the_stage_and_the_list_say() {
    let (a, b, dev) = (*pair(1).pk, *pair(2).pk, pk(&pair(3)));
    for stage in [[None, None], [Some(&a), Some(&b)], [Some(&a), Some(&[0; 32])]] {
        for refused in [&[][..], &[dev], &[FirmwareKey(b)]] {
            let keys = trusted(stage, refused, Some(dev));
            assert_eq!(accepts(&keys, 1, 3), Ok(()));
            assert_eq!(accepts(&keys, 1, 2), Err(Error::BadSignature));
        }
    }
    assert_eq!(accepts(&trusted([Some(&a), Some(&b)], &[], Some(dev)), 0, 1), Ok(()));
}

#[test]
fn an_unusable_stage_key_makes_the_whole_record_damaged() {
    let a = *pair(1).pk;
    let mut order2 = [0xff; 32]; // y = -1
    (order2[0], order2[31]) = (0xec, 0x7f);
    let mut neutral = [0; 32]; // y = 1
    neutral[0] = 1;
    let mut off_curve = [0; 32];
    off_curve[0] = 2;
    for bad in [[0; 32], neutral, order2, off_curve, [0xff; 32]] {
        assert_eq!(trusted([Some(&a), Some(&bad)], &[], None), [None, None], "{bad:02x?}");
        assert_eq!(trusted([Some(&bad), Some(&a)], &[], None), [None, None], "{bad:02x?}");
    }
}

#[test]
fn a_key_constant_is_written_as_its_hex_digits() {
    const K: FirmwareKey = FirmwareKey::hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
    assert_eq!(K.0[..], hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")[..]);
    for bad in ["", "d75a", "D75A980182B10AB7D54BFED3C964073A0EE172F3DAA62325AF021A68F707511A"] {
        assert!(std::panic::catch_unwind(|| FirmwareKey::hex(bad)).is_err(), "{bad}");
    }
}
