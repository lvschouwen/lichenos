extern crate std;
use super::*;
use crate::appinstall;
use crate::apppkg::{self, PkgManifest, MANIFEST_MAX};
use crate::sigdomain::{self, Domain, MSG_MAX};
use ed25519_compact::{KeyPair, Seed};
use sha2::{Digest, Sha256};
use std::vec::Vec;

const HELLO: &[u8] = include_bytes!("../elf/hello-place8.elf");

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pkg(kp: &KeyPair, version: &str) -> Vec<u8> {
    let key = PublisherKey(*kp.pk);
    let m = PkgManifest {
        publisher: publisher_id(&key),
        key,
        min_abi: 2,
        elf_len: HELLO.len() as u32,
        elf_sha256: Sha256::digest(HELLO).into(),
        name: "hello",
        version,
        title: "Hello",
        icon: &[],
    };
    let mut b = [0u8; MANIFEST_MAX];
    let n = m.encode(&mut b).unwrap();
    let mut out = b[..n].to_vec();
    let mut buf = [0u8; MSG_MAX];
    out.extend(*kp.sk.sign(sigdomain::tagged(Domain::App, &b[..n], &mut buf).unwrap(), None));
    out.extend(HELLO);
    out
}

fn press(g: &mut TrustGate, t: u64) -> Option<Outcome> {
    g.input(t, Origin::Matrix, Key::Enter, true, true);
    g.input(t + 50, Origin::Matrix, Key::Enter, false, true)
}

#[test]
fn an_unknown_publisher_is_asked_and_nothing_is_trusted_meanwhile() {
    let kp = pair(3);
    let p = pkg(&kp, "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    assert_eq!(g.judge(&s, 0), Judge::Asked);
    assert_eq!(g.question().unwrap().title(), "Hello");
    assert_eq!(g.store().count(), 0);
    // the install's own plan still refuses until the store holds the key
    assert!(appinstall::plan(&p, "hello", g.store(), 2, None).is_err());
}

#[test]
fn refusing_installs_nothing_and_trusts_nothing() {
    let p = pkg(&pair(3), "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    g.judge(&s, 0);
    assert_eq!(g.input(10, Origin::Matrix, Key::Other, true, true), Some(Outcome::Cancelled));
    assert_eq!(g.store().count(), 0);
    assert!(g.question().is_none());
    // asked again next time
    assert_eq!(g.judge(&s, 20), Judge::Asked);
}

#[test]
fn a_press_confirms_and_the_plan_then_proceeds() {
    let kp = pair(3);
    let p = pkg(&kp, "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    g.judge(&s, 0);
    assert_eq!(press(&mut g, 100), Some(Outcome::Confirmed(PublisherKey(*kp.pk), false)));
    assert_eq!(g.judge(&s, 200), Judge::Trusted);
    assert!(appinstall::plan(&p, "hello", g.store(), 2, None).is_ok());
    // persisted: the store's bytes restore the same trust
    let mut buf = [0u8; 64];
    let n = g.store().encode(&mut buf).unwrap();
    let mut g2 = TrustGate::with_store(TrustStore::decode(&buf[..n]).unwrap());
    assert_eq!(g2.judge(&s, 0), Judge::Trusted);
}

#[test]
fn revoking_asks_again_and_blocks_install_until_confirmed() {
    let kp = pair(3);
    let p = pkg(&kp, "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    g.judge(&s, 0);
    press(&mut g, 10);
    assert!(g.revoke(&publisher_id(&PublisherKey(*kp.pk))));
    assert!(!g.revoke(&publisher_id(&PublisherKey(*kp.pk))));
    assert!(appinstall::plan(&p, "hello", g.store(), 2, None).is_err());
    assert_eq!(g.judge(&s, 1_000), Judge::Asked);
}

#[test]
fn only_a_fresh_focused_matrix_press_confirms() {
    let p = pkg(&pair(3), "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    g.judge(&s, 0);
    // injected, unfocused, or release-only (a key held when the question appeared) never confirm
    assert_eq!(g.input(1, Origin::Other, Key::Enter, true, true), None);
    assert_eq!(g.input(2, Origin::Other, Key::Enter, false, true), None);
    assert_eq!(g.input(3, Origin::Matrix, Key::Enter, true, false), None);
    assert_eq!(g.input(4, Origin::Matrix, Key::Enter, false, false), None);
    assert_eq!(g.input(5, Origin::Matrix, Key::Enter, false, true), None);
    assert_eq!(g.store().count(), 0);
    assert!(g.question().is_some());
    // injected input cannot cancel either
    assert_eq!(g.input(6, Origin::Other, Key::Other, true, true), None);
    assert!(g.question().is_some());
}

/// #968: the question about a trusted publisher's app is answered at the badge like the trust question.
#[test]
fn injected_input_neither_allows_nor_refuses_an_app() {
    let p = pkg(&pair(3), "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    assert_eq!(g.ask_trusted(&s, 0), Judge::Asked);
    assert_eq!(g.input(1, Origin::Other, Key::Enter, true, true), None);
    assert_eq!(g.input(2, Origin::Other, Key::Enter, false, true), None);
    assert_eq!(g.input(3, Origin::Other, Key::Other, true, true), None);
    assert!(g.question().is_some());
}

#[test]
fn silence_cancels_and_a_late_press_does_not_confirm() {
    let p = pkg(&pair(3), "1.0.0");
    let s = apppkg::signed(&p, 2).unwrap();
    let mut g = TrustGate::new();
    g.judge(&s, 0);
    g.input(CONFIRM_MS - 1, Origin::Matrix, Key::Enter, true, true);
    assert_eq!(g.input(CONFIRM_MS, Origin::Matrix, Key::Enter, false, true), Some(Outcome::Cancelled));
    assert_eq!(g.store().count(), 0);
    g.judge(&s, 100_000);
    assert_eq!(g.tick(100_000 + CONFIRM_MS), Some(Outcome::Cancelled));
}

#[test]
fn a_bad_signature_never_reaches_the_question() {
    let mut p = pkg(&pair(3), "1.0.0");
    let n = p.len();
    p[n - 1] ^= 1;
    assert!(apppkg::signed(&p, 2).is_err());
    let mut p = pkg(&pair(3), "1.0.0");
    p[30] ^= 1;
    assert!(apppkg::signed(&p, 2).is_err());
}

#[test]
fn a_second_question_waits_and_a_full_store_trusts_nobody() {
    let (a, b) = (pkg(&pair(3), "1.0.0"), pkg(&pair(4), "1.0.0"));
    let (sa, sb) = (apppkg::signed(&a, 2).unwrap(), apppkg::signed(&b, 2).unwrap());
    let mut g = TrustGate::new();
    assert_eq!(g.judge(&sa, 0), Judge::Asked);
    assert_eq!(g.judge(&sb, 1), Judge::Busy);
    let mut full = TrustStore::new();
    for n in 10..18 {
        full.add(PublisherKey(*pair(n).pk)).unwrap();
    }
    let mut g = TrustGate::with_store(full);
    g.judge(&sa, 0);
    assert_eq!(press(&mut g, 10), Some(Outcome::StoreFull));
    assert_eq!(g.store().count(), 8);
    assert_eq!(g.judge(&sa, 20), Judge::Asked);
}
