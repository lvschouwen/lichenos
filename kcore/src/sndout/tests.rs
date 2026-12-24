extern crate std;
use super::*;
use crate::life::{Book, Phase, Reap};
use crate::sched::End;
use core::cell::{Cell, RefCell};
use lichen_abi::msg::encode;
use std::vec::Vec;

const PLACE: usize = 9;
const PID: u32 = 7;
/// The audio process's data place in these tests, and a block inside it.
const DATA: (u32, u32) = (0x485F_2000, 0x2000);
const ADDR: u32 = DATA.0 + 0x100;
const AUDIO: ConnInfo = ConnInfo { conn: 3, client: 1, pid: PID, badge: 0, caps: 0 };

/// The machine: one block in the process's memory (a number and a value that stands for its samples) and a DMA that
/// plays a list of descriptors.
#[derive(Default)]
struct Rig {
    broken: bool,
    focus: u32,
    /// What the process's memory holds.
    seq: Cell<u32>,
    sample: Cell<i16>,
    /// The process writes the block again while the kernel copies it: (number, sample) after the copy began.
    race: Cell<Option<(u32, i16)>>,
    /// Looks at the process's memory.
    reads: Cell<u32>,
    /// The kernel's own DMA blocks.
    bufs: [i16; BLOCKS],
    /// The list the DMA still has to play: (descriptor, block), and what it played.
    list: RefCell<Vec<(usize, usize)>>,
    played: Vec<i16>,
    done: Option<usize>,
    clocks: bool,
    starts: u32,
    /// Calls that touch the output's registers or its list.
    dma: Cell<u32>,
}

impl Host for Rig {
    fn present(&self) -> bool {
        !self.broken
    }
    fn focus(&self) -> u32 {
        self.focus
    }
    fn owns(&self, index: usize, addr: u32, len: u32) -> bool {
        index == PLACE && addr >= DATA.0 && addr.checked_add(len).is_some_and(|e| e <= DATA.0 + DATA.1)
    }
    fn seq(&self, addr: u32) -> u32 {
        assert_eq!(addr, ADDR);
        self.reads.set(self.reads.get() + 1);
        self.seq.get()
    }
    fn copy(&mut self, addr: u32, buf: usize) {
        assert_eq!(addr, ADDR);
        assert!(self.list.borrow().iter().all(|&(_, b)| b != buf), "block {buf} is overwritten while it is queued");
        self.reads.set(self.reads.get() + 1);
        self.bufs[buf] = self.sample.get();
        if let Some((seq, sample)) = self.race.take() {
            self.seq.set(seq);
            self.sample.set(sample);
        }
    }
    fn queue(&mut self, desc: usize, buf: usize, after: Option<usize>, running: bool) {
        self.dma.set(self.dma.get() + 1);
        let mut l = self.list.borrow_mut();
        assert_eq!(running, self.clocks);
        // while the DMA runs it may be further than the kernel has seen, so its list can be shorter, never longer
        match (after, l.last()) {
            // the first of a new list: what was collected before and never started is dropped
            (None, _) => {
                assert!(!running, "a running list is never empty here");
                l.clear();
            }
            (Some(a), Some(&(last, _))) => assert_eq!(a, last),
            (Some(_), None) => assert!(running),
        }
        assert!(l.iter().all(|&(d, _)| d != desc), "descriptor {desc} is still queued");
        l.push((desc, buf));
    }
    fn start(&mut self, desc: usize) {
        assert_eq!(self.list.borrow().first().map(|x| x.0), Some(desc));
        assert!(!self.clocks);
        self.dma.set(self.dma.get() + 1);
        self.clocks = true;
        self.starts += 1;
    }
    fn finished(&self) -> Option<usize> {
        self.dma.set(self.dma.get() + 1);
        self.done
    }
    fn stop(&mut self) {
        self.dma.set(self.dma.get() + 1);
        self.clocks = false;
        self.list.borrow_mut().clear();
    }
}

impl Rig {
    /// 10 ms of the DMA: one block, or silence when the list is empty.
    fn play(&mut self) {
        if !self.clocks || self.list.borrow().is_empty() {
            return;
        }
        let (d, b) = self.list.borrow_mut().remove(0);
        self.played.push(self.bufs[b]);
        self.done = Some(d);
    }
}

struct T {
    s: SndOut<Rig>,
    now: u32,
}

impl T {
    fn new() -> T {
        let mut s = SndOut::new(Rig::default());
        s.started(PLACE, PID);
        T { s, now: 1000 }
    }
    fn call(&mut self, c: &ConnInfo, r: Request) -> Result<Reply, isize> {
        let mut b = [0u8; MSG_MAX];
        let n = encode(&r, 1, &mut b).unwrap();
        match self.s.call_at(c, &mut b, n, self.now) {
            SvcOut::Reply { len, .. } => Ok(decode::<Reply>(&b[..len as usize]).unwrap().1.unwrap()),
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => panic!("held"),
        }
    }
    fn status(&mut self) -> Status {
        match self.call(&AUDIO, Request::Status) {
            Ok(Reply::Status(s)) => s,
            r => panic!("{r:?}"),
        }
    }
    fn start(&mut self) {
        assert_eq!(self.call(&AUDIO, Request::Start { addr: ADDR }), Ok(Reply::Started));
    }
    fn publish(&mut self, seq: u32) {
        self.s.host.seq.set(seq);
        self.s.host.sample.set(seq as i16);
    }
    fn poll(&mut self) -> Option<u8> {
        self.now += 1;
        self.s.poll(self.now)
    }
    /// The passes after the one that saw the queue empty, until the last samples are out.
    fn tail(&mut self) {
        for _ in 0..TAIL_MS {
            assert!(self.s.host.clocks && self.s.busy(), "the last samples are still on their way");
            assert_eq!(self.poll(), None);
        }
        assert!(!self.s.host.clocks);
    }
    /// START, and the first three blocks: the output runs.
    fn running(&mut self) {
        self.start();
        for n in 1..=3 {
            self.publish(n);
            assert_eq!(self.poll(), Some(AUDIO.conn));
        }
        assert!(self.s.host.clocks);
    }
}

#[test]
fn blocks_play_in_order_and_without_a_gap_and_stop_ends_the_clocks() {
    let mut t = T::new();
    assert!(!t.s.host.clocks, "nothing runs before a sound");
    t.running();
    for n in 4..=1000 {
        t.publish(n);
        assert_eq!(t.poll(), None, "no room yet: the process waits");
        t.s.host.play();
        assert_eq!(t.poll(), Some(AUDIO.conn));
        assert_eq!(t.status().taken, n);
    }
    assert_eq!(t.call(&AUDIO, Request::Stop), Ok(Reply::Stopped));
    for _ in 0..3 {
        assert!(t.s.host.clocks, "what was queued is played");
        t.s.host.play();
        t.poll();
    }
    t.tail();
    assert_eq!(t.s.host.played, (1..=1000).map(|n| n as i16).collect::<Vec<_>>());
    assert_eq!((t.status().late, t.s.host.starts), (0, 1));
}

#[test]
fn a_starved_output_is_silent_and_counted_once_and_then_goes_on() {
    let mut t = T::new();
    t.running();
    for _ in 0..3 {
        t.s.host.play();
        t.poll();
    }
    // the process sleeps for a second: no clock, no old sound again, one late block
    for _ in 0..100 {
        t.s.host.play();
        t.poll();
    }
    assert!(!t.s.host.clocks);
    assert_eq!(t.s.host.played, [1, 2, 3]);
    let s = t.status();
    assert_eq!((s.late, s.running, s.queued, s.taken), (1, false, 0, 3));
    for n in 4..=6 {
        t.publish(n);
        t.poll();
    }
    assert!(t.s.host.clocks);
    for _ in 0..3 {
        t.s.host.play();
    }
    assert_eq!(t.s.host.played, [1, 2, 3, 4, 5, 6]);
}

#[test]
fn a_long_pause_of_core_0_is_one_late_block_and_no_repeat() {
    let mut t = T::new();
    t.running();
    // a flash erase: 400 ms in which nothing here runs and the list ends by itself
    for _ in 0..40 {
        t.s.host.play();
    }
    t.now += 400;
    t.poll();
    assert_eq!(t.s.host.played, [1, 2, 3]);
    assert_eq!(t.status().late, 1);
    t.tail();
    assert_eq!(t.status().late, 1);
}

#[test]
fn the_last_samples_leave_the_transmitter_before_the_stop() {
    let mut t = T::new();
    t.running();
    for _ in 0..3 {
        t.s.host.play();
    }
    t.poll();
    // late at that moment; a new block in the tail does not take it back and does not cut the end off
    assert_eq!((t.status().late, t.status().running), (1, true));
    t.publish(4);
    for _ in 1..TAIL_MS {
        assert_eq!(t.poll(), None);
        assert!(t.s.host.clocks);
    }
    // the pass that stops takes the block that waited: it begins the next list
    assert_eq!((t.poll(), t.s.host.clocks), (Some(AUDIO.conn), false));
    assert_eq!((t.status().taken, t.status().late), (4, 1));
    for n in 5..=6 {
        t.publish(n);
        assert_eq!(t.poll(), Some(AUDIO.conn));
    }
    assert_eq!((t.s.host.clocks, t.s.host.starts), (true, 2));
    // an output that failed is switched off at once
    t.s.host.broken = true;
    t.poll();
    assert!(!t.s.host.clocks);
}

#[test]
fn a_pause_that_the_queue_covers_is_not_late() {
    let mut t = T::new();
    t.running();
    t.publish(4);
    t.s.host.play();
    t.s.host.play();
    t.now += 20;
    assert_eq!(t.poll(), Some(AUDIO.conn));
    t.publish(5);
    t.poll();
    for _ in 0..3 {
        t.s.host.play();
    }
    assert_eq!((t.s.host.played.as_slice(), t.s.host.starts), (&[1, 2, 3, 4, 5][..], 1));
    assert_eq!(t.status().late, 0);
}

#[test]
fn a_half_written_block_is_never_taken() {
    let mut t = T::new();
    t.start();
    // being written: the number is 0
    t.s.host.seq.set(0);
    t.s.host.sample.set(99);
    assert_eq!((t.poll(), t.status().queued), (None, 0));
    // an old number or one too far on is no next block either
    t.s.host.seq.set(2);
    assert_eq!((t.poll(), t.status().queued), (None, 0));
    // finished when the kernel looked, and written again during the copy (a process that breaks the protocol)
    t.publish(1);
    t.s.host.race.set(Some((0, 55)));
    assert_eq!((t.poll(), t.status().queued), (None, 0));
    t.publish(1);
    assert_eq!((t.poll(), t.status().queued), (Some(AUDIO.conn), 1));
    assert_eq!(t.s.host.bufs[t.s.host.list.borrow()[0].1], 1);
}

#[test]
fn only_the_audio_process_and_only_its_own_memory() {
    let mut t = T::new();
    let other = ConnInfo { pid: PID + 1, ..AUDIO };
    for r in [Request::Status, Request::Start { addr: ADDR }, Request::Stop] {
        assert_eq!(t.call(&other, r), Err(err::EPERM));
    }
    let end = DATA.0 + DATA.1;
    for addr in [0, DATA.0 - 4, end - BLOCK_BYTES + 4, end, u32::MAX - 3, 0x4FF0_0000, ADDR + 1, ADDR + 2, 0x4800_0000]
    {
        assert_eq!(t.call(&AUDIO, Request::Start { addr }), Err(err::EFAULT), "{addr:#x}");
    }
    t.poll();
    assert_eq!(t.s.host.reads.get(), 0, "a refused address is never read");
    t.start();
    assert_eq!(t.call(&AUDIO, Request::Start { addr: ADDR }), Err(err::EBUSY));
}

/// Condition 3 of the design (#874): the kernel's order at the end of a process is `Book::ended` and `SndOut::ended` in one
/// step (`procmgr::ended`), then, in a later step, the reap that frees the place, then someone else's start there. The new
/// owner's memory is made to look like the next block, the worst case.
#[test]
fn a_process_that_ends_is_forgotten_before_its_place_is_free() {
    let fault = End::Fault { cause: 5, tval: 0, pc: 0, frame: false };
    for (end, blocks) in [End::Exit(0), fault, End::Budget, End::Killed].into_iter().zip([0, 1, 2, 3]) {
        let mut t = T::new();
        let mut book: Book<16> = Book::new();
        book.begin_start(PLACE).unwrap();
        book.sent(PLACE, 1).unwrap();
        book.started(PLACE, true, 1).unwrap();
        t.start();
        for n in 1..=blocks {
            t.publish(n);
            t.poll();
        }
        t.publish(blocks + 1);
        let reads = t.s.host.reads.get();

        book.ended(PLACE, end).unwrap();
        t.s.ended(PLACE);
        assert_eq!(book.phase(PLACE), Some(Phase::Reaping), "the place is still the dead process's");
        t.poll();
        assert_eq!(book.reaped(PLACE, Reap::Done { zeroed: true }), Ok(true));
        for _ in 0..100 {
            t.s.host.play();
            assert_eq!(t.poll(), None);
        }
        assert_eq!(t.s.host.reads.get(), reads, "{end:?}: nothing of the place is read after the end");
        assert!(!t.s.host.clocks, "the list ran out and the output stopped by itself");
        assert_eq!(t.s.host.played.len(), if blocks == 3 { 3 } else { 0 });
        assert_eq!(t.s.late, 0, "a process that ended is not late");

        // the next life: the old pid is nobody, and nothing plays until the new process has called START itself
        t.s.started(PLACE, PID + 1);
        for _ in 0..10 {
            t.poll();
        }
        assert_eq!(t.s.host.reads.get(), reads);
        assert_eq!(t.call(&AUDIO, Request::Status), Err(err::EPERM));
        let next = ConnInfo { pid: PID + 1, ..AUDIO };
        t.publish(1);
        assert_eq!(t.call(&next, Request::Start { addr: ADDR }), Ok(Reply::Started));
        assert_eq!(t.poll(), Some(next.conn));
    }
}

#[test]
fn another_processes_end_changes_nothing_and_a_missed_one_is_caught_by_the_next_start() {
    let mut t = T::new();
    t.running();
    t.s.ended(PLACE - 1);
    t.publish(4);
    t.s.host.play();
    assert_eq!(t.poll(), Some(AUDIO.conn));
    t.s.started(PLACE, PID + 1);
    t.publish(5);
    let reads = t.s.host.reads.get();
    t.s.host.play();
    t.poll();
    assert_eq!(t.s.host.reads.get(), reads);
}

#[test]
fn a_closed_connection_ends_its_start() {
    let mut t = T::new();
    t.running();
    t.s.conn_closed(AUDIO.conn + 1);
    assert!(t.s.run.is_some());
    t.s.conn_closed(AUDIO.conn);
    t.publish(4);
    for _ in 0..3 {
        t.s.host.play();
        assert_eq!(t.poll(), None);
    }
    t.tail();
    assert_eq!((t.s.host.played.as_slice(), t.s.late), (&[1, 2, 3][..], 0));
}

#[test]
fn a_sound_shorter_than_the_queue_is_played_at_stop() {
    let mut t = T::new();
    t.start();
    t.publish(1);
    t.poll();
    assert!(!t.s.host.clocks);
    assert_eq!(t.call(&AUDIO, Request::Stop), Ok(Reply::Stopped));
    assert!(t.s.host.clocks);
    t.s.host.play();
    t.poll();
    t.tail();
    assert_eq!((t.s.host.played.as_slice(), t.s.late), (&[1][..], 0));
    assert_eq!(t.call(&AUDIO, Request::Stop), Ok(Reply::Stopped), "a STOP without a START is fine");
    assert!(!t.s.host.clocks);
}

#[test]
fn a_start_while_the_last_sound_plays_out_joins_it() {
    let mut t = T::new();
    t.running();
    t.call(&AUDIO, Request::Stop).unwrap();
    t.s.host.play();
    t.poll();
    t.start();
    for n in 1..=6 {
        t.publish(n);
        t.poll();
        t.s.host.play();
        t.poll();
    }
    assert_eq!(&t.s.host.played[..6], &[1, 2, 3, 1, 2, 3]);
    assert_eq!((t.s.host.starts, t.s.late), (1, 0));
}

#[test]
fn without_sound_a_pass_touches_nothing() {
    let mut t = T::new();
    let quiet = |t: &mut T| {
        assert!(!t.s.busy());
        let before = (t.s.host.dma.get(), t.s.host.reads.get());
        for _ in 0..100 {
            assert_eq!(t.poll(), None);
        }
        assert_eq!((t.s.host.dma.get(), t.s.host.reads.get()), before);
    };
    quiet(&mut t);
    t.status();
    quiet(&mut t);
    // busy to the last sample, which is also the end of the clocks
    t.running();
    t.call(&AUDIO, Request::Stop).unwrap();
    for _ in 0..3 {
        assert!(t.s.busy() && t.s.host.clocks);
        t.s.host.play();
        t.poll();
    }
    t.tail();
    quiet(&mut t);
}

#[test]
fn a_hundred_starts_and_stops_leave_nothing_behind() {
    let mut t = T::new();
    for round in 1..=100 {
        t.running();
        t.call(&AUDIO, Request::Stop).unwrap();
        for _ in 0..3 {
            t.s.host.play();
        }
        t.poll();
        t.tail();
        assert_eq!((t.s.host.starts, t.s.host.clocks, t.s.chain.len(), t.s.busy()), (round, false, 0, false));
        assert!(t.s.host.list.borrow().is_empty());
    }
    assert_eq!((t.s.host.played.len(), t.s.late), (300, 0));
}

#[test]
fn what_the_dma_still_shows_from_before_is_no_new_block() {
    // the output is torn down with blocks queued, at every place in the circle; the DMA keeps its old answer
    for lead in 0..DESCS {
        for played in 0..=BLOCKS {
            let mut c = Chain::new();
            let mut done = None;
            for _ in 0..lead {
                done = Some(c.push().0);
                assert_eq!(c.finished(done.unwrap()), 1);
            }
            let descs: Vec<usize> = (0..BLOCKS).map(|_| c.push().0).collect();
            if played > 0 {
                done = Some(descs[played - 1]);
                assert_eq!(c.finished(done.unwrap()), played);
            }
            c.clear();
            for n in 1..=BLOCKS {
                c.push();
                assert_eq!(done.map_or(0, |d| c.finished(d)), 0, "lead {lead} played {played}");
                assert_eq!(c.len(), n);
            }
        }
    }
}

#[test]
fn a_stuck_dma_ends_and_starts_over() {
    let mut t = T::new();
    t.running();
    for _ in 0..=STALL_MS {
        t.poll();
    }
    assert_eq!((t.s.host.clocks, t.status().late), (false, 1));
    for n in 4..=6 {
        t.publish(n);
        t.poll();
    }
    assert!(t.s.host.clocks);
}

#[test]
fn without_an_output_nothing_starts_and_a_failed_one_ends() {
    let mut t = T::new();
    t.running();
    t.s.host.broken = true;
    t.publish(4);
    t.poll();
    assert!(!t.s.host.clocks);
    assert!(!t.status().present);
    t.call(&AUDIO, Request::Stop).unwrap();
    assert_eq!(t.call(&AUDIO, Request::Start { addr: ADDR }), Err(err::ENODEV));
}

#[test]
fn the_audio_process_hears_of_a_new_focus_once() {
    let mut t = T::new();
    t.s.host.focus = 20;
    assert_eq!(t.poll(), None, "nobody to tell");
    assert_eq!(t.status().focus, 20);
    assert_eq!(t.poll(), None);
    t.s.host.focus = 21;
    assert_eq!(t.poll(), Some(AUDIO.conn));
    assert_eq!(t.poll(), None);
    assert_eq!(t.status().focus, 21);
}
