//! A card that is exchanged under a mounted volume. What fs had not written yet is lost with the old card and never reaches
//! the new one, whichever request comes first.
use super::inspect::{ask, file_of};
use super::*;

/// A card with both volumes and `text` in a file on each, as the badge leaves it.
fn card_with(text: &[u8]) -> Jobs {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    for path in ["/sd/apps/notes.txt", "/sd/notes.txt"] {
        let f = file_of(&mut j, FsRequest::Open { path, flags: CREATE });
        ask(&mut j, FsRequest::Write { file: f, data: text }).unwrap();
        ask(&mut j, FsRequest::Close { file: f }).unwrap();
    }
    j
}

/// The slot holds another card now, and nobody asked for the old one in the last second.
fn exchange(j: &Jobs, disk: Vec<u8>) {
    let mut c = j.card.borrow_mut();
    c.disk = disk;
    c.info.generation += 1;
    c.now += FRESH_US / 1000;
}

#[test]
fn the_new_card_gets_nothing_of_what_the_old_one_missed() {
    let theirs = card_with(b"theirs").card.borrow().disk.clone();
    for first in 0..8 {
        let mut j = card_with(b"ours");
        // open on both volumes, with bytes that are not on the card yet
        let [sys, bulk] = ["/sd/apps/notes.txt", "/sd/notes.txt"].map(|path| {
            let f = file_of(&mut j, FsRequest::Open { path, flags: open::READ | open::WRITE });
            ask(&mut j, FsRequest::Write { file: f, data: &[b'x'; 100] }).unwrap();
            f
        });
        exchange(&j, theirs.clone());
        for _ in 0..4 {
            let _ = match first {
                0 => ask(&mut j, FsRequest::Stat { path: "/sd/notes.txt" }),
                1 => ask(&mut j, FsRequest::Write { file: sys, data: b"more" }),
                2 => ask(&mut j, FsRequest::Write { file: bulk, data: b"more" }),
                3 => ask(&mut j, FsRequest::Close { file: sys }),
                4 => ask(&mut j, FsRequest::Close { file: bulk }),
                5 => ask(&mut j, FsRequest::Sync),
                6 => ask(&mut j, FsRequest::Check { deep: true }),
                _ => ask(&mut j, FsRequest::Inspect { act: Inspect::Status }),
            };
            assert!(j.card.borrow().disk == theirs, "request {first} wrote to the other card");
        }
        // the first request that needs the card finds out, the next one has the new card
        let _ = ask(&mut j, FsRequest::Stat { path: "/sd/nothing" });
        let f = file_of(&mut j, FsRequest::Open { path: "/sd/notes.txt", flags: open::READ });
        assert!(ask(&mut j, FsRequest::Read { file: f, len: 9 }).is_ok(), "request {first}: the new card works");
        assert!(j.card.borrow().disk == theirs);
        // and it takes files on both volumes, in the memory that the old card's mounts used
        for path in ["/sd/apps/new.txt", "/sd/new.txt"] {
            let f = file_of(&mut j, FsRequest::Open { path, flags: CREATE });
            ask(&mut j, FsRequest::Write { file: f, data: path.as_bytes() }).unwrap();
            ask(&mut j, FsRequest::Close { file: f }).unwrap();
        }
        let mut later = super::inspect::restarted(&j);
        for (path, text) in [
            ("/sd/apps/new.txt", "/sd/apps/new.txt"),
            ("/sd/new.txt", "/sd/new.txt"),
            ("/sd/apps/notes.txt", "theirs"),
            ("/sd/notes.txt", "theirs"),
        ] {
            for j in [&mut j, &mut later] {
                let f = file_of(j, FsRequest::Open { path, flags: open::READ });
                assert_eq!(app_call_as(j, &A, FsRequest::Read { file: f, len: 64 }).unwrap().1, text.as_bytes());
                ask(j, FsRequest::Close { file: f }).unwrap();
            }
        }
    }
}
