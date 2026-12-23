//! #968: a trusted publisher is not a blank cheque. A new app and an update that gets more ask before the first write;
//! the confirm trusts nobody, and what was asked about is what is read again and written.
use super::*;
use lichen_abi::manifest::cap;
use lichen_abi::svc::id;
use lichen_abi::svc::pkginstall::Question;

const AUTHOR: u8 = 31;

/// HELLO with its manifest asking for `caps`, `heap` and `shm` (the manifest is magic, format u16, abi u32, caps u32,
/// services u32, heap_max u32, shm_max u32, ...).
fn elf(caps: u32, heap: u32, shm: u32) -> Vec<u8> {
    elf_with(caps, 0, heap, shm)
}

fn elf_with(caps: u32, services: u32, heap: u32, shm: u32) -> Vec<u8> {
    let m = crate::elf::manifest_of(HELLO).unwrap();
    let at = m.as_ptr() as usize - HELLO.as_ptr() as usize;
    let mut out = HELLO.to_vec();
    for (off, v) in [(10, caps), (14, services), (18, heap), (22, shm)] {
        out[at + off..at + off + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn app(version: &str, caps: u32, heap: u32, shm: u32) -> Vec<u8> {
    package(&pair(AUTHOR), "hello", version, 2, &elf(caps, heap, shm))
}

/// The record a finished install of `p` leaves, then changed by `tweak`.
pub(super) struct Installed {
    bytes: [u8; MAX_LEN],
    n: usize,
}

impl Installed {
    pub(super) fn record(&self) -> AppRecord<'_> {
        AppRecord::decode(&self.bytes[..self.n]).unwrap()
    }
}

pub(super) fn installed(p: &[u8], store: &TrustStore, tweak: impl FnOnce(&mut AppRecord<'_>)) -> Installed {
    let mut rec = appinstall::plan(p, "hello", store, 2, None).unwrap().committed();
    tweak(&mut rec);
    let mut bytes = [0; MAX_LEN];
    let n = rec.encode(&mut bytes).unwrap();
    Installed { bytes, n }
}

fn trusting() -> InstallJob {
    let mut store = TrustStore::new();
    store.add(PublisherKey(*pair(AUTHOR).pk)).unwrap();
    InstallJob::with_gate(TrustGate::with_store(store))
}

/// A job of a trusted publisher that judged `p` over `old` and was read by the asker.
fn judged(p: &[u8], old: Option<&AppRecord<'_>>) -> (InstallJob, Step) {
    let mut j = trusting();
    j.begin("hello").unwrap();
    let step = j.arrived(Some(p), old, 2, 0);
    j.status_for(true, 0, &mut [0; 160]);
    (j, step)
}

/// What the open question shows: which one, the rights, the memory.
fn shown(j: &InstallJob) -> (Question, u32, u32, u32) {
    let mut val = [0; 160];
    let st = j.status(&mut val);
    (st.question, st.caps, st.heap, st.shm)
}

/// Enter at the badge; the saver must never be called for a question about a trusted publisher.
fn allow(j: &mut InstallJob, staged: &[u8]) -> Step {
    let save = |_: &TrustStore, _: &TrustStore, _: Option<PublisherKey>| panic!("the store does not change");
    j.input(600, (Origin::Matrix, Key::Enter, true), true, staged, save);
    j.input(620, (Origin::Matrix, Key::Enter, false), true, staged, save)
}

const NONE: [u8; ID_LEN] = [0; ID_LEN];

#[test]
fn a_new_app_of_a_trusted_publisher_asks_with_all_its_rights() {
    for (caps, heap, shm) in [(cap::NET | cap::LORA, 2 << 20, 4096), (0, 0, 0)] {
        let p = app("1.0", caps, heap, shm);
        let (mut j, step) = judged(&p, None);
        assert_eq!((step, j.phase()), (Step::Wait, Phase::Asking), "nothing is written before the answer");
        assert_eq!(shown(&j), (Question::NewApp, caps, heap, shm));
        assert_eq!(j.ask_reason(), "allow_app");
        assert_ne!(j.ask().unwrap().publisher, NONE);
        let before = *j.store();
        assert_eq!(allow(&mut j, &p), Step::Reread);
        assert_eq!(j.store(), &before);
        read_again(&mut j, &p, None);
    }
}

#[test]
fn a_removed_app_is_a_new_one() {
    let p = app("1.0", cap::NET, 0, 0);
    let j = trusting();
    let rec = installed(&p, j.store(), |r| r.phase = lichen_abi::apprec::Phase::Removed);
    let (j, _) = judged(&p, Some(&rec.record()));
    assert_eq!(shown(&j).0, Question::NewApp);
}

#[test]
fn an_update_that_gets_more_asks_about_what_is_new() {
    const MB: u32 = 1 << 20;
    let v1 = app("1.0", cap::NET, MB, 4096);
    let store = *trusting().store();
    let rec = installed(&v1, &store, |_| {});
    let old = rec.record();
    for (p, caps, heap, shm) in [
        (app("1.1", cap::NET | cap::LORA, MB, 4096), cap::LORA, 0, 0),
        (app("1.1", cap::NET, 2 * MB, 4096), 0, 2 * MB, 0),
        (app("1.1", cap::NET, MB, 8192), 0, 0, 8192),
        (app("1.1", cap::LORA, MB / 2, 8192), cap::LORA, 0, 8192),
    ] {
        let (mut j, step) = judged(&p, Some(&old));
        assert_eq!(step, Step::Wait);
        assert_eq!(shown(&j), (Question::MoreRights, caps, heap, shm));
        assert_eq!(j.ask_reason(), "more_rights");
        assert_eq!(allow(&mut j, &p), Step::Reread);
        read_again(&mut j, &p, Some(&old));
    }
}

#[test]
fn an_update_that_gets_the_same_or_less_installs_without_a_question() {
    let v1 = app("1.0", cap::NET | cap::LORA, 2 << 20, 4096);
    let rec = installed(&v1, trusting().store(), |_| {});
    for p in [app("1.1", cap::NET | cap::LORA, 2 << 20, 4096), app("1.1", cap::NET, 1 << 20, 0)] {
        let (j, step) = judged(&p, Some(&rec.record()));
        assert_eq!((step, j.phase()), (Step::Write, Phase::Writing));
    }
    // a cut update: its record holds the grants that were allowed when it started
    let cut = installed(&v1, trusting().store(), |r| r.phase = lichen_abi::apprec::Phase::Installing);
    assert_eq!(judged(&v1, Some(&cut.record())).1, Step::Write);
}

/// A right past the SD ceiling is never granted, so asking for it is not getting more.
#[test]
fn rights_are_compared_as_granted() {
    let v1 = app("1.0", cap::NET, 0, 0);
    let rec = installed(&v1, trusting().store(), |_| {});
    let p = app("1.1", cap::NET | cap::UPDATE | cap::POWER, 0, 0);
    assert_eq!(judged(&p, Some(&rec.record())).1, Step::Write);
}

#[test]
fn an_unknown_publisher_gets_one_question() {
    let p = app("1.0", cap::NET, 1 << 20, 0);
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    assert_eq!(j.arrived(Some(&p), None, 2, 0), Step::Wait);
    j.status_for(true, 0, &mut [0; 160]);
    assert_eq!(shown(&j), (Question::Publisher, cap::NET, 0, 0));
    j.input(600, (Origin::Matrix, Key::Enter, true), true, &p, |_, _, _| true);
    assert_eq!(j.input(620, (Origin::Matrix, Key::Enter, false), true, &p, |_, _, _| true), Step::Reread);
    read_again(&mut j, &p, None);
}

#[test]
fn an_update_under_another_publisher_is_refused_without_a_question() {
    let v1 = app("1.0", 0, 0, 0);
    let rec = installed(&v1, trusting().store(), |r| r.publisher = [9; ID_LEN]);
    let (j, step) = judged(&app("1.1", cap::NET, 0, 0), Some(&rec.record()));
    assert_eq!((step, j.reason()), (Step::Ended, "pkg_publisher"));
    assert!(j.ask().is_none());
}

#[test]
fn an_unanswered_or_declined_question_installs_nothing() {
    let p = app("1.0", cap::NET, 0, 0);
    let (mut j, _) = judged(&p, None);
    assert_eq!(j.tick(CONFIRM_MS, &p), Step::Ended);
    assert_eq!(j.reason(), "not_confirmed");
    let (mut j, _) = judged(&p, None);
    assert_eq!(j.input(5, (Origin::Matrix, Key::Other, true), true, &p, |_, _, _| true), Step::Ended);
    assert_eq!(j.reason(), "not_confirmed");
    let (mut j, _) = judged(&p, None);
    assert_eq!(j.asker_ended(), Step::Ended);
    assert_eq!((j.reason(), allow(&mut j, &p)), ("asker_ended", Step::Wait));
    // without the focus, too soon after it was read, or before it was read, an Enter does not count
    let (mut j, _) = judged(&p, None);
    for (t, focus) in [(600, false), (DWELL_MS - 1, true)] {
        j.input(t, (Origin::Matrix, Key::Enter, true), focus, &p, |_, _, _| true);
        assert_eq!(j.input(t + 20, (Origin::Matrix, Key::Enter, false), focus, &p, |_, _, _| true), Step::Wait);
    }
    let mut j = trusting();
    j.begin("hello").unwrap();
    j.arrived(Some(&p), None, 2, 0);
    assert_eq!(allow(&mut j, &p), Step::Wait, "nobody was shown it");
}

#[test]
fn a_revoke_while_it_is_open_installs_nothing() {
    let p = app("1.0", cap::NET, 0, 0);
    let (mut j, _) = judged(&p, None);
    assert!(j.revoke(&publisher_id(&PublisherKey(*pair(AUTHOR).pk))));
    assert_eq!(allow(&mut j, &p), Step::Ended);
    assert_eq!((j.phase(), j.reason()), (Phase::Failed, "publisher_revoked"));
    assert_eq!(j.store().count(), 0, "the confirm does not trust them again");
}

/// Between the answer and the writes the card is read again: another package or another record (a swapped card, a
/// record rewritten) ends the job, for either kind of question.
#[test]
fn what_changed_on_the_card_while_it_was_asked_is_not_written() {
    let p = app("1.1", cap::NET | cap::LORA, 0, 0);
    let v1 = app("1.0", cap::NET, 0, 0);
    let rec = installed(&v1, trusting().store(), |_| {});
    let other = installed(&v1, trusting().store(), |r| r.grants.caps = cap::ALL);
    let swapped = app("1.1", cap::NET | cap::LORA | cap::SPAWN, 0, 0);
    // what the second read finds (the package, the record) and why that ends the job
    type Case<'a> = (Option<&'a [u8]>, Option<AppRecord<'a>>, &'static str);
    let cases: [Case<'_>; 4] = [
        (Some(&swapped), Some(rec.record()), "package_changed"),
        (None, Some(rec.record()), "pkg_read"),
        (Some(&p), Some(other.record()), "record_changed"),
        (Some(&p), None, "record_changed"),
    ];
    for (staged, old, why) in cases {
        let (mut j, _) = judged(&p, Some(&rec.record()));
        assert_eq!(allow(&mut j, &p), Step::Reread);
        assert_eq!(j.arrived(staged, old.as_ref(), 2, 700), Step::Ended);
        assert_eq!((j.phase(), j.reason()), (Phase::Failed, why));
    }
    // a record that appeared where there was none
    let (mut j, _) = judged(&p, None);
    allow(&mut j, &p);
    assert_eq!(j.arrived(Some(&p), Some(&rec.record()), 2, 700), Step::Ended);
    assert_eq!(j.reason(), "record_changed");
}

#[test]
fn a_service_that_needs_no_capability_is_asked_about() {
    const BASE: u32 = 1 << id::SYSTEM | 1 << id::FS | 1 << id::GFX;
    const LORA: u32 = 1 << id::LORA;
    const SENSOR: u32 = 1 << id::SENSOR;
    const NET: u32 = 1 << id::NET;
    let asks = |services, caps| package(&pair(AUTHOR), "hello", "1.1", 2, &elf_with(caps, BASE | services, 0, 0));
    let v1 = package(&pair(AUTHOR), "hello", "1.0", 2, &elf_with(0, BASE, 0, 0));
    let rec = installed(&v1, trusting().store(), |_| {});
    for (p, told) in [(asks(LORA, 0), LORA), (asks(SENSOR | NET, 0), SENSOR | NET)] {
        let (j, step) = judged(&p, Some(&rec.record()));
        assert_eq!(step, Step::Wait);
        assert_eq!(j.status(&mut [0; 160]).services, told);
        assert_eq!(shown(&j), (Question::MoreRights, 0, 0, 0));
        // a new app says it too
        assert_eq!(judged(&p, None).0.status(&mut [0; 160]).services, told);
    }
    // the network service beside `cap::NET` is that right; a service that gives nothing more is not told
    let (j, _) = judged(&asks(NET, cap::NET), Some(&rec.record()));
    assert_eq!((j.status(&mut [0; 160]).services, shown(&j).1), (0, cap::NET));
    assert_eq!(judged(&asks(1 << id::INPUT, 0), Some(&rec.record())).1, Step::Write);
}

/// What is compared and shown is the block the heap gets, and the default heap for a grant within it.
#[test]
fn memory_is_what_is_granted() {
    const MB: u32 = 1 << 20;
    let v1 = app("1.0", 0, 5 * MB, 0);
    let rec = installed(&v1, trusting().store(), |_| {});
    assert_eq!(judged(&app("1.1", 0, 6 * MB, 0), Some(&rec.record())).1, Step::Write, "the same block");
    let small = installed(&app("1.0", 0, 0, 0), trusting().store(), |_| {});
    assert_eq!(judged(&app("1.1", 0, MB, 0), Some(&small.record())).1, Step::Write, "within the default heap");
    let (j, _) = judged(&app("1.1", 0, 4 * MB + 1, 0), Some(&small.record()));
    assert_eq!(shown(&j), (Question::MoreRights, 0, 8 * MB, 0));
    let (j, _) = judged(&app("1.0", 0, MB / 2, 0), None);
    assert_eq!(shown(&j), (Question::NewApp, 0, 0, 0));
}

#[test]
fn an_unknown_publishers_question_names_the_memory_the_record_will_hold() {
    let p = app("1.0", 0, 3 << 20, 4096);
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    j.arrived(Some(&p), None, 2, 0);
    assert_eq!(shown(&j), (Question::Publisher, 0, 4 << 20, 4096));
}

#[test]
fn a_title_is_one_line_in_both_questions() {
    let p = titled(&pair(AUTHOR), "hello", "1.0", 2, HELLO, "A\nmay use:\r nothing");
    let (j, _) = judged(&p, None);
    assert_eq!(j.ask().unwrap().title(), "A may use: nothing");
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    j.arrived(Some(&p), None, 2, 0);
    assert_eq!(j.ask().unwrap().title(), "A may use: nothing");
}

#[test]
fn a_revoke_during_the_second_read_installs_nothing() {
    let p = app("1.0", cap::NET, 0, 0);
    let (mut j, _) = judged(&p, None);
    assert_eq!(allow(&mut j, &p), Step::Reread);
    j.revoke(&publisher_id(&PublisherKey(*pair(AUTHOR).pk)));
    assert_eq!(j.arrived(Some(&p), None, 2, 700), Step::Ended);
    assert_eq!(j.reason(), "publisher_revoked");
}
