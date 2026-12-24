//! #830: sectors cross in runs. What a whole file costs in messages and card commands, and what a run means to the copies
//! and to the count of writes.
use super::inspect::{ask, file_of};
use super::*;

const MB: usize = 1 << 20;

/// Messages to the kernel, and the card's read and write commands.
#[derive(Clone, Copy, Debug)]
struct Cost {
    messages: u32,
    reads: u32,
    writes: u32,
}

fn cost(j: &mut Jobs, f: impl FnOnce(&mut Jobs)) -> Cost {
    let at = |j: &Jobs| (j.calls.get(), j.card.borrow().commands.get());
    let (messages, (reads, writes)) = at(j);
    f(j);
    let now = at(j);
    Cost { messages: now.0 - messages, reads: now.1 .0 - reads, writes: now.1 .1 - writes }
}

/// `len` bytes that tell each place apart.
fn bytes(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i ^ i >> 8 ^ i >> 16) as u8).collect()
}

fn write_file(j: &mut Jobs, path: &str, data: &[u8]) {
    let f = file_of(j, FsRequest::Open { path, flags: CREATE });
    for part in data.chunks(lichen_abi::svc::fs::IO_MAX) {
        ask(j, FsRequest::Write { file: f, data: part }).unwrap();
    }
    ask(j, FsRequest::Close { file: f }).unwrap();
}

fn read_file(j: &mut Jobs, path: &str) -> Vec<u8> {
    let f = file_of(j, FsRequest::Open { path, flags: open::READ });
    let mut all = Vec::new();
    loop {
        let len = lichen_abi::svc::fs::IO_MAX as u16;
        let got = app_call_as(j, &A, FsRequest::Read { file: f, len }).unwrap().1;
        if got.is_empty() {
            break;
        }
        all.extend(got);
    }
    ask(j, FsRequest::Close { file: f }).unwrap();
    all
}

/// Before the runs (`old`), and with them. The bulk volume's writes stay small here: FAT writes what it is given at once.
#[test]
fn what_a_file_of_one_megabyte_costs() {
    // most messages and card commands for: a write and a read on the system volume, the same on the bulk volume
    let most = [
        [(17_000, 4_300), (8_900, 2_300), (39_500, 9_900), (8_400, 2_100)],
        [(640, 640), (430, 430), (9_900, 9_900), (290, 290)],
    ];
    for (old, most) in [true, false].into_iter().zip(most) {
        let mut j = jobs_rig(true);
        j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
        j.card.borrow_mut().old = old;
        let data = bytes(MB);
        let mut costs = Vec::new();
        for path in ["/sd/apps/big", "/sd/big"] {
            costs.push(cost(&mut j, |j| write_file(j, path, &data)));
            let mut got = Vec::new();
            costs.push(cost(&mut j, |j| got = read_file(j, path)));
            assert!(got == data, "{path}");
        }
        for (c, (messages, commands)) in costs.iter().zip(most) {
            assert!(c.messages <= messages && c.reads + c.writes <= commands, "old={old}: {costs:?}");
        }
    }
}

/// The kernel's own put gathers a block before it writes: on the bulk volume every small piece would be a write of its own.
#[test]
fn a_put_on_the_bulk_volume_writes_whole_runs() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    // not a whole number of blocks
    let data = bytes(60_000);
    let c = cost(&mut j, |j| put(j, "/c6/fw.c6img", &data));
    // 15 runs of data, the folders and the table: 69, and 422 with the pieces as they come
    assert!(c.writes <= 80, "{c:?}");
    assert!(read_file(&mut j, "/sd/c6/fw.c6img") == data);
}

#[test]
fn a_long_transfer_goes_in_runs_and_an_old_kernel_gets_the_parts() {
    for (old, messages) in [(false, 3 + 3), (true, 1 + 70 * 4 + 70 * 4)] {
        let mut j = jobs_rig(true);
        j.card.borrow_mut().old = old;
        let mut dev = j.attached();
        let data = bytes(70 * SECTOR);
        let mut got = std::vec![0; data.len()];
        let c = cost(&mut j, |_| {
            dev.write_sectors(33, &data).unwrap();
            dev.read_sectors(33, &mut got).unwrap();
        });
        assert!(got == data && j.card.borrow().disk[33 * SECTOR..103 * SECTOR] == data[..]);
        assert_eq!(c.messages, messages, "old={old}: the first run is refused once, and no other is tried");
        assert_eq!(dev.stamp().unwrap().writes, 70, "each sector counts");
        // nothing at all, not whole sectors, and past the last number there is
        assert_eq!(dev.write_sectors(1, &[]), Ok(()));
        assert_eq!(dev.write_sectors(1, &[0; 100]), Err(BlockError::OutOfRange));
        assert_eq!(dev.read_sectors(u64::MAX - 1, &mut got), Err(BlockError::OutOfRange));
        // over the end of the card: nothing of that run is written
        let before = j.card.borrow().disk.clone();
        assert_eq!(dev.write_sectors(JOB_SECTORS as u64 - 1, &data[..2 * SECTOR]), Err(BlockError::OutOfRange));
        assert!(old || j.card.borrow().disk == before);
    }
}

#[test]
fn a_run_that_is_written_leaves_no_copy_of_any_of_its_sectors() {
    let mut j = jobs_rig(true);
    let mut dev = j.attached();
    let mut s = [0u8; SECTOR];
    for lba in 40..48 {
        dev.read_sectors(lba, &mut s).unwrap();
    }
    // a card that says yes and keeps something else
    dev.write_sectors(41, &[1; 6 * SECTOR]).unwrap();
    j.card.borrow_mut().disk[40 * SECTOR..48 * SECTOR].fill(9);
    let c = cost(&mut j, |_| {
        for lba in 41..47 {
            dev.read_sectors(lba, &mut s).unwrap();
            assert_eq!(s, [9; SECTOR], "sector {lba}");
        }
    });
    assert_eq!(c.messages, 1, "read back with one command");
    dev.read_sectors(40, &mut s).unwrap();
    assert_eq!(s, [0; SECTOR], "its neighbour is still the copy");
}

#[test]
fn sectors_in_a_row_come_together_and_a_bad_one_costs_only_itself() {
    let mut j = jobs_rig(true);
    let data = bytes(64 * SECTOR);
    j.card.borrow_mut().disk[..data.len()].copy_from_slice(&data);
    let mut dev = j.attached();
    let mut s = [0u8; SECTOR];
    let c = cost(&mut j, |_| {
        for lba in 10..34 {
            dev.read_sectors(lba, &mut s).unwrap();
            assert!(s == data[lba as usize * SECTOR..][..SECTOR]);
        }
    });
    assert_eq!(c.reads, 5, "10, 11 to 15, 16 to 23, 24 to 31, 32 to 39");
    // sector 45 is bad: its neighbours read, and the kernel does not give the card up
    j.card.borrow_mut().bad = Some(45);
    for lba in 40..64 {
        assert_eq!(dev.read_sectors(lba, &mut s).is_ok(), lba != 45, "sector {lba}");
        assert!(lba == 45 || s == data[lba as usize * SECTOR..][..SECTOR]);
    }
    assert_eq!((j.card.borrow().info.state, j.card.borrow().reprobes), (State::Ready, 0));
    // the end of the card
    for lba in JOB_SECTORS as u64 - 3..JOB_SECTORS as u64 {
        dev.read_sectors(lba, &mut s).unwrap();
    }
    assert!(dev.read_sectors(JOB_SECTORS as u64, &mut s).is_err());
}
