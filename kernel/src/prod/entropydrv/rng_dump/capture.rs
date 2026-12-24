//! The two data sets of SP 800-90B (#845), read through the path the service uses (`paced_code` on the source prod brings up),
//! printed as `lichen_kcore::rngcap` says; the host's end is `tools/rng_capture.py`. After a power-on or an EN reset the image
//! makes both by itself: the capture, a pause of two minutes, the restart run; then it behaves like prod. A console word
//! ends that and asks for one thing:
//! - `rng capture`: 1,000,000 consecutive codes into PSRAM, about 24 s in which core 0 does nothing else, so no serve pass and no
//!   print falls between two codes; then all lines, twice, so a line damaged on the way has a second copy. It waits for the
//!   boot's GOOD first: core 0 cannot confirm the slot while it reads.
//! - `rng lines <first> <last>`: those lines once more, while the capture is in memory.
//! - `rng restarts [<starts>]`: two minutes later the badge starts resetting itself. Every start prints its first 1,000 codes,
//!   read on the first serve pass like any boot's bring-up, and resets. The plan lives in the LP SRAM, which a software
//!   reset keeps (#764): nothing is written to flash. An EN reset or a power cut clears it, and the image begins again
//!   with the capture and start 1; the host tool adds the complete starts of both runs up.
//! - `rng stop`: ends the capture's print or the restart run (not the older dump). In a restart run the console is read
//!   once a start, right before the reset, so a word that fell into a reset has to be sent again.
//! - `rng probe`: one reset into the older dump (the parent module), which must begin with the source still off.
use super::*;
use crate::kreplyln;
use crate::platform::hw;
use lichen_kcore::console::{Feed, LineAssembler};
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::rngcap::{self, Plan, Row, Word, CODES, LINES, PER_LINE, START_CODES};

const RX_BURST: usize = 64;
/// Lines printed per serve pass: about 45 ms at 115200 baud.
const PER_PASS: u32 = 4;
/// Codes between two feeds of the watchdog (5 s): about 0.1 s.
const FEED_EVERY: usize = 4096;
/// A restart run begins this long after the capture's last line, or its word: time to end the bench run, or to ask for lines.
const RUN_AFTER_US: u64 = 120_000_000;
/// A slot that is not GOOD this long after the word will not be: the capture then goes ahead, a run of resets does not (they
/// would use up the trial's attempts).
const SETTLE_US: u64 = 180_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Idle,
    Capture { asked: u64 },
    Print { next: u32, last: u32, passes: u32, word: bool },
    Reset { plan: Plan, asked: u64, after: u64 },
}

struct Desk {
    begun: bool,
    /// Both runs, one after the other, and no word came yet.
    auto: bool,
    probe: bool,
    job: Job,
    rx: LineAssembler,
    /// The capture's memory, once allocated, and whether a whole capture is in it.
    codes: Option<&'static mut [u16]>,
    full: bool,
}

static DESK: Global<Desk> = Global::new(Desk {
    begun: false,
    auto: false,
    probe: false,
    job: Job::Idle,
    rx: LineAssembler::new(),
    codes: None,
    full: false,
});

/// One serve pass. True: the older probe owns it.
pub(super) fn poll(s: &mut Source) -> bool {
    // SAFETY: core 0's serve loop only, like `src`; nothing called below enters this function again.
    let d = unsafe { DESK.get() };
    if !d.begun {
        d.begun = true;
        match Plan::decode(rng::bench_store()) {
            Some(Plan::Restarts { next, last }) => start(s, d, next, last),
            Some(Plan::Probe) => {
                rng::set_bench_store([0; 4]);
                d.probe = true;
            }
            None => {
                d.auto = true;
                d.job = Job::Capture { asked: crate::timebase::now_us() };
            }
        }
    }
    words(d);
    if d.probe {
        return true;
    }
    if s.state == State::Down {
        bring_up(s);
    }
    work(s, d);
    false
}

/// The older probe printed its last line.
pub(super) fn probe_done() {
    // SAFETY: as in `poll`, whose borrow ended when it returned.
    unsafe { DESK.get() }.probe = false;
}

/// UART0 for this pass: `rng` lines here, the rest to the #660 console.
fn words(d: &mut Desk) {
    for _ in 0..RX_BURST {
        let Some(b) = hw::uart::get_byte() else { return };
        match d.rx.feed(b) {
            Feed::Pending => {}
            Feed::Error(e) => crate::diag::line(Err(e.reason())),
            Feed::Line(l) if rngcap::is_rng(l) => {
                let word = rngcap::parse(l);
                let busy = d.probe || (d.job != Job::Idle && !d.auto && word != Ok(Word::Stop));
                match take(word, busy, d.full) {
                    Ok(job) => {
                        // `rng lines` answers when its lines are out, the others now
                        if !matches!(job, Job::Print { .. }) {
                            kreplyln!("ok");
                        }
                        (d.job, d.auto) = (job, false);
                        // a restart run does not go on after a word
                        rng::set_bench_store([0; 4]);
                    }
                    Err(e) => kreplyln!("err reason={}", e),
                }
            }
            Feed::Line(l) => crate::diag::line(Ok(l)),
        }
    }
}

fn take(word: Result<Word, &'static str>, busy: bool, full: bool) -> Result<Job, &'static str> {
    let word = word?;
    if busy {
        return Err("busy");
    }
    let asked = crate::timebase::now_us();
    Ok(match word {
        Word::Stop => Job::Idle,
        Word::Capture => Job::Capture { asked },
        Word::Lines(..) if !full => return Err("no_capture"),
        Word::Lines(next, last) => Job::Print { next, last, passes: 1, word: true },
        Word::Restarts(last) => Job::Reset { plan: Plan::Restarts { next: 1, last }, asked, after: RUN_AFTER_US },
        Word::Probe => Job::Reset { plan: Plan::Probe, asked, after: 0 },
    })
}

fn work(s: &mut Source, d: &mut Desk) {
    let now = crate::timebase::now_us();
    let settled = crate::health::good_settled();
    match d.job {
        Job::Idle => {}
        Job::Capture { asked } => {
            if settled || now - asked >= SETTLE_US {
                d.job = capture(s, d);
            }
        }
        Job::Print { next, last, passes, word } => d.job = print(d, next, last, passes, word),
        Job::Reset { plan, asked, after } => {
            if settled && now - asked >= after && !crate::prod::blk::programming() {
                if let Plan::Restarts { last, .. } = plan {
                    kreplyln!("rngdump restarts begin {}", last);
                }
                rng::set_bench_store(plan.encode());
                reset();
            } else if !settled && now - asked >= SETTLE_US {
                kreplyln!("rngdump refused: the slot is not GOOD");
                d.job = Job::Idle;
            }
        }
    }
}

/// The capture's memory: a kernel block, taken once.
fn memory(d: &mut Desk) -> Option<&mut [u16]> {
    if d.codes.is_none() {
        let bytes = CODES * core::mem::size_of::<u16>();
        match crate::psram::alloc_kernel(Kind::Data, bytes, Purpose::Bench, Life::Boot) {
            // SAFETY: a zeroed, page-aligned kernel block of at least `bytes` that is never given back and that no view
            // holds; this is the only reference made from it, and it is reached through the desk alone.
            Ok((_, b)) => {
                d.codes = Some(unsafe { core::slice::from_raw_parts_mut((CACHED_BASE + b.off) as *mut u16, CODES) })
            }
            Err(e) => kreplyln!("rngdump no memory ({:?})", e),
        }
    }
    d.codes.as_deref_mut()
}

/// Fill `out` with consecutive codes: the time it took and the longest wait for one code, in us. `Err(n)`: the ADC died
/// after `n` codes, and the source is `Failed` for the boot, as when the service finds it so.
fn read(s: &mut Source, out: &mut [u16]) -> Result<(u64, u64), usize> {
    let begin = crate::timebase::now_us();
    let (mut last, mut longest) = (begin, 0);
    for (i, code) in out.iter_mut().enumerate() {
        if i % FEED_EVERY == 0 && hw::rwdt::enabled() {
            hw::rwdt::feed();
        }
        match paced_code(s) {
            Ok(c) => *code = c as u16, // 13 bits
            Err(rng::Dead) => {
                s.state = State::Failed;
                return Err(i);
            }
        }
        let now = crate::timebase::now_us();
        longest = longest.max(now - last);
        last = now;
    }
    Ok((last - begin, longest))
}

fn capture(s: &mut Source, d: &mut Desk) -> Job {
    d.full = false;
    if s.state != State::Up {
        kreplyln!("rngdump refused: the source is not up");
        return Job::Idle;
    }
    let Some(codes) = memory(d) else { return Job::Idle };
    kreplyln!("rngdump capture begins");
    sent();
    match read(s, codes) {
        Ok((us, longest)) => {
            kreplyln!("rngdump capture codes={} us={} longest_us={}", CODES, us, longest);
            d.full = true;
            Job::Print { next: 0, last: LINES - 1, passes: 2, word: false }
        }
        Err(n) => {
            kreplyln!("rngdump dead after {} codes", n);
            Job::Idle
        }
    }
}

fn show(row: Row, codes: &[u16]) {
    kreplyln!("{}", rngcap::line(row, codes, &mut [0; rngcap::LINE_MAX]));
    sent();
}

/// Up to `PER_PASS` lines from `next`; the job that is left.
fn print(d: &mut Desk, next: u32, last: u32, passes: u32, word: bool) -> Job {
    let Some(codes) = d.codes.as_deref() else { return Job::Idle };
    let end = last.min(next + PER_PASS - 1);
    for (line, row) in codes.chunks(PER_LINE).enumerate().take(end as usize + 1).skip(next as usize) {
        show(Row::Capture { line: line as u32 }, row);
    }
    if end < last {
        return Job::Print { next: end + 1, last, passes, word };
    }
    if passes > 1 {
        return Job::Print { next: 0, last, passes: passes - 1, word };
    }
    if word {
        kreplyln!("ok");
    } else {
        kreplyln!("rngdump capture printed");
    }
    if core::mem::take(&mut d.auto) {
        let plan = Plan::Restarts { next: 1, last: rngcap::STARTS_DEFAULT };
        return Job::Reset { plan, asked: crate::timebase::now_us(), after: RUN_AFTER_US };
    }
    Job::Idle
}

/// One start of a restart run, on the first serve pass: its rows, then the reset into the next. The count goes on before
/// anything is printed, so no start ever prints twice: one that is cut short leaves a gap, and the run has starts to spare.
fn start(s: &mut Source, d: &mut Desk, next: u32, last: u32) {
    let over = next == last;
    rng::set_bench_store(if over { [0; 4] } else { Plan::Restarts { next: next + 1, last }.encode() });
    if let Some(codes) = memory(d) {
        let codes = &mut codes[..START_CODES];
        bring_up(s);
        match if s.state == State::Up { read(s, codes) } else { Err(0) } {
            Ok(_) => {
                for (part, row) in codes.chunks(PER_LINE).enumerate() {
                    show(Row::Start { start: next, part: part as u32 }, row);
                }
            }
            Err(n) => kreplyln!("rngdump dead start {} after {} codes", next, n),
        }
    }
    // the whole receive FIFO (128 bytes)
    words(d);
    words(d);
    if over {
        kreplyln!("rngdump restarts done {}", last);
    } else if Plan::decode(rng::bench_store()).is_some() {
        reset();
    } else {
        kreplyln!("rngdump restarts stopped after {}", next);
    }
}

/// A software system reset. The stage's jump count is cleared as a healthy boot's confirm clears it (this slot is GOOD, or no
/// run began): otherwise it would take the third quick reset for a boot loop and start the other slot.
fn reset() -> ! {
    hw::backstop::confirm();
    sent();
    hw::rwdt::system_reset()
}
