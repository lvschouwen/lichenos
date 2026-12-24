//! #960 through the whole path: the check asked for over the wire, on the kernel's real block service.
use super::*;
use crate::server::refuse_job;
use crate::Watch;

/// The card a power cut leaves after a file was written to the bulk volume, in a badge that just started.
fn after_a_cut() -> Jobs {
    let mut j = larger(std::vec![0; 80 * 1024 * SECTOR]);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    let f = file_of(&mut j, FsRequest::Open { path: "/sd/notes.txt", flags: CREATE });
    ask(&mut j, FsRequest::Write { file: f, data: b"kept" }).unwrap();
    ask(&mut j, FsRequest::Close { file: f }).unwrap();
    restarted(&j)
}

/// A card of 40 MiB: on a smaller one the bulk volume becomes FAT12, which has no mark.
fn larger(disk: Vec<u8>) -> Jobs {
    let j = jobs_rig(true);
    {
        let mut c = j.card.borrow_mut();
        c.info.sectors = (disk.len() / SECTOR) as u64;
        c.disk = disk;
    }
    j
}

pub(super) fn restarted(j: &Jobs) -> Jobs {
    larger(j.card.borrow().disk.clone())
}

/// The answer to `req` in `buf`, asked again while a part of it is done, as the SDK does.
fn answer<'b>(j: &mut Jobs, req: FsRequest, buf: &'b mut [u8; MSG_MAX]) -> Result<FsReply<'b>, isize> {
    let len = loop {
        let n = enc(&req, 3, buf).unwrap();
        let len = j.srv.serve(&A, buf, n);
        if !matches!(dec::<FsReply>(&buf[..len]).unwrap().1, Err(e) if e as isize == err::EINPROGRESS) {
            break len;
        }
    };
    dec::<FsReply>(&buf[..len]).unwrap().1.map_err(|e| e as isize)
}

pub(super) fn ask(j: &mut Jobs, req: FsRequest) -> Result<Option<Inspection>, isize> {
    match answer(j, req, &mut [0u8; MSG_MAX])? {
        FsReply::Inspected(i) => Ok(Some(i)),
        _ => Ok(None),
    }
}

pub(super) fn file_of(j: &mut Jobs, req: FsRequest) -> u32 {
    match answer(j, req, &mut [0u8; MSG_MAX]) {
        Ok(FsReply::Opened { file }) => file,
        other => panic!("{other:?}"),
    }
}

fn inspect(j: &mut Jobs, act: Inspect) -> Inspection {
    ask(j, FsRequest::Inspect { act }).unwrap().unwrap()
}

/// Does `act` at every look at the queue.
struct Each<F>(F);
impl<F: FnMut()> Watch for Each<F> {
    fn go_on(&mut self, _: u16) -> bool {
        (self.0)();
        true
    }
}

#[test]
fn a_card_left_open_is_checked_and_closed_and_stays_so_after_a_restart() {
    let mut j = after_a_cut();
    let i = inspect(&mut j, Inspect::Status);
    assert_eq!((i.state, i.unclosed), (InspectState::None, true));
    assert_eq!(inspect(&mut j, Inspect::Start).state, InspectState::Running);
    assert!(j.srv.start_inspection().is_some());
    // a job of the kernel meanwhile (an app to start) is answered, not kept waiting, and does not disturb the check
    let client = j.client;
    j.svc.borrow_mut().host().2.as_mut().unwrap().0.request_load("/apps/x/app.elf").unwrap();
    j.srv.run_inspection(&mut std::vec![0; 8192], &mut Each(|| assert!(refuse_job(client).is_ok())));
    assert_eq!(j.card.borrow_mut().reports.pop(), Some((Job::Load, err::EBUSY as i32, String::new())));
    let i = inspect(&mut j, Inspect::Status);
    assert_eq!((i.state, i.unclosed, i.findings), (InspectState::Clean, false, 0));

    let mut j = restarted(&j);
    let i = inspect(&mut j, Inspect::Status);
    assert_eq!((i.state, i.unclosed), (InspectState::None, false));
    let f = file_of(&mut j, FsRequest::Open { path: "/sd/notes.txt", flags: open::READ });
    assert!(ask(&mut j, FsRequest::Read { file: f, len: 9 }).is_ok());
}

/// The kernel says the card changed: another generation answers ESTALE, which must end the check for good even though the
/// client itself would find its way to the new card.
#[test]
fn another_card_or_a_failing_one_during_the_check_gets_no_write() {
    type Harm = fn(&mut Card);
    let harms: [Harm; 3] = [|c| c.info.generation += 1, |c| c.broken = true, |c| c.info.state = State::Absent];
    for (what, harm) in harms.iter().enumerate() {
        for at in [0, 2, 5] {
            let mut j = after_a_cut();
            assert_eq!(inspect(&mut j, Inspect::Start).state, InspectState::Running);
            j.srv.start_inspection().unwrap();
            let before = j.card.borrow().disk.clone();
            let (card, mut n) = (j.card.clone(), 0);
            let mut watch = Each(|| {
                if n == at {
                    harm(&mut card.borrow_mut());
                }
                n += 1;
            });
            let r = j.srv.run_inspection(&mut std::vec![0; 8192], &mut watch);
            assert!(n > at, "the check is long enough to be disturbed: {n}");
            assert_eq!(r.verdict, crate::Verdict::Failed, "harm {what} at {at}");
            assert!(j.card.borrow().disk == before, "harm {what} at {at}: a write");
        }
    }
}

/// Out and in again between two reads, so that no read fails: the same card, and another one that was left open too.
#[test]
fn a_card_put_back_or_exchanged_during_the_check_gets_no_write() {
    let other = {
        let mut j = after_a_cut();
        ask(&mut j, FsRequest::Remove { path: "/sd/notes.txt" }).unwrap();
        restarted(&j).card.borrow().disk.clone()
    };
    for exchanged in [false, true] {
        for at in [0, 2, 5] {
            let mut j = after_a_cut();
            assert_eq!(inspect(&mut j, Inspect::Start).state, InspectState::Running);
            j.srv.start_inspection().unwrap();
            let now_in = if exchanged { other.clone() } else { j.card.borrow().disk.clone() };
            let (card, mut n) = (j.card.clone(), 0);
            let mut watch = Each(|| {
                if n == at {
                    let mut c = card.borrow_mut();
                    c.info.generation += 1;
                    c.disk = now_in.clone();
                }
                n += 1;
            });
            let r = j.srv.run_inspection(&mut std::vec![0; 8192], &mut watch);
            assert!(n > at, "the check is long enough to be disturbed: {n}");
            assert_eq!(r.verdict, crate::Verdict::Failed, "exchanged {exchanged} at {at}");
            assert!(j.card.borrow().disk == now_in, "exchanged {exchanged} at {at}: a write");
            assert!(inspect(&mut restarted(&j), Inspect::Status).unclosed, "exchanged {exchanged} at {at}");
        }
    }
}

#[test]
fn the_device_tells_its_card_and_its_writes_and_nothing_while_it_does_not_know() {
    let j = jobs_rig(true);
    let mut dev = j.attached();
    let mut s = [0u8; SECTOR];
    dev.read_sectors(1, &mut s).unwrap();
    let first = dev.stamp().unwrap();
    dev.clone().write_sectors(1, &s).unwrap();
    let second = dev.stamp().unwrap();
    assert_eq!((second.generation, second.writes), (first.generation, first.writes + 1), "through any handle");
    j.card.borrow_mut().info.generation += 1;
    assert!(dev.read_sectors(1, &mut s).is_err());
    assert_eq!(dev.stamp(), None, "after a failure");
    assert!(dev.read_sectors(1, &mut s).is_err(), "it is not a device of the new card");
    assert_eq!(dev.stamp().unwrap().generation, first.generation + 1);
}
