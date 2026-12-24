extern crate std;
use super::*;
use lichen_abi::apprec::Grants;
use lichen_abi::manifest::Limits;
use std::collections::BTreeMap;
use std::string::{String, ToString};
use std::vec::Vec;

const FREE: InTheWay = InTheWay { running: false, card: false };
const PAGE: u32 = 0x0101_0007;
const REC: &str = "/apps/tetris/app.rec";
const ELF: &str = "/apps/tetris/app.elf";
const BAD_CARD: i32 = err::EIO as i32;

fn record(phase: Phase) -> Vec<u8> {
    let r = AppRecord {
        phase,
        publisher: [1; 8],
        elf_len: 10,
        elf_sha256: [2; 32],
        grants: Grants {
            caps: 0,
            services: 0,
            limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
            heap_block: 0,
        },
        floor: "1.2",
        version: "1.2",
        title: "Tetris",
    };
    let mut b = [0u8; MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    b[..n].to_vec()
}

/// The badge as a removal sees it. `power` counts down the changes that still last: at 0 the power is gone.
#[derive(Clone)]
struct Badge {
    card: BTreeMap<String, Vec<u8>>,
    mark: Option<String>,
    secrets: bool,
    power: u32,
    /// The card job in flight.
    job: Option<(Job, String, Vec<u8>)>,
    /// The job slot is someone else's; the settings log, the secret store and the card refuse.
    taken: bool,
    log_bad: bool,
    store_bad: bool,
    card_bad: Option<Job>,
}

impl Badge {
    fn new(rec: Option<Vec<u8>>) -> Self {
        let mut card =
            BTreeMap::from([(ELF.to_string(), std::vec![0; 10]), ("/data/tetris/score".to_string(), std::vec![9])]);
        card.extend(rec.map(|r| (REC.to_string(), r)));
        Badge {
            card,
            mark: None,
            secrets: true,
            power: u32::MAX,
            job: None,
            taken: false,
            log_bad: false,
            store_bad: false,
            card_bad: None,
        }
    }

    fn lasts(&mut self) -> bool {
        let on = self.power > 0;
        self.power = self.power.saturating_sub(1);
        on
    }

    fn path(id: &str, part: Part) -> String {
        std::format!("/apps/{id}/{}", if part == Part::Elf { "app.elf" } else { "app.rec" })
    }

    fn start(&mut self, job: Job, path: String, data: &[u8]) -> Result<(), Errno> {
        if self.taken {
            return Err(err::EAGAIN);
        }
        self.job = Some((job, path, data.to_vec()));
        Ok(())
    }

    /// fs does the job in flight.
    fn serve(&mut self) -> (Job, String, i32) {
        let (job, path, data) = self.job.take().unwrap();
        let status = match job {
            _ if self.card_bad == Some(job) => BAD_CARD,
            Job::Put if self.lasts() => {
                self.card.insert(path.clone(), data);
                0
            }
            Job::Remove if !self.card.contains_key(&path) => err::ENOENT as i32,
            Job::Remove if self.lasts() => {
                self.card.remove(&path);
                0
            }
            _ => 0,
        };
        (job, path, status)
    }

    /// Run `job` from its record read to its end.
    fn run(&mut self, job: &mut RemoveJob) -> Do {
        let mut rec = [0u8; MAX_LEN];
        let old = self.card.get(&Badge::path(job.id(), Part::Rec)).cloned();
        let status = if old.is_some() { 0 } else { err::ENOENT as i32 };
        let mut step = job.record(status, old.as_deref(), &mut rec).unwrap();
        loop {
            if let Some(end) = job.act(step, &rec, self) {
                assert!(!job.busy());
                return end;
            }
            assert!(job.busy());
            let (kind, path, status) = self.serve();
            step = job.stepped(kind, &path, status).unwrap();
        }
    }

    /// The power comes back: a new job over what lasted, as the kernel's first pass does it.
    fn restart(&mut self) {
        self.power = u32::MAX;
        if let Some(id) = self.mark.clone() {
            let mut job = RemoveJob::new();
            job.begin(Kind::Resume, 0, &id, FREE).unwrap();
            self.run(&mut job);
        }
    }

    /// Nothing is left but the data.
    fn no_trace(&self) -> bool {
        !self.card.contains_key(REC) && !self.card.contains_key(ELF) && !self.secrets
    }

    fn phase(&self) -> Option<Phase> {
        self.card.get(REC).map(|r| AppRecord::decode(r).unwrap().phase)
    }

    fn whole(&self) -> bool {
        self.phase() == Some(Phase::Installed) && self.card.contains_key(ELF) && self.secrets
    }

    fn gone(&self) -> bool {
        self.phase() == Some(Phase::Removed) && !self.card.contains_key(ELF) && !self.secrets
    }
}

impl World for Badge {
    fn mark(&mut self, id: &str) -> bool {
        if !self.log_bad && self.lasts() {
            self.mark = Some(id.to_string());
        }
        !self.log_bad
    }
    fn unmark(&mut self) {
        if self.lasts() {
            self.mark = None;
        }
    }
    fn put(&mut self, id: &str, rec: &[u8]) -> Result<(), Errno> {
        self.start(Job::Put, Badge::path(id, Part::Rec), rec)
    }
    fn remove(&mut self, id: &str, part: Part) -> Result<(), Errno> {
        self.start(Job::Remove, Badge::path(id, part), &[])
    }
    fn purge(&mut self, _: &str) -> bool {
        if !self.store_bad && self.lasts() {
            self.secrets = false;
        }
        !self.store_bad
    }
}

fn asked(id: &str) -> RemoveJob {
    let mut job = RemoveJob::new();
    assert_eq!(job.ask(PAGE, id, FREE), Ok(Ask::Start));
    job
}

#[test]
fn a_removal_leaves_the_floor_and_the_data_and_its_caller_hears_the_end_once() {
    let mut b = Badge::new(Some(record(Phase::Installed)));
    let mut job = asked("tetris");
    assert_eq!(job.ask(PAGE, "tetris", FREE), Err(err::EINPROGRESS));
    assert_eq!(b.run(&mut job), Do::Done { gone: true });
    assert!(b.gone() && b.mark.is_none());
    assert_eq!(AppRecord::decode(&b.card[REC]).unwrap().floor, "1.2");
    assert!(b.card.contains_key("/data/tetris/score"));
    assert_eq!(job.ask(PAGE, "tetris", FREE), Ok(Ask::Removed));
    assert_eq!(job.ask(PAGE, "tetris", FREE), Ok(Ask::Start), "the next question is a new removal");
}

/// #892: whatever change the power goes at, the next start leaves the app whole or finishes its removal.
#[test]
fn a_cut_anywhere_leaves_the_app_as_it_was_or_gone_after_the_next_start() {
    let (mut kept, mut finished) = (0, 0);
    for power in 0..8 {
        let mut b = Badge::new(Some(record(Phase::Installed)));
        b.power = power;
        b.run(&mut asked("tetris"));
        b.restart();
        assert!(b.whole() != b.gone(), "cut after {power} changes");
        assert_eq!(b.mark, None, "cut after {power} changes");
        kept += u32::from(b.whole());
        finished += u32::from(b.gone());
    }
    // before the note, before the tombstone; then the tombstone, the image, the secrets, the note's end and past it
    assert_eq!((kept, finished), (2, 6));
}

/// #892: an app whose record does not decode goes completely, secrets and pin included; a cut before the first change
/// leaves it, and one after that is finished.
#[test]
fn an_app_with_a_broken_record_is_removed_completely_whatever_is_cut() {
    for rec in [std::vec![0xAB; 40], Vec::new()] {
        for power in 0..8 {
            let mut b = Badge::new(Some(rec.clone()));
            b.power = power;
            b.run(&mut asked("tetris"));
            b.restart();
            let whole = b.card.contains_key(REC) && b.card.contains_key(ELF) && b.secrets;
            assert_eq!((whole, b.no_trace()), (power == 0, power != 0), "cut after {power} changes");
            assert!(b.mark.is_none() && b.card.contains_key("/data/tetris/score"));
        }
        // what the flash will not forget keeps the app: nothing is removed that would hide what stayed
        let mut b = Badge::new(Some(rec));
        b.store_bad = true;
        assert_eq!(b.run(&mut asked("tetris")), Do::Failed(err::EIO));
        assert!(b.card.contains_key(REC) && b.card.contains_key(ELF));
        b.store_bad = false;
        b.restart();
        assert!(b.no_trace() && b.mark.is_none());
    }
}

/// An app that was installed again after a cut is not the one the note is about.
#[test]
fn a_note_left_behind_never_removes_an_app_that_is_installed() {
    for phase in [Phase::Installed, Phase::Installing] {
        let mut b = Badge::new(Some(record(phase)));
        b.mark = Some("tetris".into());
        b.restart();
        assert_eq!((b.phase(), b.card.contains_key(ELF), b.secrets), (Some(phase), true, true));
        assert_eq!(b.mark, None);
    }
    // another card, without the app; and one that cannot be read keeps the note for a later start
    let mut b = Badge::new(None);
    b.mark = Some("tetris".into());
    b.restart();
    assert!(b.card.contains_key(ELF) && b.mark.is_none());
    let mut job = RemoveJob::new();
    job.begin(Kind::Resume, 0, "tetris", FREE).unwrap();
    assert_eq!(job.record(BAD_CARD, None, &mut [0; MAX_LEN]), Some(Do::Failed(err::EIO)));
}

#[test]
fn a_step_that_fails_is_told_and_the_next_start_looks_again() {
    // nothing was changed: no note could be made, or the slot was taken
    let mut b = Badge::new(Some(record(Phase::Installed)));
    b.log_bad = true;
    let mut job = asked("tetris");
    assert_eq!(b.run(&mut job), Do::Failed(err::EIO));
    assert!(b.whole());
    assert_eq!(job.ask(PAGE, "tetris", FREE), Err(err::EIO));
    (b.log_bad, b.taken) = (false, true);
    assert_eq!(b.run(&mut asked("tetris")), Do::Failed(err::EAGAIN));
    assert!(b.whole());
    // the tombstone could not be written: the app stays
    b.taken = false;
    b.card_bad = Some(Job::Put);
    assert_eq!(b.run(&mut asked("tetris")), Do::Failed(err::EIO));
    b.restart();
    assert!(b.whole() && b.mark.is_none());
    // the image could not be removed, then the secrets could not be forgotten: finished later
    b.card_bad = Some(Job::Remove);
    assert_eq!(b.run(&mut asked("tetris")), Do::Failed(err::EIO));
    b.card_bad = None;
    b.store_bad = true;
    b.restart();
    assert!(!b.card.contains_key(ELF) && b.secrets && b.mark.is_some());
    b.store_bad = false;
    b.restart();
    assert!(b.gone() && b.mark.is_none());
}

#[test]
fn what_cannot_be_removed_is_refused_before_anything_starts() {
    let mut job = RemoveJob::new();
    assert_eq!(job.ask(PAGE, "tetris", InTheWay { running: true, card: false }), Err(err::EBUSY), "it runs");
    for id in ["", "..", ".", ".hid", "a/b", "../sys", "Tetris"] {
        assert_eq!(job.ask(PAGE, id, FREE), Err(err::ENOENT), "{id}");
    }
    assert!(!job.busy());
    // one at a time: another app, another process
    assert_eq!(job.ask(PAGE, "tetris", FREE), Ok(Ask::Start));
    assert_eq!(job.ask(PAGE, "notes", FREE), Err(err::EAGAIN));
    assert_eq!(job.ask(PAGE + 1, "tetris", FREE), Err(err::EAGAIN));
    assert_eq!(job.begin(Kind::Forget, 0, "tetris", FREE), Err(err::EAGAIN));
    job.cancel();
    assert_eq!(job.ask(PAGE, "notes", FREE), Ok(Ask::Start));
}

/// #892: one of the two at a time. The second is told to come back, and changes nothing.
#[test]
fn a_removal_and_an_install_never_run_beside_each_other() {
    let mut job = RemoveJob::new();
    assert_eq!(
        job.ask(PAGE, "tetris", InTheWay { running: false, card: true }),
        Err(err::EAGAIN),
        "it is being installed"
    );
    assert!(!job.busy() && job.make_way());
    assert_eq!(job.ask(PAGE, "tetris", FREE), Ok(Ask::Start));
    assert!(!job.make_way(), "no install starts now");
    // the install's own slot check is behind it: a step that finds the slot taken ends the removal, the app is whole
    let mut b = Badge::new(Some(record(Phase::Installed)));
    b.taken = true;
    assert_eq!(b.run(&mut job), Do::Failed(err::EAGAIN));
    b.taken = false;
    b.restart();
    assert!(b.whole() && job.make_way());
}

/// The end is for the process that asked, about the app it asked about, and not across an install.
#[test]
fn an_end_nobody_heard_is_told_to_nobody_else() {
    let end = |job: &mut RemoveJob| Badge::new(None).run(job);
    let mut job = asked("tetris");
    end(&mut job);
    assert_eq!(job.ask(PAGE + 1, "tetris", FREE), Ok(Ask::Start));
    let mut job = asked("tetris");
    end(&mut job);
    assert_eq!(job.ask(PAGE, "notes", FREE), Ok(Ask::Start));
    let mut job = asked("tetris");
    end(&mut job);
    assert!(job.make_way());
    assert_eq!(job.ask(PAGE, "tetris", FREE), Ok(Ask::Start));
}

#[test]
fn a_job_of_someone_else_is_no_step_of_a_removal() {
    let mut job = asked("tetris");
    assert_eq!(job.stepped(Job::Put, REC, 0), None, "the record is still being read");
    let mut rec = [0u8; MAX_LEN];
    assert!(matches!(job.record(0, Some(&record(Phase::Installed)), &mut rec), Some(Do::Tombstone(_))));
    assert_eq!(job.record(0, None, &mut rec), None, "read once");
    assert_eq!(job.stepped(Job::Remove, REC, 0), None);
    assert_eq!(job.stepped(Job::Put, "/apps/notes/app.rec", 0), None);
    assert_eq!(job.stepped(Job::Put, REC, err::ENOENT as i32), Some(Do::Failed(err::ENOENT)), "a put has to work");
}

#[test]
fn the_console_clears_what_the_page_may_not() {
    let forget = |rec: Option<Vec<u8>>| {
        let mut b = Badge::new(rec);
        let mut job = RemoveJob::new();
        job.begin(Kind::Forget, 0, "tetris", FREE).unwrap();
        (b.run(&mut job), b.card.contains_key(REC))
    };
    assert_eq!(forget(Some(record(Phase::Installed))), (Do::Failed(err::EINVAL), true));
    assert_eq!(forget(None), (Do::Failed(err::EINVAL), false));
    assert_eq!(forget(Some(record(Phase::Removed))), (Do::Done { gone: true }, false));
    assert_eq!(forget(Some(std::vec![0xAB; 40])), (Do::Done { gone: true }, false));
    // an app copied by hand only loses its image, and needs no note
    let mut b = Badge::new(None);
    b.log_bad = true;
    assert_eq!(b.run(&mut asked("tetris")), Do::Done { gone: true });
    assert!(!b.card.contains_key(ELF));
}
