extern crate std;
use super::*;
use crate::apppkg::{publisher_id, PkgManifest, MANIFEST_MAX};
use crate::sigdomain::{self, Domain, PublisherKey, MSG_MAX};
use ed25519_compact::{KeyPair, Seed};
use sha2::{Digest, Sha256};
use std::vec::Vec;

const HELLO: &[u8] = include_bytes!("../elf/hello-place8.elf");

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pkg(kp: &KeyPair, version: &str) -> Vec<u8> {
    let m = PkgManifest {
        publisher: publisher_id(&PublisherKey(*kp.pk)),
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

fn store(kp: &KeyPair) -> TrustStore {
    let mut s = TrustStore::new();
    s.add(PublisherKey(*kp.pk)).unwrap();
    s
}

fn run<'a>(p: &'a [u8], kp: &KeyPair, old: Option<&AppRecord<'a>>) -> Result<Plan<'a>, PlanError> {
    let mut scratch = std::vec![0u8; 0x10000];
    plan(p, "hello", &store(kp), 2, old, &mut scratch)
}

#[test]
fn a_new_app_is_installed_with_its_grants_and_two_records() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    assert_eq!(pl.action, Action::Install);
    assert_eq!((pl.installing.phase, pl.installing.version, pl.installing.floor), (Phase::Installing, "1.0", "1.0"));
    assert_eq!((pl.committed.phase, pl.committed.floor), (Phase::Installed, "1.0"));
    assert_eq!(pl.committed.elf_len as usize, HELLO.len());
    assert_eq!(&p[pl.span.elf_offset..], HELLO);
    // the grants are inside the SD ceiling whatever the ELF asked for
    assert_eq!(pl.committed.grants.caps & !lichen_abi::manifest::cap::SD_CEILING, 0);
}

#[test]
fn update_downgrade_and_a_repair_after_a_cut() {
    let kp = pair(1);
    let (p1, p2, p0) = (pkg(&kp, "1.0"), pkg(&kp, "1.1"), pkg(&kp, "0.9"));
    let old = run(&p1, &kp, None).unwrap().committed;
    assert_eq!(run(&p2, &kp, Some(&old)).unwrap().action, Action::Update);
    assert_eq!(run(&p1, &kp, Some(&old)), Err(PlanError::Refused(Refusal::SameVersion)));
    assert_eq!(run(&p0, &kp, Some(&old)), Err(PlanError::Refused(Refusal::Downgrade)));
    // a cut update to 1.1 leaves Installing with floor 1.0: 1.0 again repairs, 0.9 is still a downgrade
    let cut = run(&p2, &kp, Some(&old)).unwrap().installing;
    assert_eq!(run(&p1, &kp, Some(&cut)).unwrap().action, Action::Repair);
    assert_eq!(run(&p0, &kp, Some(&cut)), Err(PlanError::Refused(Refusal::Downgrade)));
}

#[test]
fn the_signature_is_judged_before_the_record() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let old = run(&p, &kp, None).unwrap().committed;
    // another trusted key signing the same name cannot take it over
    let other = pair(2);
    let mut s = store(&kp);
    s.add(PublisherKey(*other.pk)).unwrap();
    let mut scratch = std::vec![0u8; 0x10000];
    let q = pkg(&other, "2.0");
    assert_eq!(plan(&q, "hello", &s, 2, Some(&old), &mut scratch), Err(PlanError::Refused(Refusal::PublisherChanged)));
    // an untrusted one never reaches the decision
    assert_eq!(run(&q, &kp, Some(&old)), Err(PlanError::Package(apppkg::Error::UnknownPublisher)));
    assert_eq!(run(&pkg(&kp, "1.x"), &kp, None), Err(PlanError::Refused(Refusal::BadVersion)));
    let mut scratch = std::vec![0u8; 0x10000];
    assert_eq!(
        plan(&p, "other", &store(&kp), 2, None, &mut scratch),
        Err(PlanError::Package(apppkg::Error::NameMismatch))
    );
}
