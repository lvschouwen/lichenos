//! #830: the sectors the client keeps, through the whole path and against a card that is written, fails and is exchanged.
use super::inspect::{ask, file_of, restarted};
use super::*;
use crate::blkclient::cache::{Cache, LINES};

/// Sectors read from the card so far.
fn reads(j: &Jobs) -> u32 {
    j.card.borrow().reads.get()
}

fn pass(j: &Jobs, us: u64) {
    j.card.borrow_mut().now += us.div_ceil(1000);
}

/// How many entries `path` lists, one request each, as an app reads them.
fn list(j: &mut Jobs, path: &str) -> Result<usize, isize> {
    let dir = file_of(j, FsRequest::Open { path, flags: open::READ | open::DIR });
    let mut buf = [0u8; MSG_MAX];
    let mut n = 0;
    loop {
        let len = enc(&FsRequest::ReadDir { dir }, 3, &mut buf).unwrap();
        let len = j.srv.serve(&A, &mut buf, len);
        match dec::<FsReply>(&buf[..len]).unwrap().1 {
            Ok(FsReply::Entry(Some(_))) => n += 1,
            Ok(_) => break,
            Err(e) => return Err(e as isize),
        }
    }
    ask(j, FsRequest::Close { file: dir }).map(|_| n)
}

/// A card with `n` apps in `/apps` and as many files beside it on the bulk volume, in a badge that just started.
fn with_apps(n: usize) -> Jobs {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    ask(&mut j, FsRequest::MkDir { path: "/sd/pictures" }).unwrap();
    for i in 0..n {
        ask(&mut j, FsRequest::MkDir { path: &std::format!("/sd/apps/app-{i:03}") }).unwrap();
        let f =
            file_of(&mut j, FsRequest::Open { path: &std::format!("/sd/pictures/picture-{i:03}.jpg"), flags: CREATE });
        ask(&mut j, FsRequest::Close { file: f }).unwrap();
    }
    restarted(&j)
}

#[test]
fn a_folder_is_read_from_the_card_once_and_not_once_for_each_entry() {
    let mut j = with_apps(64);
    assert!(ask(&mut j, FsRequest::Stat { path: "/sd/apps" }).is_ok(), "mounted");
    // without the copies: about 2,000 and 260
    for (path, most) in [("/sd/apps", 30), ("/sd/pictures", 30)] {
        let before = reads(&j);
        assert_eq!(list(&mut j, path), Ok(64));
        assert!(reads(&j) - before <= most, "{path}: {} sectors", reads(&j) - before);
        let before = reads(&j);
        assert_eq!(list(&mut j, path), Ok(64));
        assert_eq!(reads(&j) - before, 0, "{path}: again at once");
        pass(&j, FRESH_US);
        let before = reads(&j);
        assert_eq!(list(&mut j, path), Ok(64));
        assert_eq!(reads(&j) - before, 1, "{path}: later, one read says that the card is still there");
    }
}

#[test]
fn a_card_that_was_pulled_is_missed_within_a_second() {
    let mut j = with_apps(3);
    assert_eq!(list(&mut j, "/sd/apps"), Ok(3));
    {
        let mut c = j.card.borrow_mut();
        (c.info.state, c.info.sectors) = (State::Absent, 0);
        c.info.generation += 1;
    }
    pass(&j, FRESH_US);
    let dir = ask(&mut j, FsRequest::Stat { path: "/sd/apps/app-000" });
    assert!(dir.is_err(), "the first look after it");
    assert_eq!(ask(&mut j, FsRequest::Stat { path: "/sd/apps/app-000" }), Err(err::ENODEV));
}

#[test]
fn after_a_write_the_next_read_is_the_cards_own_word() {
    let j = jobs_rig(true);
    let mut dev = j.attached();
    let mut s = [0u8; SECTOR];
    dev.read_sectors(5, &mut s).unwrap();
    dev.clone().write_sectors(5, &[1; SECTOR]).unwrap();
    // a card that says yes and keeps something else: the file system's look after a write has to see it
    j.card.borrow_mut().disk[5 * SECTOR] = 9;
    dev.read_sectors(5, &mut s).unwrap();
    assert_eq!((s[0], s[1]), (9, 1));
    // the same for a write that failed half way
    j.card.borrow_mut().broken = true;
    assert!(dev.write_sectors(5, &[2; SECTOR]).is_err());
    j.card.borrow_mut().broken = false;
    j.card.borrow_mut().disk[5 * SECTOR] = 7;
    dev.read_sectors(5, &mut s).unwrap();
    assert_eq!(s[0], 7);
}

#[test]
fn after_a_mount_a_failure_a_reset_and_without_a_clock_the_card_is_read() {
    let j = jobs_rig(true);
    let mut dev = j.attached();
    let mut s = [0u8; SECTOR];
    let look = |dev: &mut BlkDev<'static, Wire>, s: &mut [u8; SECTOR]| {
        let before = reads(&j);
        dev.read_sectors(3, s).unwrap();
        reads(&j) - before
    };
    assert_eq!((look(&mut dev, &mut s), look(&mut dev, &mut s)), (1, 0));
    let _ = j.attached();
    assert_eq!((look(&mut dev, &mut s), look(&mut dev, &mut s)), (1, 0), "a mount");
    j.card.borrow_mut().broken = true;
    assert!(dev.read_sectors(4, &mut [0; SECTOR]).is_err());
    j.card.borrow_mut().broken = false;
    // the card is well again before anybody asks for the kept sector
    dev.clone().read_sectors(9, &mut [0; SECTOR]).unwrap();
    assert_eq!((look(&mut dev, &mut s), look(&mut dev, &mut s)), (1, 0), "a failure");
    // asked to look at the card again, the kernel may find another one
    j.client.borrow_mut().reset();
    assert_eq!((look(&mut dev, &mut s), look(&mut dev, &mut s)), (1, 0), "a reset");
    j.card.borrow_mut().now = NO_CLOCK;
    assert_eq!((look(&mut dev, &mut s), look(&mut dev, &mut s)), (1, 1), "no clock");
}

/// A sector that went bad under the mounted volume, after it was read: a check is about the card, not about the copies.
#[test]
fn a_check_reads_the_card_itself() {
    let mut j = with_apps(40);
    assert_eq!(list(&mut j, "/sd/pictures"), Ok(40));
    {
        // the folder's sectors, where the names stand
        let mut c = j.card.borrow_mut();
        let name = b"p\0i\0c\0t\0u\0";
        let at: Vec<usize> = (0..c.disk.len() / SECTOR)
            .filter(|i| c.disk[i * SECTOR..(i + 1) * SECTOR].windows(name.len()).any(|w| w == name))
            .collect();
        assert!(at.len() > 2);
        for i in at {
            c.disk[i * SECTOR..(i + 1) * SECTOR].fill(0xFF);
        }
    }
    assert_eq!(list(&mut j, "/sd/pictures"), Ok(40), "from the copies");
    let (_, report) = j.srv.check(false).unwrap();
    assert!(!report.unwrap().clean());
}

/// Thousands of reads, writes, failures and exchanged cards in any order, through two handles: a read that succeeds
/// brings what the card in the slot holds, and an old card's handle neither reads nor writes the new one.
#[test]
fn whatever_happens_a_read_is_what_the_card_holds() {
    let j = jobs_rig(true);
    let mut devs = [j.attached(), j.attached()];
    let mut seed = 0x2545_F491u32;
    let mut any = |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % n
    };
    let (mut good, mut hits) = (0, 0);
    let mut buf = [0u8; 8 * SECTOR];
    for step in 0..30_000u32 {
        let dev = &mut devs[any(2) as usize];
        // 60 sectors, more than there are lines, half of the reads in the first ten
        let lba = u64::from(if any(2) == 0 { any(10) } else { any(60) });
        let at = lba as usize * SECTOR;
        match any(20) {
            0..=11 => {
                let len = if any(6) == 0 { (2 + any(7) as usize) * SECTOR } else { SECTOR };
                let before = reads(&j);
                if dev.read_sectors(lba, &mut buf[..len]).is_ok() {
                    assert!(buf[..len] == j.card.borrow().disk[at..at + len], "step {step}: sector {lba}");
                    good += 1;
                    hits += u32::from(reads(&j) == before);
                }
            }
            12..=15 => {
                let len = (1 + any(3) as usize) * SECTOR;
                let _ = dev.write_sectors(lba, &std::vec![step as u8; len]);
            }
            16 | 17 => pass(&j, u64::from(any(700)) * 1000),
            18 => {
                // one transfer fails, whatever it is; the next one works
                j.card.borrow_mut().broken = true;
                assert!(dev.write_sectors(lba, &[0xEE; SECTOR]).is_err());
                j.card.borrow_mut().broken = false;
                let _ = dev.read_sectors(lba, &mut buf[..2 * SECTOR]);
            }
            _ => {
                // another card, noticed at the latest when the copies are too old
                let fill = any(256) as u8;
                {
                    let mut c = j.card.borrow_mut();
                    c.disk[..70 * SECTOR].fill(fill);
                    c.info.generation += 1;
                }
                pass(&j, FRESH_US);
                for _ in 0..3 {
                    assert!(dev.write_sectors(lba, &[!fill; SECTOR]).is_err());
                    assert!(dev.read_sectors(any(60).into(), &mut buf[..SECTOR]).is_err());
                    assert!(dev.read_sectors(lba, &mut buf[..2 * SECTOR]).is_err());
                }
                assert!(j.card.borrow().disk[..70 * SECTOR].iter().all(|b| *b == fill), "step {step}");
                devs = [j.attached(), j.attached()];
            }
        }
    }
    assert!(good > 10_000 && hits > 1_000, "{good} reads, {hits} from the copies");
}

#[test]
fn the_line_that_was_not_used_for_the_longest_time_goes_first() {
    let mut c = Cache::new();
    let sector = |i: u64| [i as u8; SECTOR];
    for i in 0..LINES as u64 {
        assert!(c.get(i).is_none());
        c.put(i, &sector(i));
    }
    assert!(c.get(0).is_some_and(|s| *s == sector(0)), "used again");
    c.put(100, &sector(100));
    assert!(c.get(1).is_none() && c.get(0).is_some() && c.get(2).is_some());
    c.forget(2);
    c.put(101, &sector(101));
    assert!(c.get(2).is_none() && (3..LINES as u64).all(|i| c.get(i).is_some()), "a free line is taken first");
    c.put(101, &sector(7));
    assert!(c.get(101).is_some_and(|s| *s == sector(7)), "one line for a sector");
    c.put(u64::MAX, &sector(1));
    assert!(c.get(u64::MAX).is_none(), "no number is left for a sector there");
    c.put(5, &[0; 4]);
    assert!(c.get(5).is_some_and(|s| *s == sector(5)), "part of a sector is not kept");
    c.clear();
    assert!((0..102).all(|i| c.get(i).is_none()));
}
