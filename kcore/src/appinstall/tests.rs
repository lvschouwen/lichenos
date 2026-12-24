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
    pkg_with_elf(kp, version, name, HELLO)
}

/// A signed package around `elf`, whatever it holds.
fn pkg_with_elf(kp: &KeyPair, version: &str, name: &str, elf: &[u8]) -> Vec<u8> {
    let m = PkgManifest {
        publisher: publisher_id(&PublisherKey(*kp.pk)),
        key: PublisherKey(*kp.pk),
        min_abi: 2,
        elf_len: elf.len() as u32,
        elf_sha256: Sha256::digest(elf).into(),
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
    out.extend(elf);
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
    let (mut flow, put) = Flow::begin(&pl.span, &a[..na], &b[..nb], &sha256_parts(&[HELLO]), &mut staging).unwrap();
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
    let (mut flow, _) = Flow::begin(&pl.span, &a[..na], &b[..nb], &sha256_parts(&[HELLO]), &mut staging).unwrap();
    assert!(matches!(flow.next(true, &mut staging), Next::Put(_)));
    assert_eq!(flow.next(false, &mut staging), Next::Failed(Part::Elf));
    assert_eq!(flow.next(true, &mut staging), Next::Done, "nothing continues after a stop");
    // a package the staging memory cannot hold is refused before anything is laid out
    let mut tiny = std::vec![0u8; p.len() - 1];
    tiny.copy_from_slice(&p[..p.len() - 1]);
    assert!(Flow::begin(&pl.span, &a[..na], &b[..nb], &sha256_parts(&[HELLO]), &mut tiny).is_none());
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

/// The page says "install it again" when the kernel could not note that it vouches for the app (#896): that must work.
#[test]
fn an_app_the_kernel_does_not_vouch_for_can_be_installed_again_at_its_own_version() {
    let kp = pair(1);
    let (p1, p0) = (pkg(&kp, "1.0"), pkg(&kp, "0.9"));
    let mut old = run(&p1, &kp, None).unwrap().committed();
    old.grants.caps |= lichen_abi::manifest::cap::APP_SECRETS;
    let sha = old.elf_sha256;
    unfinished(&mut old, |s| *s == sha);
    assert_eq!(run(&p1, &kp, Some(&old)), Err(PlanError::Refused(Refusal::SameVersion)));
    let mut not = old;
    unfinished(&mut not, |_| false);
    assert_eq!(run(&p1, &kp, Some(&not)).unwrap().action, Action::Repair);
    assert_eq!(run(&p1, &kp, Some(&not)).unwrap().installing.floor, "1.0");
    assert_eq!(run(&p0, &kp, Some(&not)), Err(PlanError::Refused(Refusal::Downgrade)));
    // nothing to vouch for: an app without the right, and one that was removed
    let mut tomb = AppRecord { phase: Phase::Removed, ..old };
    unfinished(&mut tomb, |_| panic!());
    assert_eq!(tomb.phase, Phase::Removed);
    old.grants.caps = 0;
    unfinished(&mut old, |_| panic!());
    assert_eq!(old.phase, Phase::Installed);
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

/// #907: a package without an icon has a short header. The install must lay out any header size the format allows: the
/// ELF stays put when the first record fits before it, moves up only as far as the record needs, and a package that fits
/// the staging memory is refused only when the record leaves no room.
#[test]
fn any_header_size_installs_not_only_one_of_256_bytes_or_more() {
    let elf: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
    let record = |n: usize| -> Vec<u8> { (0..n).map(|i| 0xA0 ^ i as u8).collect() };
    let second = [9u8; 40];
    // header (= the ELF's offset) from nothing to far past the record, with the record 180 B: below it, at it, past it
    for (header, rec) in [
        (0usize, 180usize),
        (60, 180),
        (179, 180),
        (180, 180),
        (181, 180),
        (255, 180),
        (256, 180),
        (300, 180),
        (100, 250),
    ] {
        let span = Install { elf_offset: header, elf_len: elf.len(), publisher: [0; 8] };
        let first = record(rec);
        let mut staging = std::vec![0xEEu8; header + elf.len() + rec];
        staging[header..header + elf.len()].copy_from_slice(&elf);
        let (mut flow, put) = Flow::begin(&span, &first, &second, &sha256_parts(&[&elf]), &mut staging)
            .unwrap_or_else(|| panic!("header {header}"));
        assert_eq!(&staging[..rec], &first[..], "header {header}: the first record from the start");
        assert_eq!((put.part, put.len as usize), (Part::Rec, rec));
        let Next::Put(put) = flow.next(true, &mut staging) else { panic!("header {header}") };
        assert_eq!((put.part, put.len as usize), (Part::Elf, elf.len()));
        assert_eq!(&staging[..elf.len()], &elf[..], "header {header}: the whole ELF, untouched by the record");
        assert_eq!(put.digest, sha256_parts(&[&elf]));
        let Next::Put(put) = flow.next(true, &mut staging) else { panic!() };
        assert_eq!((put.part, &staging[..put.len as usize]), (Part::Rec, &second[..]));
        assert_eq!(flow.next(true, &mut staging), Next::Done);
    }
    // the edge: a package that fills the staging memory exactly installs when its header holds the record
    let span = Install { elf_offset: 180, elf_len: elf.len(), publisher: [0; 8] };
    let mut full = std::vec![0u8; 180 + elf.len()];
    full[180..].copy_from_slice(&elf);
    assert!(Flow::begin(&span, &record(180), &second, &sha256_parts(&[&elf]), &mut full).is_some());
    // and one byte short is refused, as is a record that needs more room than the package leaves
    let mut short = std::vec![0u8; 180 + elf.len() - 1];
    assert!(Flow::begin(&span, &record(180), &second, &sha256_parts(&[&elf]), &mut short).is_none());
    let span = Install { elf_offset: 100, elf_len: elf.len(), publisher: [0; 8] };
    let mut full = std::vec![0u8; 100 + elf.len()];
    assert!(
        Flow::begin(&span, &record(180), &second, &sha256_parts(&[&elf]), &mut full).is_none(),
        "the record pushes the ELF past the end"
    );
}

/// #917: the ELF's put is checked against the signed digest, so a byte that changes in the staging memory after the
/// confirm (a PSRAM flip) is refused by the install, never written to the card.
#[test]
fn a_byte_that_changes_after_the_confirm_is_refused_before_the_elf_is_written() {
    use crate::ingress::{Ingress, Refusal};
    let kp = pair(1);
    let p = pkg(&kp, "1.0");
    let pl = run(&p, &kp, None).unwrap();
    let (mut a, mut b) = ([0u8; MAX_LEN], [0u8; MAX_LEN]);
    let (na, nb) = pl.encode(&mut a, &mut b).unwrap();
    let mut staging = std::vec![0u8; 0x4000];
    staging[..p.len()].copy_from_slice(&p);
    let hash = |d: &[u8]| sha256_parts(&[d]);
    let mut q = Ingress::new();
    let mut s = q.stage(&mut staging).unwrap();
    let (mut flow, put) = Flow::begin(&pl.span, &a[..na], &b[..nb], &sha256_parts(&[HELLO]), s.bytes()).unwrap();
    s.submit(put.len, "/apps/hello/app.rec", &put.digest, hash).unwrap();
    q.take();
    q.done(true);
    // the ELF waits in the staging memory while the record is written; one bit of it flips
    staging[pl.span.elf_offset.max(na) + 5] ^= 0x02;
    let mut s = q.stage(&mut staging).unwrap();
    let Next::Put(put) = flow.next(true, s.bytes()) else { panic!() };
    assert_eq!(put.digest, sha256_parts(&[HELLO]), "the digest is the signed one, not a hash of what is there now");
    assert_eq!(s.submit(put.len, "/apps/hello/app.elf", &put.digest, hash), Err(Refusal::Digest));
    assert_eq!(q.take().0, lichen_abi::svc::blk::Job::None, "nothing was handed to fs");
}

/// `HELLO` with `bytes` written into its manifest at `at` (the manifest is magic 4, format 2, abi 4, caps 4, services 4, ...).
fn hello_with_manifest_patch(at: usize, bytes: &[u8]) -> Vec<u8> {
    let m = crate::elf::manifest_of(HELLO).unwrap();
    let start = m.as_ptr() as usize - HELLO.as_ptr() as usize;
    let mut elf = HELLO.to_vec();
    elf[start + at..start + at + bytes.len()].copy_from_slice(bytes);
    elf
}

#[test]
fn a_package_whose_manifest_asks_for_a_capability_this_kernel_lacks_says_so_and_a_broken_one_does_not() {
    use lichen_abi::manifest::cap;
    let kp = pair(1);
    let judge = |elf: &[u8]| {
        let p = pkg_with_elf(&kp, "1.0", "hello", elf);
        plan(&p, "hello", &store(&kp), 2, None).map(drop)
    };
    // the same package with a cap bit beyond `cap::ALL`: what a newer OS defines (#880 added bit 14 on a kernel without it)
    let newer = hello_with_manifest_patch(10, &(cap::ALL + 1).to_le_bytes());
    let e = judge(&newer).unwrap_err();
    assert_eq!(e, PlanError::Package(apppkg::Error::UnknownCap));
    assert_eq!(e.name(), "pkg_unknown_cap");
    // an unknown service bit is a manifest refused for another reason
    let svc = hello_with_manifest_patch(14, &u32::MAX.to_le_bytes());
    let e = judge(&svc).unwrap_err();
    assert_eq!((e, e.name()), (PlanError::Package(apppkg::Error::ElfManifest), "pkg_elf_manifest"));
    // an ELF with no manifest at all is the plain refusal, as before
    let e = judge(b"not an elf").unwrap_err();
    assert_eq!((e, e.name()), (PlanError::Package(apppkg::Error::Elf), "pkg_elf"));
    // and the unpatched one still installs
    assert!(judge(HELLO).is_ok());
}
