//! Listing a long folder, one entry per request as an app does it (#983): what it reads from the card, and that a listing
//! that goes on where it stopped says what a walk from the start says.
use super::*;

const SYS: Peer = Peer { badge: 9, pid: 9, caps: 0, system: true };

fn ask(j: &mut Jobs, req: FsRequest) -> Result<Option<String>, isize> {
    let mut buf = [0u8; MSG_MAX];
    let len = enc(&req, 3, &mut buf).unwrap();
    let len = j.srv.serve(&SYS, &mut buf, len);
    dec::<FsReply>(&buf[..len]).unwrap().1.map_err(|e| e as isize).map(|r| match r {
        FsReply::Opened { file } => Some(std::format!("{file}")),
        FsReply::Entry(e) => e.map(|e| e.name.into()),
        _ => None,
    })
}

fn folder(path: &str, entries: usize) -> Jobs {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    (0..entries).for_each(|i| put(&mut j, &std::format!("{path}/file-{i:04}.txt"), b"x"));
    j
}

fn open_dir(j: &mut Jobs, path: &str) -> u32 {
    let path = std::format!("/sd{path}");
    ask(j, FsRequest::Open { path: &path, flags: open::READ | open::DIR }).unwrap().unwrap().parse().unwrap()
}

fn next(j: &mut Jobs, dir: u32) -> Option<String> {
    ask(j, FsRequest::ReadDir { dir }).unwrap()
}

/// The sectors read for listing `path` with `n` entries, by `at_once` listings that take turns.
fn cost(path: &str, n: usize, at_once: usize) -> u32 {
    let mut j = folder(path, n);
    let dirs: Vec<u32> = (0..at_once).map(|_| open_dir(&mut j, path)).collect();
    let before = j.card.borrow().reads.get();
    for i in 0..=n {
        let want = (i < n).then(|| std::format!("file-{i:04}.txt"));
        dirs.iter().for_each(|d| assert_eq!(next(&mut j, *d), want));
    }
    j.card.borrow().reads.get() - before
}

#[test]
fn a_listing_reads_as_much_as_the_folder_is_long() {
    for (n, most) in [(64, 4), (200, 30), (1000, 130)] {
        let one = cost("/data/many", n, 1);
        assert!(one <= most, "{n}: {one}");
        let two = cost("/data/many", n, 2);
        assert!(two <= most, "{n}, two at once: {two}");
    }
    assert!(cost("/ext/many", 200, 1) <= 30 && cost("/ext/many", 1000, 1) <= 140);
}
