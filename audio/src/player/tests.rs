use super::*;
use crate::service::tests::{Fake, Rig, A, B};
use lichen_abi::err;
use lichen_abi::svc::audio::VOLUME_MAX;
use std::vec::Vec;

/// The kernel's side: three blocks at most, one played every 10 ms, and the rules of START and STOP.
struct Kernel {
    status: Status,
    /// STATUS does not answer.
    deaf: bool,
    /// The number the next block must have; None without a START.
    want: Option<u32>,
    block: Block,
    heard: Vec<i16>,
    calls: Vec<&'static str>,
    now: u64,
    /// Core 0 looks at the block right after START, before the process goes on.
    quick: bool,
}

impl Kernel {
    fn new(focus: u32) -> Kernel {
        Kernel {
            status: Status { present: true, focus, ..Status::default() },
            deaf: false,
            want: None,
            block: Block::new(),
            heard: Vec::new(),
            calls: Vec::new(),
            now: 1_000_000,
            quick: false,
        }
    }
    /// One look at the block; true when it was taken.
    fn take(&mut self) -> bool {
        let seq = self.block.seq.load(core::sync::atomic::Ordering::Acquire);
        if !self.status.present || self.want != Some(seq) {
            return false;
        }
        self.heard.extend(self.block.samples);
        self.want = Some(next_seq(seq));
        self.status.taken = seq;
        true
    }
    fn starts(&self) -> usize {
        self.calls.iter().filter(|c| **c == "start").count()
    }
}

impl Output for Kernel {
    fn status(&mut self) -> Result<Status, isize> {
        if self.deaf {
            Err(err::EPERM)
        } else {
            Ok(self.status)
        }
    }
    fn start(&mut self) -> Result<(), isize> {
        self.calls.push("start");
        if !self.status.present {
            return Err(err::ENODEV);
        }
        if self.want.is_some() {
            return Err(err::EBUSY);
        }
        (self.want, self.status.taken) = (Some(1), 0);
        if self.quick {
            self.take();
        }
        Ok(())
    }
    fn stop(&mut self) -> Result<(), isize> {
        self.calls.push("stop");
        (self.want, self.status.taken) = (None, 0);
        Ok(())
    }
    fn block(&mut self) -> &mut Block {
        &mut self.block
    }
    fn now(&mut self) -> u64 {
        self.now
    }
}

/// Wakes the player for each block the kernel took, until it wants to sleep for ever; how many blocks that were.
fn play(p: &mut Player, svc: &mut Service<Fake>, k: &mut Kernel) -> usize {
    let mut n = 0;
    while p.pass(svc, k, Woke::Output) != Wait::Forever {
        k.now += BLOCK_US as u64;
        n += usize::from(k.take());
        assert!(n < 10_000, "it never ends");
    }
    n
}

/// A stream of A's that is `samples` of `level` long and then over.
fn sound(r: &mut Rig, samples: usize, level: i16) {
    let a = r.app(A, 48_000);
    assert_eq!(r.ring(a, 0).push(&std::vec![level; samples]), samples);
    r.start(a, 0, true);
}

#[test]
fn a_sound_is_started_played_whole_and_stopped() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Output), Wait::Forever);
    assert!(k.calls.is_empty(), "nothing to play, nothing to start");
    sound(&mut r, 2000, 5000);
    let n = play(&mut p, &mut r.svc, &mut k);
    assert_eq!(k.calls, ["start", "stop"]);
    assert_eq!(k.heard.len(), n * SAMPLES);
    let full = k.heard.iter().filter(|s| **s == 5000).count();
    assert!((1700..=2000).contains(&full), "all of it but its fades: {full}");
    assert_eq!(k.heard.last(), Some(&0));
    assert_eq!(p.take_played(), None, "a short one says nothing");
}

#[test]
fn a_block_is_not_touched_before_the_kernel_took_it() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    sound(&mut r, 4000, 5000);
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Output), Wait::Micros(ASK_AGAIN_US));
    let (seq, before) = (1, k.block.samples);
    for woke in [Woke::Other, Woke::Output, Woke::Other] {
        assert_eq!(p.pass(&mut r.svc, &mut k, woke), Wait::Micros(ASK_AGAIN_US));
        assert_eq!((k.block.seq.load(core::sync::atomic::Ordering::Relaxed), k.block.samples), (seq, before));
    }
    assert!(k.take());
    p.pass(&mut r.svc, &mut k, Woke::Other);
    assert_eq!(k.block.samples, before, "a client's wake asks nothing of the kernel");
    p.pass(&mut r.svc, &mut k, Woke::Output);
    assert_eq!(k.block.seq.load(core::sync::atomic::Ordering::Relaxed), 2);
}

#[test]
fn the_kernel_never_takes_the_last_block_of_the_sound_before() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    k.quick = true;
    let a = r.app(A, 48_000);
    for level in [5000, 9000] {
        k.heard.clear();
        // over within its first block, which therefore still lies there with number 1
        r.ring(a, 0).push(&[level; 300]);
        r.start(a, 0, true);
        assert_eq!(play(&mut p, &mut r.svc, &mut k), 1);
        assert_eq!(k.heard.len(), SAMPLES);
        let loudest = k.heard.iter().max().copied().unwrap_or(0);
        assert!((level / 2..=level).contains(&loudest), "{level}: {loudest}");
    }
}

#[test]
fn a_lost_signal_is_made_up_for_while_clients_keep_asking() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    sound(&mut r, 4000, 5000);
    p.pass(&mut r.svc, &mut k, Woke::Output);
    assert!(k.take(), "and its signal is lost");
    for _ in 0..=ASK_AGAIN_US / 1000 {
        p.pass(&mut r.svc, &mut k, Woke::Other);
        k.now += 1000;
    }
    assert!(k.take(), "asked after its time, so the next block is there");
}

#[test]
fn what_the_kernel_says_reaches_the_clients() {
    let (mut r, mut k, mut p) = (Rig::new(B), Kernel::new(B.pid), Player::new());
    k.deaf = true;
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Other), Wait::Micros(ASK_AGAIN_US), "asked again, not slept for ever");
    k.deaf = false;
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Other), Wait::Forever);
    let a = r.app(A, 48_000);
    r.ring(a, 0).push(&[5000; 4000]);
    r.start(a, 0, false);
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Other), Wait::Forever, "it is not in front");
    k.status.focus = A.pid;
    p.pass(&mut r.svc, &mut k, Woke::Output);
    assert_eq!(k.starts(), 1);
    // out of front in the middle of it: a fade, then the output stops
    k.take();
    k.status.focus = 0;
    assert!(play(&mut p, &mut r.svc, &mut k) <= 2);
    assert_eq!(k.calls, ["start", "stop"]);
}

#[test]
fn without_an_output_a_sound_still_ends_in_its_own_time() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    sound(&mut r, 4096, 5000);
    p.pass(&mut r.svc, &mut k, Woke::Output);
    // it fails while a block waits
    k.status.present = false;
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Output), Wait::Micros(BLOCK_US));
    let mut passes = 0;
    k.now += BLOCK_US as u64;
    while p.pass(&mut r.svc, &mut k, Woke::Other) != Wait::Forever {
        // whoever else wakes the process, and however often, makes it go neither faster nor slower
        for gone in (0..BLOCK_US).step_by(1000) {
            assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Other), Wait::Micros(BLOCK_US - gone));
            k.now += 1000;
        }
        passes += 1;
        assert!(passes < 100);
    }
    assert!((6..=10).contains(&passes), "85 ms less the blocks before: {passes}");
    assert_eq!(r.events(A).ended, 1);
    assert!(k.heard.is_empty());
}

#[test]
fn a_start_left_in_force_does_not_silence_the_next_sound() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    k.want = Some(7);
    sound(&mut r, 4000, 5000);
    assert_eq!(p.pass(&mut r.svc, &mut k, Woke::Output), Wait::Micros(BLOCK_US));
    play(&mut p, &mut r.svc, &mut k);
    assert!(k.heard.contains(&5000));
    assert_eq!(k.calls, ["start", "stop", "start", "stop"]);
}

#[test]
fn a_long_sound_and_a_late_block_are_reported_once() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    k.status.late = 3; // from before
    let a = r.app(A, 48_000);
    r.start(a, 0, false);
    for _ in 0..LONG {
        r.ring(a, 0).push(&[100; 480]);
        p.pass(&mut r.svc, &mut k, Woke::Output);
        assert!(k.take());
    }
    assert_eq!(p.take_played(), None, "not before the end");
    play(&mut p, &mut r.svc, &mut k);
    let played = p.take_played().expect("a long one");
    assert!((5_000..5_500).contains(&played.ms) && played.late == 0, "{played:?}");
    assert_eq!(p.take_played(), None);
    r.start(a, 0, false);
    r.ring(a, 0).push(&[100; 480]);
    p.pass(&mut r.svc, &mut k, Woke::Output);
    k.status.late = 5;
    k.take();
    play(&mut p, &mut r.svc, &mut k);
    assert_eq!(p.take_played().map(|p| p.late), Some(2));
}

#[test]
fn the_volume_is_the_persons() {
    let (mut r, mut k, mut p) = (Rig::new(A), Kernel::new(A.pid), Player::new());
    r.svc.set_master(VOLUME_MAX / 2);
    sound(&mut r, 2000, 20_000);
    play(&mut p, &mut r.svc, &mut k);
    let loudest = k.heard.iter().max().copied().unwrap_or(0);
    assert!((4_990..=5_000).contains(&loudest), "half the way is a quarter of the level: {loudest}");
}
