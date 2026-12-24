//! Changes that wait for the search for free blocks, through the whole path (#982): who waits, who does not, and for how
//! long a read is held up.
use super::inspect::{ask, file_of, restarted};
use super::*;
use std::collections::VecDeque;

const fn peer(pid: u32) -> Peer {
    Peer { badge: pid, pid, caps: 0, system: true }
}
/// The reads of one step of the search, and those of a small request beside it.
const STEP: u32 = 32;
const SMALL: u32 = 12;

/// A badge that just started, with 3 MB of 4 in use on the system volume.
fn started() -> Jobs {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    ask(&mut j, FsRequest::MkDir { path: "/sd/data/app" }).unwrap();
    for i in 0..100 {
        put(&mut j, &std::format!("/data/app/f{i}"), &[7; 28_000]);
    }
    let mut j = restarted(&j);
    ask(&mut j, FsRequest::Stat { path: "/sd/data" }).unwrap();
    j
}

/// One request of `pid`, not asked again.
fn once(j: &mut Jobs, pid: u32, req: FsRequest) -> Result<(), isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = enc(&req, 3, &mut buf).unwrap();
    let len = j.srv.serve(&peer(pid), &mut buf, n);
    dec::<FsReply>(&buf[..len]).unwrap().1.map(drop).map_err(|e| e as isize)
}

const WAIT: Result<(), isize> = Err(err::EINPROGRESS);

#[test]
fn only_changes_of_the_system_volume_wait_for_its_free_blocks() {
    let mut j = started();
    let commands = |j: &Jobs| j.card.borrow().commands.get().1;
    let written = commands(&j);
    assert_eq!(once(&mut j, 1, FsRequest::Open { path: "/sd/data/new", flags: CREATE }), WAIT);
    assert_eq!(once(&mut j, 1, FsRequest::MkDir { path: "/sd/data/dir" }), WAIT);
    assert_eq!(once(&mut j, 1, FsRequest::Remove { path: "/sd/data/app/f1" }), WAIT);
    assert_eq!(once(&mut j, 1, FsRequest::Rename { from: "/sd/data/app/f1", to: "/sd/data/f1" }), WAIT);
    // what needs no search is answered at once
    assert_eq!(once(&mut j, 1, FsRequest::MkDir { path: "/sd/data/app" }), Err(err::EEXIST));
    assert_eq!(once(&mut j, 1, FsRequest::Remove { path: "/sd/data/none" }), Err(err::ENOENT));
    assert_eq!(once(&mut j, 1, FsRequest::Sync), Ok(()));
    assert_eq!(once(&mut j, 1, FsRequest::Open { path: "/sd/data/app/f1", flags: open::READ }), Ok(()));
    assert_eq!(commands(&j), written, "nothing was written yet");
    assert_eq!(once(&mut j, 1, FsRequest::MkDir { path: "/sd/pictures" }), Ok(()), "the bulk volume");
    // and with the search done, everything is
    while j.srv.idle() {}
    assert_eq!(once(&mut j, 1, FsRequest::Rename { from: "/sd/data/app/f2", to: "/sd/data/f2" }), Ok(()));
    let file = file_of(&mut j, FsRequest::Open { path: "/sd/data/new", flags: CREATE });
    ask(&mut j, FsRequest::Write { file, data: b"new" }).unwrap();
    ask(&mut j, FsRequest::Close { file }).unwrap();
    assert_eq!(once(&mut j, 1, FsRequest::Stat { path: "/sd/data/new" }), Ok(()));
}

/// Three programs that save and one that reads, each with its next request in the queue as soon as it has the answer to
/// the one before, as the SDK does it.
#[test]
fn a_read_waits_for_one_step_however_many_changes_wait() {
    let mut j = started();
    let mut queue: VecDeque<u32> = [1, 2, 3, 9].into();
    let (mut worst, mut since, mut asked, mut saved) = (0, 0, 0, 0);
    while saved < 3 {
        let who = queue.pop_front().unwrap();
        let before = j.card.borrow().reads.get();
        let r = match who {
            9 => once(&mut j, 9, FsRequest::Stat { path: "/sd/data/app/f50" }),
            _ => once(&mut j, who, FsRequest::MkDir { path: &std::format!("/sd/data/save{who}") }),
        };
        let reads = j.card.borrow().reads.get() - before;
        match r {
            Err(err::EINPROGRESS) => (since, asked) = (since + reads, asked + 1),
            _ if who == 9 => {
                r.unwrap();
                worst = worst.max(since);
                since = 0;
            }
            _ => {
                r.unwrap();
                saved += 1;
                continue;
            }
        }
        queue.push_back(who);
    }
    std::println!("a read waits for at most {worst} sectors; {asked} requests were asked again");
    assert!(asked > 30, "{asked}");
    assert!((1..=STEP + SMALL).contains(&worst), "{worst}");
}

/// The one whose turn it is ends: another one goes on with the search.
#[test]
fn the_search_goes_on_when_the_program_that_waited_is_gone() {
    let mut j = started();
    assert_eq!(once(&mut j, 1, FsRequest::MkDir { path: "/sd/data/one" }), WAIT);
    let mut asked = 0;
    while once(&mut j, 2, FsRequest::MkDir { path: "/sd/data/two" }) == WAIT {
        asked += 1;
        assert!(asked < 200);
    }
}

/// A job of the kernel that changes the volume waits too, and reads go on; one that only reads does not wait.
#[test]
fn a_job_waits_and_reads_go_on() {
    let mut j = started();
    let (_, status, _) = j.run(|q, _| q.request(Job::Sum, 0, "/data/app/f1").unwrap());
    assert_eq!(status, 0);
    {
        let mut svc = j.svc.borrow_mut();
        svc.host().2.as_mut().unwrap().0.request(Job::Remove, 0, "/data/app/f1").unwrap();
    }
    let mut waits = 0;
    while !j.srv.serve_job(j.client, &JOB_LAY).unwrap() {
        waits += 1;
        assert!(j.card.borrow().reports.is_empty());
        assert_eq!(once(&mut j, 9, FsRequest::Stat { path: "/sd/data/app/f1" }), Ok(()));
    }
    assert!(waits > 5, "{waits}");
    assert_eq!(j.card.borrow_mut().reports.pop().unwrap().1, 0);
    assert_eq!(once(&mut j, 9, FsRequest::Stat { path: "/sd/data/app/f1" }), Err(err::ENOENT));
}

/// A card that fails during the search: the change is not held for ever, it says what is wrong.
#[test]
fn a_change_on_a_failing_card_ends() {
    let mut j = started();
    assert_eq!(once(&mut j, 1, FsRequest::MkDir { path: "/sd/data/one" }), WAIT);
    j.card.borrow_mut().broken = true;
    let mut asked = 0;
    while once(&mut j, 1, FsRequest::MkDir { path: "/sd/data/one" }) == WAIT {
        asked += 1;
        assert!(asked < 3);
    }
}
