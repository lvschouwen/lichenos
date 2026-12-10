//! The machine behind the entropy service (#773), as cold code (#793): core 0 only. `poll` runs once per serve pass (the
//! resident shim `blk` asks for it through the KCOLD entry, with the card's own poll): the first pass reads the chip revision
//! and, on the one verified revision (`rng::supported`), brings the SAR ADC noise source up; any other chip, or a bring-up
//! that cannot start, leaves the source `Failed` for the boot and the service answers no samples (fail closed). Nothing in
//! the boot or in GOOD waits for it: the rng process asks later, and a `Down` or `Failed` source is an answer, not a fault.
//!
//! The service (`lichen_kcore::entropysvc`, one instance in the router's table through `prod::blk`'s shim) answers the rng
//! system process only (`RNG_PID`, the supervisor's role for service `RNG`). Reads are paced: the source was characterised at
//! about 75 kHz, so two reads are at least `MIN_READ_INTERVAL_US` apart; the host waits out the rest (at most 14 us a word).
//!
//! The `rng-dump` bench image (`rng_dump`) also prints raw words on the console for SP 800-90B estimation: first with the
//! noise source NOT brought up (the register alone), then with it up. Never in prod; check.sh keeps the marker out.
//!
//! Linker: the glob `prod::entropydrv` puts every function here into KCOLD (kernel/build.rs).
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::rng;
use core::sync::atomic::{AtomicU32, Ordering::*};
use lichen_abi::svc::entropy::{Info, State};
use lichen_kcore::entropysvc::{EntropySvc, Host, ReadError};

/// The pid of the rng process's running life (the supervisor's role for service `RNG`); 0: none.
pub(super) static RNG_PID: AtomicU32 = AtomicU32::new(0);

struct Source {
    state: State,
    chip_major: u8,
    /// `timebase::now_us` of the last register read: the next may not come sooner than `MIN_READ_INTERVAL_US` after it.
    last_read_us: u64,
}

static SRC: Global<Source> = Global::new(Source { state: State::Down, chip_major: 0, last_read_us: 0 });

fn src() -> &'static mut Source {
    // SAFETY: core 0's serve loop and router only, outside any trap; every caller ends its borrow before the next.
    unsafe { SRC.get() }
}

fn wait_us(us: u64) {
    let end = crate::timebase::now_us() + us;
    while crate::timebase::now_us() < end {}
}

/// One raw register read, at least the source's minimum interval after the last.
fn paced_read(s: &mut Source) -> u32 {
    let now = crate::timebase::now_us();
    let ready = s.last_read_us + rng::MIN_READ_INTERVAL_US as u64;
    if now < ready {
        wait_us(ready - now);
    }
    s.last_read_us = crate::timebase::now_us();
    // SAFETY: a read of an LP system register, valid in M-mode.
    unsafe { rng::read_word() }
}

/// The bring-up, once: the chip check, then the source.
fn bring_up(s: &mut Source) {
    s.chip_major = rng::chip_major();
    if !rng::supported(s.chip_major) {
        s.state = State::Failed;
        kprintln!("entropy: chip major {} not verified: source off", s.chip_major);
        return;
    }
    // SAFETY: core 0, outside any trap, once per boot (`poll` runs it from `Down` only), on the verified revision; the
    // clock bring-up left the analog I2C master running.
    unsafe { rng::enable_source(&mut |us| wait_us(us as u64)) };
    s.state = State::Up;
    kprintln!("entropy: source up (chip major {})", s.chip_major);
}

/// One serve pass: the bring-up when due, the raw dump when the bench image has one.
pub(super) fn poll() {
    let s = src();
    #[cfg(feature = "rng-dump")]
    if rng_dump::poll(s) {
        return;
    }
    if s.state == State::Down {
        bring_up(s);
    }
}

pub(super) struct Board;

impl Host for Board {
    fn is_rng(&self, pid: u32) -> bool {
        pid != 0 && pid == RNG_PID.load(Acquire)
    }
    fn info(&self) -> Info {
        let s = src();
        Info { state: s.state, chip_major: s.chip_major }
    }
    fn sample(&mut self) -> Result<u32, ReadError> {
        let s = src();
        if s.state != State::Up {
            return Err(ReadError);
        }
        Ok(paced_read(s))
    }
}

static SVC: Global<EntropySvc<Board>> = Global::new(EntropySvc::new(Board));

pub(super) fn svc() -> &'static mut EntropySvc<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    unsafe { SVC.get() }
}

/// The raw dump (bench image `sd-`-like profile `rng-dump`): `rngdump A` lines are the register before the source is up,
/// `rngdump B` after; 8 words a line, hex, little-endian values as read. One chunk per serve pass, so the serve loop's other
/// work (the health window, the display) goes on; the dump ends with `rngdump end`.
#[cfg(feature = "rng-dump")]
mod rng_dump {
    use super::*;

    /// Words per phase (512 KiB): a stream long enough for the SP 800-90B estimators on 32-bit samples.
    const WORDS: u32 = 131_072;
    const PER_PASS: u32 = 32;

    static DONE: Global<(u8, u32)> = Global::new((0, 0));

    /// True while the dump owns this pass.
    pub(super) fn poll(s: &mut Source) -> bool {
        // SAFETY: core 0's serve loop only, like `src`.
        let (phase, n) = unsafe { DONE.get() };
        match *phase {
            0 | 2 => {
                if *n == 0 {
                    kprintln!("rngdump begin phase {} words {}", if *phase == 0 { 'A' } else { 'B' }, WORDS);
                }
                for _ in 0..PER_PASS / 8 {
                    let mut w = [0u32; 8];
                    for x in w.iter_mut() {
                        *x = paced_read(s);
                    }
                    kprintln!(
                        "rngdump {} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
                        if *phase == 0 { 'A' } else { 'B' },
                        w[0],
                        w[1],
                        w[2],
                        w[3],
                        w[4],
                        w[5],
                        w[6],
                        w[7]
                    );
                }
                *n += PER_PASS;
                if *n >= WORDS {
                    (*phase, *n) = (*phase + 1, 0);
                }
                true
            }
            1 => {
                // the source comes up between the phases, then settles before the second one
                bring_up(s);
                wait_us(100_000);
                *phase = 2;
                true
            }
            _ => {
                if *phase == 3 {
                    kprintln!("rngdump end");
                    *phase = 4;
                }
                false
            }
        }
    }
}
