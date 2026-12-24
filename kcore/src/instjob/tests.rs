extern crate std;
use super::*;
use crate::apppkg::{publisher_id, PkgManifest, TrustStore, MANIFEST_MAX};
use crate::pubtrust::{Origin, TrustGate, CONFIRM_MS};
use crate::sigdomain::{self, Domain, PublisherKey, MSG_MAX};
use ed25519_compact::{KeyPair, Seed};
use sha2::{Digest, Sha256};
use std::vec::Vec;

const HELLO: &[u8] = include_bytes!("../elf/hello-place8.elf");

fn pair(n: u8) -> KeyPair {
    KeyPair::from_seed(Seed::new([n; 32]))
}

fn pkg(kp: &KeyPair, name: &str, min_abi: u32) -> Vec<u8> {
    package(kp, name, "1.0.0", min_abi, HELLO)
}

fn package(kp: &KeyPair, name: &str, version: &str, min_abi: u32, elf: &[u8]) -> Vec<u8> {
    titled(kp, name, version, min_abi, elf, "Hello")
}

fn titled(kp: &KeyPair, name: &str, version: &str, min_abi: u32, elf: &[u8], title: &str) -> Vec<u8> {
    let key = PublisherKey(*kp.pk);
    let m = PkgManifest {
        publisher: publisher_id(&key),
        key,
        min_abi,
        elf_len: elf.len() as u32,
        elf_sha256: Sha256::digest(elf).into(),
        name,
        version,
        title,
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

fn asking(kp: &KeyPair) -> (InstallJob, Vec<u8>) {
    let p = pkg(kp, "hello", 2);
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 0), Step::Wait);
    assert_eq!(j.phase(), Phase::Asking);
    // the asking process reads the question, as its page does the moment it is posted
    j.status_for(true, 0, &mut [0; 160]);
    (j, p)
}

/// A question nobody was shown cannot be answered, by a press or a cancelling key; only the asker's read arms it, and a
/// read by another process does not.
#[test]
fn a_question_that_was_not_read_by_the_asker_answers_nothing() {
    let kp = pair(4);
    let p = pkg(&kp, "hello", 2);
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 0), Step::Wait);
    assert_eq!(press(&mut j, 10, &p), Step::Wait);
    assert_eq!(j.input(40, (Origin::Matrix, Key::Other, true), true, &p, |_, _, _| true), Step::Wait);
    j.status_for(false, 0, &mut [0; 160]);
    assert_eq!(press(&mut j, 50, &p), Step::Wait, "another process's read shows the owner nothing");
    assert_eq!(j.phase(), Phase::Asking);
    assert_eq!(j.store().count(), 0);
    j.status_for(true, 0, &mut [0; 160]);
    assert_eq!(press(&mut j, 100, &p), Step::Reread);
    assert_eq!(j.store().count(), 1);
}

fn press(j: &mut InstallJob, t: u64, staged: &[u8]) -> Step {
    // the question was read at 0: a press counts from `DWELL_MS` on
    let t = t + DWELL_MS;
    j.input(t, (Origin::Matrix, Key::Enter, true), true, staged, |_, _, _| true);
    j.input(t + 20, (Origin::Matrix, Key::Enter, false), true, staged, |_, _, _| true)
}

#[test]
fn the_question_shows_publisher_title_version_and_caps() {
    let (j, _) = asking(&pair(3));
    let a = j.ask().unwrap();
    assert_eq!((a.title(), a.version()), ("Hello", "1.0.0"));
    assert_eq!(a.publisher, publisher_id(&PublisherKey(*pair(3).pk)));
}

#[test]
fn confirm_writes_and_the_store_then_trusts() {
    let (mut j, p) = asking(&pair(3));
    assert_eq!(press(&mut j, 100, &p), Step::Reread);
    assert_eq!(j.phase(), Phase::Writing);
    assert_eq!(j.store().count(), 1);
    j.unstamped();
    assert_eq!(j.reason(), "", "nothing is installed yet");
    j.finished(true);
    assert_eq!((j.phase(), j.reason()), (Phase::Done, ""));
    j.unstamped();
    let mut val = [0; 160];
    let told = j.status(&mut val);
    assert_eq!((told.phase, told.reason), (lichen_abi::svc::pkginstall::Phase::Done, "secret_pin"));
    // a known publisher's app that is installed, asking no more than before, goes straight to the writes
    let rec = installed(&p, j.store(), |_| {});
    j.begin("hello").unwrap();
    let next = package(&pair(3), "hello", "1.0.1", 2, HELLO);
    assert_eq!(j.arrived(Some(&next), Some(&rec.record()), 2, 1_000), Step::Write);
}

#[test]
fn refusing_and_silence_install_nothing() {
    let (mut j, p) = asking(&pair(3));
    assert_eq!(j.input(5, (Origin::Matrix, Key::Other, true), true, &p, |_, _, _| true), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "not_confirmed"));
    assert_eq!(j.store().count(), 0);
    let (mut j, p) = asking(&pair(3));
    assert_eq!(j.tick(CONFIRM_MS, &p), Step::Ended);
    assert_eq!(j.store().count(), 0);
}

#[test]
fn staging_swapped_during_the_question_is_not_installed() {
    let (mut j, p) = asking(&pair(3));
    let mut other = p.clone();
    *other.last_mut().unwrap() ^= 1;
    assert_eq!(press(&mut j, 100, &other), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "staging_changed"));
    assert_eq!(j.store().count(), 0);
}

#[test]
fn refusals_that_need_no_trust_come_before_the_question() {
    let kp = pair(3);
    let mut j = InstallJob::new();
    j.begin("other").unwrap();
    // the signed name differs from the id
    assert_eq!(j.arrived(Some(&pkg(&kp, "hello", 2)), None, 2, 0), Step::Ended);
    assert_eq!(j.reason(), "pkg_name");
    assert!(j.ask().is_none());
    // too new for this kernel
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&pkg(&kp, "hello", 9)), None, 2, 0), Step::Ended);
    assert_eq!(j.reason(), "pkg_too_new");
    // a flipped byte and an unreadable card
    let mut bad = pkg(&kp, "hello", 2);
    *bad.last_mut().unwrap() ^= 1;
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&bad), None, 2, 0), Step::Ended);
    assert!(j.ask().is_none());
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(None, None, 2, 0), Step::Ended);
    assert_eq!(j.reason(), "pkg_read");
}

#[test]
fn injected_input_cannot_answer_and_a_cancelled_job_drops_its_question() {
    let (mut j, p) = asking(&pair(3));
    j.input(1, (Origin::Other, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(2, (Origin::Other, Key::Enter, false), true, &p, |_, _, _| true), Step::Wait);
    assert_eq!(j.store().count(), 0);
    j.cancel("pkg_read");
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "pkg_read"));
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 5), Step::Wait, "a new question can be posted");
}

#[test]
fn a_busy_job_and_bad_names_are_refused() {
    let (mut j, _) = asking(&pair(3));
    assert_eq!(j.begin("hello"), Err("busy"));
    let mut j = InstallJob::new();
    assert_eq!(j.begin("../x"), Err("app_name"));
    assert_eq!(j.begin(".hidden"), Err("app_name"));
    assert_eq!(j.begin("tetris."), Err("app_name"), "FAT drops the dot: tetris' files");
}

#[test]
fn revoked_publishers_ask_again_and_installed_state_is_untouched() {
    let (mut j, p) = asking(&pair(3));
    press(&mut j, 100, &p);
    j.finished(true);
    assert!(j.revoke(&publisher_id(&PublisherKey(*pair(3).pk))));
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 2_000), Step::Wait);
    assert_eq!(j.phase(), Phase::Asking);
    // a failed save is rolled back by restoring the saved store
    j.restore(TrustStore::new());
    assert_eq!(j.store().count(), 0);
}

#[test]
fn a_failed_save_of_the_confirmed_store_installs_nothing_and_trusts_nobody() {
    let (mut j, p) = asking(&pair(3));
    j.input(500, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(520, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, _| false), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "save_failed"));
    assert_eq!(j.store().count(), 0);
}

#[test]
fn input_outside_a_question_changes_nothing() {
    let mut j = InstallJob::new();
    assert_eq!(press(&mut j, 0, &[]), Step::Wait);
    assert_eq!(j.store().count(), 0);
}

/// #864: the app that asked ended (the Updater may take its place next). Its question ends with it: the job fails, the
/// key scan answers nothing any more, and nothing is trusted; a read in flight ends the job when it returns.
#[test]
fn a_question_never_outlives_the_app_that_asked_it() {
    let kp = pair(6);
    let (mut j, p) = asking(&kp);
    assert_eq!(j.asker_ended(), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "asker_ended"));
    assert!(j.ask().is_none() && j.store().count() == 0);
    assert_eq!(press(&mut j, 10, &p), Step::Wait, "no press answers a question that is gone");
    assert_eq!(j.store().count(), 0);
    // a new install by the next app at that place starts clean: its question is its own, shown to it first
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 100), Step::Wait);
    assert_eq!(press(&mut j, 120, &p), Step::Wait, "the new question was not read yet, so it cannot be answered");
    // asker ended while the package was still being read
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    assert_eq!(j.asker_ended(), Step::Wait);
    assert_eq!(j.arrived(Some(&p), None, 2, 0), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "asker_ended"));
    // after the writes began nothing is asked, so nothing is cancelled
    let (mut j, p) = asking(&pair(7));
    j.status_for(true, 0, &mut [0; 160]);
    assert_eq!(press(&mut j, 10, &p), Step::Reread);
    assert_eq!(j.asker_ended(), Step::Wait);
    assert_eq!(j.phase(), Phase::Writing);
}

/// The writes start from what the package was judged to be: the two records and where the ELF is, decided once with the
/// package, so the deep signature check is not on the stack again when the writes begin.
#[test]
fn the_judged_package_leaves_what_the_writes_need() {
    use lichen_abi::apprec::Phase as RecPhase;
    let kp = pair(8);
    let p = pkg(&kp, "hello", 2);
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    let mut prep = Prepared::empty();
    assert_eq!(j.arrived_with(Some(&p), None, 2, 0, &mut prep), Step::Wait);
    let first = AppRecord::decode(&prep.first[..usize::from(prep.na)]).unwrap();
    let second = AppRecord::decode(&prep.second[..usize::from(prep.nb)]).unwrap();
    assert_eq!((first.phase, second.phase), (RecPhase::Installing, RecPhase::Installed));
    assert_eq!(first.publisher, prep.publisher);
    assert_eq!(prep.span.elf_offset + prep.span.elf_len, p.len());
    assert_eq!(prep.sha, first.elf_sha256);
}

/// M3 (review-864): a store swap (a revoke of another publisher, a console `pkg add`) must not strand the open question:
/// it still times out, still answers, and what it confirms is added to the new set.
#[test]
fn a_store_swap_keeps_the_open_question_and_it_still_times_out_and_answers() {
    let (mut j, p) = asking(&pair(10));
    let mut other = TrustStore::new();
    other.add(PublisherKey([7; 32])).unwrap();
    j.restore(other);
    assert_eq!(j.phase(), Phase::Asking);
    assert_eq!(j.tick(CONFIRM_MS, &p), Step::Ended, "the 30 s bound still holds after the swap");
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "not_confirmed"));
    // and it still answers
    let (mut j, p) = asking(&pair(11));
    let mut other = TrustStore::new();
    other.add(PublisherKey([7; 32])).unwrap();
    j.restore(other);
    assert_eq!(press(&mut j, 10, &p), Step::Reread);
    assert_eq!(j.store().count(), 2, "the old keys stay and the confirmed one joins them");
}

/// L3: an Enter that goes down within DWELL_MS of the asker's read does not arm the question; one later does.
#[test]
fn an_enter_right_after_the_question_was_read_does_not_count() {
    let (mut j, p) = asking(&pair(12));
    j.input(10, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(30, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, _| true), Step::Wait);
    assert_eq!(j.phase(), Phase::Asking);
    j.input(DWELL_MS - 1, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(DWELL_MS + 10, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, _| true), Step::Wait);
    j.input(600, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(620, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, _| true), Step::Reread);
    // a key that cancels is not delayed
    let (mut j, p) = asking(&pair(13));
    assert_eq!(j.input(5, (Origin::Matrix, Key::Other, true), true, &p, |_, _, _| true), Step::Ended);
}

/// L5: a confirmation an injected press took part in is told to the saver, which keeps the key out of the persistent set;
/// a hand press is not.
#[test]
fn an_injected_confirmation_is_never_for_the_persistent_store() {
    let kp = pair(14);
    let (mut j, p) = asking(&kp);
    let mut told = None;
    j.input(600, (Origin::Injected, Key::Enter, true), true, &p, |_, _, _| true);
    let st = j.input(620, (Origin::Injected, Key::Enter, false), true, &p, |_, _, k| {
        told = Some(k);
        true
    });
    assert_eq!(st, Step::Reread);
    assert_eq!(told, Some(Some(PublisherKey(*kp.pk))), "the saver is told the key came by an injected press");
    // hand down, injected up (or the reverse): still not persistent
    let (mut j, p) = asking(&pair(15));
    j.input(600, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    let mut told = None;
    j.input(620, (Origin::Injected, Key::Enter, false), true, &p, |_, _, k| {
        told = Some(k);
        true
    });
    assert!(matches!(told, Some(Some(_))));
    // a hand press: nothing to say
    let (mut j, p) = asking(&pair(16));
    j.input(600, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    let mut told = None;
    j.input(620, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, k| {
        told = Some(k);
        true
    });
    assert_eq!(told, Some(None));
    // a remote origin still answers nothing
    let (mut j, p) = asking(&pair(17));
    j.input(600, (Origin::Other, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(620, (Origin::Other, Key::Enter, false), true, &p, |_, _, _| true), Step::Wait);
}

/// What `Run` and the serve pass do around the job, over a real `Ingress` and a staging block: the package is read
/// whole as a record, held while the question is open, and the confirm checks the held bytes (#911).
struct Glue {
    q: crate::ingress::Ingress,
    staging: Vec<u8>,
    job: InstallJob,
    prep: Prepared,
    announced: usize,
}

impl Glue {
    /// The package arrives held, as `fs` brings a file read for the kernel, and is judged.
    fn asking(pkg: &[u8]) -> Glue {
        let mut g = Glue {
            q: crate::ingress::Ingress::new(),
            staging: std::vec![0; 64 * 1024],
            job: InstallJob::new(),
            prep: Prepared::empty(),
            announced: 0,
        };
        g.job.begin("hello").unwrap();
        g.q.request_record("/apps/hello/app.pkg").unwrap();
        assert_eq!(g.q.take().0, lichen_abi::svc::blk::Job::Load);
        let mut at = 0;
        for chunk in pkg.chunks(512) {
            g.q.write(&mut g.staging, at, chunk).unwrap();
            at += chunk.len() as u32;
        }
        g.q.done(true).unwrap();
        let n = g.q.held_record().unwrap() as usize;
        let step = g.job.arrived_with(Some(&g.staging[..n]), None, 2, 0, &mut g.prep);
        g.after(step);
        g
    }
    /// The kernel's `after`: a question is told once.
    fn after(&mut self, step: Step) {
        if step == Step::Wait && self.job.announce_ask() {
            self.announced += 1;
        }
    }
    fn staged(&self) -> &[u8] {
        &self.staging[..self.q.held_record().unwrap_or(0) as usize]
    }
    /// The serve pass's tick and the asker's status reads, `n` times over `ms`.
    fn wait(&mut self, n: u64, ms: u64) {
        for i in 0..n {
            let now = i * ms / n;
            self.job.status_for(true, now, &mut [0; 160]);
            let staged = self.staged().to_vec();
            let step = self.job.tick(now, &staged);
            self.after(step);
        }
    }
    fn press(&mut self, origin: Origin, at: u64) -> (Step, Option<Option<PublisherKey>>) {
        let mut told = None;
        let (staged, job) = (self.staging[..self.q.held_record().unwrap_or(0) as usize].to_vec(), &mut self.job);
        job.input(at, (origin, Key::Enter, true), true, &staged, |_, _, _| true);
        let step = job.input(at + 20, (origin, Key::Enter, false), true, &staged, |_, _, k| {
            told = Some(k);
            true
        });
        self.after(step);
        (step, told)
    }
    /// The three writes after the confirm, as `start_write` and `step_done` run them: the records and the ELF.
    fn writes(&mut self) -> Vec<(Part, Vec<u8>)> {
        use crate::appinstall::{Flow, Next};
        let (first, second) =
            (&self.prep.first[..usize::from(self.prep.na)], &self.prep.second[..usize::from(self.prep.nb)]);
        let (mut flow, put) = Flow::begin(&self.prep.span, first, second, &self.prep.sha, &mut self.staging).unwrap();
        let mut out = std::vec![(put.part, self.staging[..put.len as usize].to_vec())];
        while let Next::Put(put) = flow.next(true, &mut self.staging) {
            out.push((put.part, self.staging[..put.len as usize].to_vec()));
        }
        out
    }
}

use lichen_abi::apprec::Part;

/// #911: ask, many serve passes and status reads, then a confirm after the dwell ends in the written package, for the
/// matrix (saved) and an injected press (this boot only); the question is told once.
#[test]
fn a_question_read_many_times_is_told_once_and_a_confirm_after_the_dwell_installs() {
    for (origin, told) in [(Origin::Matrix, None), (Origin::Injected, Some(PublisherKey(*pair(21).pk)))] {
        let p = pkg(&pair(21), "hello", 2);
        let mut g = Glue::asking(&p);
        g.wait(55, 3_400);
        assert_eq!(g.announced, 1, "one ask line per question, not one per pass");
        assert_eq!(g.job.phase(), Phase::Asking);
        let (step, saver) = g.press(origin, 3_400);
        assert_eq!((step, saver), (Step::Reread, Some(told)), "{origin:?}");
        assert_eq!(g.job.store().count(), 1);
        let writes = g.writes();
        let parts: Vec<Part> = writes.iter().map(|w| w.0).collect();
        assert_eq!(parts, [Part::Rec, Part::Elf, Part::Rec]);
        assert_eq!(writes[1].1, HELLO, "the ELF bytes are the package's");
        let first = AppRecord::decode(&writes[0].1).unwrap();
        let last = AppRecord::decode(&writes[2].1).unwrap();
        assert_eq!(first.phase, lichen_abi::apprec::Phase::Installing);
        assert_eq!(last.phase, lichen_abi::apprec::Phase::Installed);
    }
}

/// #911/#912: while the question is open every other writer of the staging memory is refused (a record read, a load, a
/// tombstone, an upload, a stage), the held bytes are the judged bytes, and the confirm installs them.
#[test]
fn a_question_held_across_other_writers_still_installs() {
    let p = pkg(&pair(23), "hello", 2);
    let mut g = Glue::asking(&p);
    g.wait(5, 1_000);
    let before = g.staging.clone();
    let hash = |d: &[u8]| crate::sha::sha256_parts(&[d]);
    assert_eq!(g.q.request_record("/apps/a/app.rec"), Err(crate::ingress::Refusal::Busy));
    assert_eq!(g.q.request_load("/apps/a/app.elf"), Err(crate::ingress::Refusal::Busy));
    assert_eq!(
        g.q.stage_bytes(&mut g.staging, "/apps/hello/app.rec", &[0xEE; 40], hash),
        Err(crate::ingress::Refusal::Busy)
    );
    assert!(g.q.begin_put(8, g.staging.len(), "/x").is_err());
    assert_eq!(g.q.push(&mut g.staging, &[0xEE; 8]), Err(crate::ingress::Refusal::Order));
    assert!(!g.q.abort());
    assert_eq!(g.staging, before, "the held package is the judged package");
    assert_eq!(g.press(Origin::Matrix, 5_000).0, Step::Reread);
}

/// #911: the binding stays: bytes that really change while the question is open (or a hold that is gone) still refuse
/// the install, with a reason that tells the two apart, and trust nobody.
#[test]
fn a_confirm_over_changed_or_lost_bytes_is_refused_and_says_which() {
    let p = pkg(&pair(22), "hello", 2);
    let mut g = Glue::asking(&p);
    g.wait(10, 1_000);
    let last = g.job_len() - 1;
    g.staging[last] ^= 1;
    assert_eq!(g.press(Origin::Matrix, 2_000).0, Step::Ended);
    assert_eq!((g.job.reason(), g.job.store().count()), ("staging_changed", 0));
    let mut g = Glue::asking(&p);
    g.wait(10, 1_000);
    g.q.release();
    assert_eq!(g.press(Origin::Matrix, 2_000).0, Step::Ended);
    assert_eq!((g.job.reason(), g.job.store().count()), ("staging_lost", 0));
}

impl Glue {
    fn job_len(&self) -> usize {
        self.q.held_record().unwrap() as usize
    }
}

/// The second read after a confirm, as the kernel does it: with the same package and record, the writes start.
fn read_again(j: &mut InstallJob, p: &[u8], old: Option<&AppRecord<'_>>) {
    assert_eq!(j.phase(), Phase::Writing);
    assert_eq!(j.arrived(Some(p), old, 2, 9_000), Step::Write);
}

#[path = "rights_tests.rs"]
mod rights;
use rights::installed;

#[path = "place_tests.rs"]
mod place;
