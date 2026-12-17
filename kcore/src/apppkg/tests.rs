extern crate std;
use super::*;
use crate::sigdomain::FirmwareKey;
use ed25519_compact::{KeyPair, Seed};
use std::vec::Vec;

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pubkey(kp: &KeyPair) -> PublisherKey {
    PublisherKey(*kp.pk)
}

const ELF: &[u8] = b"\x7fELF not really, but bytes";

fn manifest_for<'a>(kp: &KeyPair, elf: &[u8], name: &'a str) -> PkgManifest<'a> {
    PkgManifest {
        publisher: publisher_id(&pubkey(kp)),
        key: pubkey(kp),
        min_abi: 2,
        elf_len: elf.len() as u32,
        elf_sha256: Sha256::digest(elf).into(),
        name,
        version: "1.2.0",
        title: "Hello app",
        icon: &[0xAA; 128],
    }
}

fn sign_in(domain: Domain, kp: &KeyPair, m: &[u8]) -> [u8; 64] {
    let mut buf = [0u8; MSG_MAX];
    *kp.sk.sign(sigdomain::tagged(domain, m, &mut buf).unwrap(), None)
}

fn package_in(domain: Domain, kp: &KeyPair, m: &PkgManifest, elf: &[u8]) -> Vec<u8> {
    let mut b = [0u8; MANIFEST_MAX];
    let n = m.encode(&mut b).unwrap();
    let mut out = b[..n].to_vec();
    out.extend(sign_in(domain, kp, &b[..n]));
    out.extend(elf);
    out
}

fn package(kp: &KeyPair) -> Vec<u8> {
    package_in(Domain::App, kp, &manifest_for(kp, ELF, "hello"), ELF)
}

fn store(keys: &[&KeyPair]) -> TrustStore {
    let mut s = TrustStore::new();
    for k in keys {
        s.add(pubkey(k)).unwrap();
    }
    s
}

#[test]
fn a_package_from_a_trusted_publisher_verifies() {
    let kp = pair(1);
    let pkg = package(&kp);
    let v = verify_signature(&pkg, &store(&[&kp]), 2).unwrap();
    assert_eq!(v.elf(), ELF);
    let m = v.manifest();
    assert_eq!((m.name, m.version, m.title, m.min_abi), ("hello", "1.2.0", "Hello app", 2));
    assert_eq!(m.icon.len(), 128);
}

#[test]
fn several_trusted_publishers_each_verify() {
    let (a, b, c) = (pair(1), pair(2), pair(3));
    let s = store(&[&a, &b, &c]);
    for kp in [&a, &b, &c] {
        assert!(verify_signature(&package(kp), &s, 2).is_ok());
    }
    let stranger = pair(9);
    assert_eq!(verify_signature(&package(&stranger), &s, 2), Err(Error::UnknownPublisher));
}

#[test]
fn removing_a_publisher_revokes_its_packages() {
    let (a, b) = (pair(1), pair(2));
    let mut s = store(&[&a, &b]);
    assert!(s.remove(&publisher_id(&pubkey(&a))));
    assert_eq!(verify_signature(&package(&a), &s, 2), Err(Error::UnknownPublisher));
    assert!(verify_signature(&package(&b), &s, 2).is_ok());
    assert!(!s.remove(&publisher_id(&pubkey(&a))));
}

#[test]
fn a_package_naming_a_trusted_id_but_signed_by_another_key_is_refused() {
    let (a, evil) = (pair(1), pair(9));
    let m = manifest_for(&a, ELF, "hello"); // claims a's id
    let pkg = package_in(Domain::App, &evil, &m, ELF);
    assert_eq!(verify_signature(&pkg, &store(&[&a]), 2), Err(Error::BadSignature));
}

#[test]
fn a_flipped_bit_in_the_manifest_the_signature_or_the_elf_is_refused() {
    let kp = pair(1);
    let pkg = package(&kp);
    let s = store(&[&kp]);
    for i in 0..pkg.len() {
        let mut bad = pkg.clone();
        bad[i] ^= 1;
        assert!(verify_signature(&bad, &s, 2).is_err(), "byte {i}");
    }
}

#[test]
fn truncated_and_extended_packages_are_refused() {
    let kp = pair(1);
    let pkg = package(&kp);
    let s = store(&[&kp]);
    for n in [0, 3, 10, 60, pkg.len() - ELF.len() - 1, pkg.len() - ELF.len(), pkg.len() - 1] {
        assert!(verify_signature(&pkg[..n], &s, 2).is_err(), "cut at {n}");
    }
    let mut long = pkg.clone();
    long.push(0);
    assert_eq!(verify_signature(&long, &s, 2), Err(Error::HashMismatch));
}

#[test]
fn an_app_needing_a_newer_abi_is_refused() {
    let kp = pair(1);
    let pkg = package(&kp);
    assert_eq!(verify_signature(&pkg, &store(&[&kp]), 1), Err(Error::TooNew));
}

#[test]
fn an_empty_store_trusts_nobody() {
    assert_eq!(verify_signature(&package(&pair(1)), &TrustStore::new(), 2), Err(Error::UnknownPublisher));
}

#[test]
fn a_publisher_key_cannot_authorise_firmware_and_a_firmware_key_cannot_publish() {
    use crate::updsig;
    let kp = pair(1);
    // 1. the same key listed as a firmware key and as a publisher: its app-domain signature is no firmware signature.
    let mut m = Vec::new();
    m.extend_from_slice(b"LSUM");
    m.extend_from_slice(&[1, 0, 1, 0, 9, 0, 0, 0, 0, 0, 0, 0]);
    m.resize(updsig::MANIFEST_LEN, 0);
    let app_sig = sign_in(Domain::App, &kp, &m);
    let fw_keys: updsig::TrustedKeys = [Some(FirmwareKey(*kp.pk)), None];
    assert_eq!(updsig::verify(&m, &app_sig, &fw_keys, 0), Err(updsig::Error::BadSignature));
    // ... and the genuine firmware signature of the same bytes does verify (the test is not vacuous)
    let fw_sig = sign_in(Domain::Firmware, &kp, &m);
    assert!(updsig::verify(&m, &fw_sig, &fw_keys, 0).is_ok());
    // 2. a package signed under the firmware domain by a trusted publisher key is refused as a package
    let pkg = package_in(Domain::Firmware, &kp, &manifest_for(&kp, ELF, "hello"), ELF);
    assert_eq!(verify_signature(&pkg, &store(&[&kp]), 2), Err(Error::BadSignature));
    // 3. a firmware-only key (not in the publisher store) publishes nothing, whatever it signs
    let fw_only = pair(5);
    let pkg = package(&fw_only);
    assert_eq!(verify_signature(&pkg, &store(&[&kp]), 2), Err(Error::UnknownPublisher));
}

#[test]
fn the_trust_store_round_trips_and_refuses_bad_input() {
    let s = store(&[&pair(1), &pair(2)]);
    let mut b = [0u8; store_len(MAX_PUBLISHERS)];
    let n = s.encode(&mut b).unwrap();
    assert_eq!(n, store_len(2));
    assert_eq!(TrustStore::decode(&b[..n]), Ok(s));
    assert_eq!(TrustStore::decode(&b[..n - 1]), Err(StoreError::Format));
    assert_eq!(
        TrustStore::decode(&b[..n].iter().chain([0u8].iter()).copied().collect::<Vec<_>>()),
        Err(StoreError::Format)
    );
    let mut bad = b[..n].to_vec();
    bad[0] = b'X';
    assert_eq!(TrustStore::decode(&bad), Err(StoreError::Format));
    // a count above the limit, a duplicate, a zero key
    let mut many = b[..n].to_vec();
    many[6] = 9;
    assert_eq!(TrustStore::decode(&many), Err(StoreError::Format));
    let mut dup = b[..n].to_vec();
    let first = dup[7..39].to_vec();
    dup[39..71].copy_from_slice(&first);
    assert_eq!(TrustStore::decode(&dup), Err(StoreError::Format));
    let mut zero = b[..n].to_vec();
    zero[7..39].fill(0);
    assert_eq!(TrustStore::decode(&zero), Err(StoreError::Format));
    assert_eq!(TrustStore::new().add(PublisherKey([0; 32])), Err(StoreError::BadKey));
}

#[test]
fn the_store_is_bounded_and_refuses_duplicates() {
    let mut s = TrustStore::new();
    for i in 0..MAX_PUBLISHERS as u8 {
        s.add(pubkey(&pair(i + 1))).unwrap();
    }
    assert_eq!(s.add(pubkey(&pair(50))), Err(StoreError::Full));
    assert_eq!(s.add(pubkey(&pair(1))), Err(StoreError::Duplicate));
    assert_eq!(s.count(), MAX_PUBLISHERS);
}

#[test]
fn the_manifest_round_trips_and_refuses_bad_fields() {
    let kp = pair(1);
    let m = manifest_for(&kp, ELF, "hello");
    let mut b = [0u8; MANIFEST_MAX];
    let n = m.encode(&mut b).unwrap();
    assert_eq!(PkgManifest::decode(&b[..n]), Ok((m, n)));
    assert!(PkgManifest { name: "", ..m }.encode(&mut b).is_err());
    assert!(PkgManifest { title: &"t".repeat(TITLE_MAX + 1), ..m }.encode(&mut b).is_err());
    assert!(PkgManifest { icon: &[0; ICON_MAX + 1], ..m }.encode(&mut b).is_err());
    assert!(PkgManifest::decode(&b[..n - 1]).is_err());
    b[4] = 1; // format 1 is the ELF's manifest, not a package's
    assert!(PkgManifest::decode(&b[..n]).is_err());
}

const HELLO: &[u8] = include_bytes!("../elf/hello-place8.elf");

#[test]
fn the_install_check_loads_the_elf_under_the_signed_name() {
    let kp = pair(1);
    let s = store(&[&kp]);
    let mut out = std::vec![0u8; 0x10000];
    let sign = |name: &str, elf: &[u8]| package_in(Domain::App, &kp, &manifest_for(&kp, elf, name), elf);
    // the fixture's own manifest names `hello`
    let pkg = sign("hello", HELLO);
    let v = verify(&pkg, &s, 2, &mut out).unwrap();
    assert_eq!(v.manifest().name, "hello");
    // a signed package under another name is refused, and so is one whose file the loader refuses
    assert_eq!(verify(&sign("other", HELLO), &s, 2, &mut out), Err(Error::NameMismatch));
    assert_eq!(verify(&sign("hello", ELF), &s, 2, &mut out), Err(Error::Elf));
    // the signature is checked before the ELF is looked at
    assert_eq!(
        verify(&package_in(Domain::App, &pair(9), &manifest_for(&kp, HELLO, "hello"), HELLO), &s, 2, &mut out),
        Err(Error::BadSignature)
    );
}

#[test]
fn the_install_span_names_the_elf_the_signer_and_the_id() {
    let kp = pair(1);
    let s = store(&[&kp]);
    let pkg = package(&kp);
    let span = install_span(&pkg, "hello", &s, 2).unwrap();
    assert_eq!(&pkg[span.elf_offset..span.elf_offset + span.elf_len], ELF);
    assert_eq!(span.publisher, publisher_id(&pubkey(&kp)));
    // uploaded under another id, from another publisher, or damaged: refused, with the reason
    assert_eq!(install_span(&pkg, "other", &s, 2), Err(Error::NameMismatch));
    assert_eq!(install_span(&pkg, "hello", &TrustStore::new(), 2), Err(Error::UnknownPublisher));
    let mut bad = pkg.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(install_span(&bad, "hello", &s, 2), Err(Error::HashMismatch));
}

/// #864: the signature is checked under the key the package carries, so an unknown publisher's package can be judged
/// genuine before the owner is asked; the question is only ever put for a `Signed` one.
#[test]
fn a_package_is_signed_or_refused_before_any_trust_question() {
    let stranger = pair(9);
    let pkg = package(&stranger);
    let s = signed(&pkg, 2).expect("genuine, though nobody trusts it");
    assert!(!s.trusted_by(&TrustStore::new()));
    assert!(s.trusted_by(&store(&[&stranger])));
    assert_eq!(s.manifest().key, pubkey(&stranger));
    // a flipped manifest byte, a flipped ELF byte and a signature from another key never reach the question
    let mut bad = pkg.clone();
    bad[20] ^= 1;
    assert!(signed(&bad, 2).is_err());
    let mut bad = pkg.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(signed(&bad, 2), Err(Error::HashMismatch));
    let other = pair(8);
    let m = manifest_for(&stranger, ELF, "hello");
    assert_eq!(signed(&package_in(Domain::App, &other, &m, ELF), 2), Err(Error::BadSignature));
    // a firmware-domain signature is no package signature
    assert_eq!(signed(&package_in(Domain::Firmware, &stranger, &m, ELF), 2), Err(Error::BadSignature));
}

/// Trust follows the key, never the id alone: a package that names a trusted publisher's id but carries another key
/// does not decode.
#[test]
fn a_trusted_id_with_another_key_embedded_does_not_decode() {
    let (trusted, evil) = (pair(1), pair(2));
    let m = PkgManifest { key: pubkey(&evil), ..manifest_for(&trusted, ELF, "hello") };
    let mut b = [0u8; MANIFEST_MAX];
    assert!(m.encode(&mut b).is_err());
    // the same by hand: the id of one key, the key of another, signed by the second
    let honest = package(&evil);
    let mut forged = honest.clone();
    forged[6..14].copy_from_slice(&publisher_id(&pubkey(&trusted)));
    assert_eq!(signed(&forged, 2), Err(Error::Format));
    assert_eq!(verify_signature(&forged, &store(&[&trusted]), 2), Err(Error::Format));
}

#[test]
fn format_two_packages_are_refused() {
    let mut pkg = package(&pair(1));
    pkg[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(signed(&pkg, 2), Err(Error::Format));
}
