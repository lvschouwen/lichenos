extern crate std;
use super::*;
use crate::apppkg::{publisher_id, PkgManifest, MANIFEST_MAX};
use crate::sha::sha256_parts;
use crate::sigdomain::{self, Domain, PublisherKey, MSG_MAX};
use ed25519_compact::{KeyPair, Seed};
use lichen_abi::apprec::{Part, Phase};
use sha2::{Digest, Sha256};
use std::vec::Vec;

const HELLO: &[u8] = include_bytes!("../elf/hello-place8.elf");

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pkg(kp: &KeyPair, version: &str) -> Vec<u8> {
    pkg_named(kp, version, "hello")
}

fn pkg_named(kp: &KeyPair, version: &str, name: &str) -> Vec<u8> {
    let m = PkgManifest {
        publisher: publisher_id(&PublisherKey(*kp.pk)),
        key: PublisherKey(*kp.pk),
        min_abi: 2,
        elf_len: HELLO.len() as u32,
        elf_sha256: Sha256::digest(HELLO).into(),
        name,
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
    plan(p, "hello", &store(kp), 2, old)
}

#[test]
fn a_new_app_is_installed_with_its_grants_and_two_records() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    assert_eq!(pl.action, Action::Install);
    assert_eq!((pl.installing.phase, pl.installing.version, pl.installing.floor), (Phase::Installing, "1.0", "0"));
    assert_eq!((pl.committed().phase, pl.committed().floor), (Phase::Installed, "1.0"));
    assert_eq!(pl.committed().elf_len as usize, HELLO.len());
    assert_eq!(&p[pl.span.elf_offset..], HELLO);
    // the grants are inside the SD ceiling whatever the ELF asked for
    assert_eq!(pl.committed().grants.caps & !lichen_abi::manifest::cap::SD_CEILING, 0);
}

#[test]
fn update_downgrade_and_a_repair_after_a_cut() {
    let kp = pair(1);
    let (p1, p2, p0) = (pkg(&kp, "1.0"), pkg(&kp, "1.1"), pkg(&kp, "0.9"));
    let old = run(&p1, &kp, None).unwrap().committed();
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
    let old = run(&p, &kp, None).unwrap().committed();
    // another trusted key signing the same name cannot take it over
    let other = pair(2);
    let mut s = store(&kp);
    s.add(PublisherKey(*other.pk)).unwrap();
    let q = pkg(&other, "2.0");
    assert_eq!(plan(&q, "hello", &s, 2, Some(&old)), Err(PlanError::Refused(Refusal::PublisherChanged)));
    // an untrusted one never reaches the decision
    assert_eq!(run(&q, &kp, Some(&old)), Err(PlanError::Package(apppkg::Error::UnknownPublisher)));
    assert_eq!(run(&pkg(&kp, "1.x"), &kp, None), Err(PlanError::Refused(Refusal::BadVersion)));
    assert_eq!(plan(&p, "other", &store(&kp), 2, None), Err(PlanError::Package(apppkg::Error::NameMismatch)));
}

#[test]
fn the_three_puts_come_in_order_over_one_staging_memory() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    let (mut a, mut b) = ([0u8; MAX_LEN], [0u8; MAX_LEN]);
    let (na, nb) = pl.encode(&mut a, &mut b).unwrap();
    let mut staging = std::vec![0u8; 0x4000];
    staging[..p.len()].copy_from_slice(&p);
    let (mut flow, put) = Flow::begin(&pl.span, &a[..na], &b[..nb], &mut staging).unwrap();
    // 1: the record that says Installing, from the start
    assert_eq!((put.part, put.len as usize), (Part::Rec, na));
    let r1 = AppRecord::decode(&staging[..na]).unwrap();
    assert_eq!((r1.phase, r1.version), (Phase::Installing, "1.0"));
    assert_eq!(put.digest, sha256_parts(&[&staging[..na]]));
    // 2: the ELF, moved to the start, with the digest of what will be written
    let Next::Put(put) = flow.next(true, &mut staging) else { panic!() };
    assert_eq!((put.part, put.len as usize), (Part::Elf, HELLO.len()));
    assert_eq!(&staging[..HELLO.len()], HELLO);
    assert_eq!(put.digest, sha256_parts(&[HELLO]));
    // 3: the record that says Installed
    let Next::Put(put) = flow.next(true, &mut staging) else { panic!() };
    assert_eq!(put.part, Part::Rec);
    assert_eq!(AppRecord::decode(&staging[..put.len as usize]).unwrap().phase, Phase::Installed);
    assert_eq!(flow.next(true, &mut staging), Next::Done);
}

#[test]
fn a_failed_put_stops_the_install_where_it_is() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    let (mut a, mut b) = ([0u8; MAX_LEN], [0u8; MAX_LEN]);
    let (na, nb) = pl.encode(&mut a, &mut b).unwrap();
    let mut staging = std::vec![0u8; 0x4000];
    staging[..p.len()].copy_from_slice(&p);
    let (mut flow, _) = Flow::begin(&pl.span, &a[..na], &b[..nb], &mut staging).unwrap();
    assert!(matches!(flow.next(true, &mut staging), Next::Put(_)));
    assert_eq!(flow.next(false, &mut staging), Next::Failed(Part::Elf));
    assert_eq!(flow.next(true, &mut staging), Next::Done, "nothing continues after a stop");
    // an ELF that does not fit the staging memory beside the record gap is refused before anything is laid out
    let mut tiny = std::vec![0u8; p.len()];
    tiny.copy_from_slice(&p);
    assert!(Flow::begin(&pl.span, &a[..na], &b[..nb], &mut tiny).is_none());
}

#[test]
fn the_launch_gate_wants_a_whole_signed_elf_for_a_registered_app() {
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    let (mut a, mut b) = ([0u8; MAX_LEN], [0u8; MAX_LEN]);
    let (na, nb) = pl.encode(&mut a, &mut b).unwrap();
    assert_eq!(launch_gate(None, HELLO), Ok(()), "placed by hand: no record, no claim");
    assert_eq!(launch_gate(Some(&b[..nb]), HELLO), Ok(()));
    assert_eq!(launch_gate(Some(&a[..na]), HELLO), Err(LaunchRefusal::Torn), "Installing");
    assert_eq!(launch_gate(Some(&b[..nb]), &HELLO[1..]), Err(LaunchRefusal::Torn), "short");
    let mut swapped = HELLO.to_vec();
    swapped[10] ^= 1;
    assert_eq!(launch_gate(Some(&b[..nb]), &swapped), Err(LaunchRefusal::Hash));
    assert_eq!(launch_gate(Some(&b[..nb - 1]), HELLO), Err(LaunchRefusal::BadRecord));
}

#[test]
fn a_signed_name_the_elfs_own_manifest_does_not_carry_is_refused() {
    let kp = pair(1);
    let p = pkg_named(&kp, "1.0", "other");
    assert_eq!(plan(&p, "other", &store(&kp), 2, None), Err(PlanError::Package(apppkg::Error::NameMismatch)));
}

#[test]
fn only_the_expected_job_counts_as_the_installs_step() {
    assert!(is_step("/apps/hello/app.rec", "hello", Part::Rec));
    assert!(is_step("/apps/hello/app.elf", "hello", Part::Elf));
    assert!(!is_step("/apps/hello/app.elf", "hello", Part::Rec));
    assert!(!is_step("/apps/other/app.elf", "hello", Part::Elf), "another app's put");
    assert!(!is_step("/x", "hello", Part::Elf), "a console put elsewhere");
    assert!(!is_step("/apps/hello/app.pkg", "hello", Part::Rec));
}

#[test]
fn remove_keeps_the_floor_in_a_tombstone_and_a_reinstall_obeys_it() {
    let kp = pair(1);
    let (p2, p1, p3) = (pkg(&kp, "2.0"), pkg(&kp, "1.0"), pkg(&kp, "3.0"));
    let pl = run(&p2, &kp, None).unwrap();
    let (mut a, mut b) = ([0u8; MAX_LEN], [0u8; MAX_LEN]);
    let (_, nb) = pl.encode(&mut a, &mut b).unwrap();
    let mut t = [0u8; MAX_LEN];
    let Tombstone::Write(n) = tombstone(Some(&b[..nb]), &mut t) else { panic!() };
    let tomb = AppRecord::decode(&t[..n]).unwrap();
    assert_eq!((tomb.phase, tomb.floor), (Phase::Removed, "2.0"));
    // M2: the older signed package is refused over the tombstone, the same or a newer one installs
    assert_eq!(run(&p1, &kp, Some(&tomb)), Err(PlanError::Refused(Refusal::Downgrade)));
    assert_eq!(run(&p2, &kp, Some(&tomb)).unwrap().action, Action::Install);
    assert_eq!(run(&p3, &kp, Some(&tomb)).unwrap().installing.floor, "2.0");
    // removing again, or an app with no record, only deletes the ELF; a broken record refuses
    assert_eq!(tombstone(Some(&t[..n]), &mut t.clone()), Tombstone::ElfOnly);
    assert_eq!(tombstone(None, &mut t), Tombstone::ElfOnly);
    assert_eq!(tombstone(Some(&b[..nb - 1]), &mut t), Tombstone::BadRecord);
}
