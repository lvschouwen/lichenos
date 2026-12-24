//! Where the install job takes the package from (#985), end to end: the kernel's steps (`kernel/src/prod/pkginstall.rs`)
//! over a card that is a table of files, the real `Ingress` and staging memory, up to the files that are written.
use super::*;
use crate::appinstall::{elf_path, Flow, Next};
use crate::ingress::Ingress;
use lichen_abi::apprec::{self, Part, Phase as RecPhase};
use lichen_abi::err;
use std::collections::BTreeMap;
use std::string::{String, ToString};

const FOLDER: &str = "/packages/hello.pkg";
const APP: &str = "/apps/hello/app.pkg";
const REC: &str = "/apps/hello/app.rec";
const ELF: &str = "/apps/hello/app.elf";

struct Badge {
    /// A file's bytes, or the error a read of it ends with.
    card: BTreeMap<String, Result<Vec<u8>, isize>>,
    reads: Vec<String>,
    q: Ingress,
    staging: Vec<u8>,
    job: InstallJob,
    prep: Prepared,
}

impl Badge {
    fn new(files: &[(&str, Result<&[u8], isize>)]) -> Badge {
        Badge {
            card: files.iter().map(|(p, d)| (p.to_string(), d.map(<[u8]>::to_vec))).collect(),
            reads: Vec::new(),
            q: Ingress::new(),
            staging: std::vec![0; 64 * 1024],
            job: InstallJob::new(),
            prep: Prepared::empty(),
        }
    }

    /// One file into the staging memory, as `fs` brings it for the kernel; held when it arrived.
    fn read(&mut self, path: &str) -> Result<usize, isize> {
        self.reads.push(path.into());
        self.q.request_record(path).unwrap();
        self.q.take();
        let file = self.card.get(path).cloned().unwrap_or(Err(err::ENOENT));
        for (i, chunk) in file.iter().flat_map(|d| d.chunks(512)).enumerate() {
            self.q.write(&mut self.staging, i as u32 * 512, chunk).unwrap();
        }
        self.q.done(file.is_ok()).unwrap();
        file.map(|_| self.q.held_record().unwrap() as usize)
    }

    /// The record, then the package from where the job looks, then its judgement.
    fn look(&mut self) -> Step {
        let old = self.read(REC).ok().map(|n| self.staging[..n].to_vec());
        self.q.release();
        let got = loop {
            let mut p = [0; JOB_PATH_MAX];
            let n = self.job.pkg_path(&mut p).unwrap();
            match self.read(core::str::from_utf8(&p[..n]).unwrap()) {
                Err(e) if self.job.absent(e as i32) => {}
                r => break r,
            }
        };
        let old = old.as_deref().map(|b| AppRecord::decode(b).unwrap());
        let pkg = got.ok().map(|n| &self.staging[..n]);
        self.job.arrived_with(pkg, old.as_ref(), 2, 0, &mut self.prep)
    }

    fn start(&mut self) -> Step {
        self.job.begin("hello").unwrap();
        self.look()
    }

    /// The owner reads the question and presses Enter; then the kernel reads everything again.
    fn allow(&mut self) -> Step {
        assert_eq!(self.job.phase(), Phase::Asking);
        self.job.status_for(true, 0, &mut [0; 160]);
        let staged = self.staging[..self.q.held_record().unwrap() as usize].to_vec();
        assert_eq!(press(&mut self.job, 0, &staged), Step::Reread);
        self.q.release();
        self.look()
    }

    fn write(&mut self) {
        let (first, second) =
            (&self.prep.first[..usize::from(self.prep.na)], &self.prep.second[..usize::from(self.prep.nb)]);
        let (mut flow, mut put) =
            Flow::begin(&self.prep.span, first, second, &self.prep.sha, &mut self.staging).unwrap();
        loop {
            let mut p = [0; JOB_PATH_MAX];
            let n = match put.part {
                Part::Elf => elf_path(self.job.id(), &mut p),
                Part::Rec => apprec::path(self.job.id(), apprec::REC_FILE, &mut p),
            };
            let path = core::str::from_utf8(&p[..n.unwrap()]).unwrap();
            self.card.insert(path.into(), Ok(self.staging[..put.len as usize].to_vec()));
            match flow.next(true, &mut self.staging) {
                Next::Put(next) => put = next,
                end => break assert_eq!(end, Next::Done),
            }
        }
        self.job.finished(true);
        self.q.release();
    }

    fn installed_version(&self) -> Option<String> {
        let rec = self.card.get(REC)?.clone().unwrap();
        let r = AppRecord::decode(&rec).unwrap();
        assert_eq!(r.phase, RecPhase::Installed);
        assert_eq!(self.card[ELF].as_deref(), Ok(HELLO));
        Some(r.version.into())
    }

    /// The package paths that were read.
    fn looked_at(&self) -> Vec<&str> {
        self.reads.iter().map(String::as_str).filter(|p| *p != REC).collect()
    }
}

/// Either place, and in both the owner's folder first; the file stays where it is, and installing it again says so.
#[test]
fn a_package_installs_from_either_place_and_the_folder_goes_first() {
    let (one, two) = (package(&pair(3), "hello", "1.0.0", 2, HELLO), package(&pair(3), "hello", "2.0.0", 2, HELLO));
    let (one, two) = (one.as_slice(), two.as_slice());
    for (card, version, looked) in [
        (&[(FOLDER, Ok(one))][..], "1.0.0", &[FOLDER, FOLDER][..]),
        (&[(APP, Ok(one))][..], "1.0.0", &[FOLDER, APP, APP][..]),
        (&[(FOLDER, Ok(two)), (APP, Ok(one))][..], "2.0.0", &[FOLDER, FOLDER][..]),
    ] {
        let mut b = Badge::new(card);
        assert_eq!(b.start(), Step::Wait);
        assert_eq!(b.allow(), Step::Write);
        b.write();
        assert_eq!(b.installed_version().as_deref(), Some(version));
        assert_eq!(b.looked_at(), looked, "the second read is of the file that was asked about");
        for (path, bytes) in card {
            assert_eq!(b.card[*path].as_deref().ok(), bytes.ok(), "nothing is moved or deleted");
        }
        // the same file once more
        assert_eq!(b.start(), Step::Ended);
        assert_eq!(b.job.reason(), "pkg_same_version");
        assert_eq!(b.installed_version().as_deref(), Some(version));
    }
}

/// A package in the console's place starts from there, also when another one lies in the folder.
#[test]
fn an_upload_of_the_console_is_what_its_install_takes() {
    let (one, two) = (package(&pair(3), "hello", "1.0.0", 2, HELLO), package(&pair(3), "hello", "2.0.0", 2, HELLO));
    let mut b = Badge::new(&[(FOLDER, Ok(&two)), (APP, Ok(&one))]);
    b.job.begin("hello").unwrap();
    b.job.take_uploaded();
    assert_eq!(b.look(), Step::Wait);
    assert_eq!(b.allow(), Step::Write);
    b.write();
    assert_eq!((b.installed_version().as_deref(), b.looked_at()), (Some("1.0.0"), std::vec![APP, APP]));
    // and the next one from the page looks in the folder again
    assert_eq!(b.start(), Step::Write);
    b.write();
    assert_eq!(b.installed_version().as_deref(), Some("2.0.0"));
}

/// A folder's file that is there and does not read ends the install: what lies in the other place is not taken for it.
#[test]
fn a_file_that_cannot_be_read_is_not_replaced_by_the_other_one() {
    let p = pkg(&pair(3), "hello", 2);
    for e in [err::EIO, err::ENODEV, err::ENOSPC] {
        let mut b = Badge::new(&[(FOLDER, Err(e)), (APP, Ok(&p))]);
        assert_eq!(b.start(), Step::Ended);
        assert_eq!((b.job.reason(), b.looked_at()), ("pkg_read", std::vec![FOLDER]));
    }
    // neither is there
    let mut b = Badge::new(&[]);
    assert_eq!(b.start(), Step::Ended);
    assert_eq!((b.job.reason(), b.looked_at()), ("pkg_read", std::vec![FOLDER, APP]));
}

/// The owner has a file named `packages`: that is no folder with this package, as one that is missing.
#[test]
fn a_file_in_the_folders_place_leaves_the_other_place() {
    let p = pkg(&pair(3), "hello", 2);
    let mut b = Badge::new(&[(FOLDER, Err(err::ENOTDIR)), (APP, Ok(&p))]);
    assert_eq!(b.start(), Step::Wait);
    assert_eq!(b.allow(), Step::Write);
    b.write();
    assert_eq!(b.looked_at(), [FOLDER, APP, APP]);
}

/// The name of the file is not the name inside the package.
#[test]
fn a_file_with_another_apps_name_is_refused_before_anything_is_asked() {
    let p = pkg(&pair(3), "other", 2);
    let mut b = Badge::new(&[(FOLDER, Ok(&p))]);
    assert_eq!(b.start(), Step::Ended);
    assert_eq!(b.job.reason(), "pkg_name");
    assert_eq!(b.card.len(), 1);
}

/// The card is pulled, or exchanged, while the question is open: only the bytes asked about may be written, and a file
/// that went is not made up for by the one in the other place.
#[test]
fn a_card_that_changes_during_the_question_installs_nothing() {
    let (one, two) = (package(&pair(3), "hello", "1.0.0", 2, HELLO), package(&pair(3), "hello", "2.0.0", 2, HELLO));
    let gone = |b: &mut Badge| drop(b.card.remove(FOLDER));
    let pulled = |b: &mut Badge| b.card.values_mut().for_each(|f| *f = Err(err::ENODEV));
    let other = |b: &mut Badge| drop(b.card.insert(FOLDER.into(), Ok(two.clone())));
    type Change<'a> = (&'a dyn Fn(&mut Badge), &'static str);
    let changes: [Change; 3] = [(&gone, "pkg_read"), (&pulled, "pkg_read"), (&other, "package_changed")];
    for (change, why) in changes {
        // the same bytes wait in the other place: even those are not what was asked about
        let mut b = Badge::new(&[(FOLDER, Ok(&one)), (APP, Ok(&one))]);
        assert_eq!(b.start(), Step::Wait);
        change(&mut b);
        assert_eq!(b.allow(), Step::Ended);
        assert_eq!(b.job.reason(), why);
        assert!(!b.looked_at().contains(&APP) && !b.card.contains_key(REC) && !b.card.contains_key(ELF));
    }
}

/// The page that asked is closed between the two places: nothing more is read for it.
#[test]
fn an_install_nobody_follows_does_not_go_on_to_the_second_place() {
    let mut j = InstallJob::new();
    j.begin("hello").unwrap();
    assert_eq!(j.asker_ended(), Step::Wait);
    assert!(!j.absent(err::ENOENT as i32));
    assert_eq!(j.arrived(None, None, 2, 0), Step::Ended);
    assert_eq!(j.reason(), "asker_ended");
}
