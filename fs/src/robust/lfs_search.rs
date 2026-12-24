//! The search for free blocks of the system volume (#982) at its real size: how much one step reads, and that the changes
//! that wait for it never search the whole volume themselves. Counted in read calls of the device, as `lfs_count`.

use super::lfs_big::Sparse;
use super::lfs_count::{filled, put, B, STEP};
use crate::backend::Backend;
use crate::LfsToken;
use std::format;

/// As the server lets a change wait: the steps and the reads that took.
fn wait(dev: &Sparse, b: &mut B<'_>) -> (u32, u64) {
    let (mut steps, start) = (0, dev.calls());
    while b.must_wait("/", true) {
        let r = dev.calls();
        b.search_step().unwrap();
        assert!(dev.calls() - r <= STEP, "{} reads in one step", dev.calls() - r);
        steps += 1;
    }
    (steps, dev.calls() - start)
}

#[test]
fn a_step_is_short_and_the_changes_after_it_need_no_search() {
    // (MB in use, reads of the whole search)
    for (mb, whole) in [(10, 1_800), (100, 15_000)] {
        let dev = filled(mb);
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        let (steps, reads) = wait(&dev, &mut b);
        std::println!("{mb} MB: {steps} steps, {reads} reads");
        assert!(steps > 40 && reads <= whole, "{mb} MB: {steps} steps, {reads} reads");
        let r = dev.calls();
        put(&mut b, "/first", 4000);
        assert!(dev.calls() - r < whole / 10, "{mb} MB: {} reads in the first save", dev.calls() - r);
    }
}

/// The volume that made whole searches come back in every fourth save: a hole after every small file.
#[test]
fn a_volume_with_holes_is_not_searched_inside_a_save() {
    let dev = filled(100);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    for i in 0..9000 {
        if i % 64 == 0 {
            b.mkdir(&format!("/x{}", i / 64)).unwrap();
        }
        put(&mut b, &format!("/x{}/g{i}", i / 64), 90_000);
    }
    (0..9000).step_by(2).for_each(|i| b.remove(&format!("/x{}/g{i}", i / 64)).unwrap());
    b.unmount().unwrap();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    let (mut searches, mut waited, mut worst) = (0, 0, 0);
    for _ in 0..3000 {
        let (steps, reads) = wait(&dev, &mut b);
        searches += u32::from(steps > 0);
        waited += reads;
        let r = dev.calls();
        put(&mut b, "/note.tmp", 20_000);
        b.rename("/note.tmp", "/note").unwrap();
        worst = worst.max(dev.calls() - r);
    }
    std::println!("3000 saves of 20 KB: {searches} searches in steps, {waited} reads; at most {worst} in a save");
    assert!((1..=3).contains(&searches), "{searches}");
    // the root is written anew now and then
    assert!(worst < 5000 && waited > 50_000, "{worst} in a save, {waited} for a whole search");
}
