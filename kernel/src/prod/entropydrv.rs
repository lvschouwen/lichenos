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
//! The `rng-dump` bench image (`rng_dump`) also prints raw codes on the console for SP 800-90B: one long capture, then
//! the first codes of a thousand starts (`capture`). Never in prod; check.sh keeps the marker out.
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
    /// The liveness check on the raw ADC1 results (channel, zero artefact): an ADC that stopped converting is caught here. The
    /// statistical health tests are the rng process's, on the codes it counts.
    adc: rng::Adc,
}

static SRC: Global<Source> =
    Global::new(Source { state: State::Down, chip_major: 0, last_read_us: 0, adc: rng::Adc::new() });

fn src() -> &'static mut Source {
    // SAFETY: core 0's serve loop and router only, outside any trap; every caller ends its borrow before the next.
    unsafe { SRC.get() }
}

fn wait_us(us: u64) {
    let end = crate::timebase::now_us() + us;
    while crate::timebase::now_us() < end {}
}

/// Wait out the source's minimum interval since the last register read.
fn pace(s: &mut Source) {
    let now = crate::timebase::now_us();
    let ready = s.last_read_us + rng::MIN_READ_INTERVAL_US as u64;
    if now < ready {
        wait_us(ready - now);
    }
    s.last_read_us = crate::timebase::now_us();
}

/// One raw register read, at least the source's minimum interval after the last.
fn paced_read(s: &mut Source) -> u32 {
    pace(s);
    // SAFETY: a read of an LP system register, valid in M-mode.
    unsafe { rng::read_word() }
}

/// The hardware bring-up, once: the chip check, then the source. False: the chip is not the verified revision (nothing was touched).
fn enable_hw(s: &mut Source) -> bool {
    s.chip_major = rng::chip_major();
    if !rng::supported(s.chip_major) {
        s.state = State::Failed;
        // short texts: a cold function's format strings still sit in the loaded image's read-only data (see blkdrv)
        kprintln!("entropy: off chip {}", s.chip_major);
        return false;
    }
    // SAFETY: core 0, outside any trap, once per boot (`poll` runs it from `Down` only), on the verified revision; the
    // clock bring-up left the analog I2C master running.
    unsafe { rng::enable_source() };
    true
}

/// One raw ADC1 result, at least the source's minimum interval after the last read.
fn paced_raw(s: &mut Source) -> u32 {
    pace(s);
    rng::sar_raw()
}

/// The next non-zero ADC1 code, paced, or `Dead` (the zero artefact ran too long, or another channel).
fn paced_code(s: &mut Source) -> Result<u32, rng::Dead> {
    let mut adc = s.adc;
    let r = adc.code(|| paced_raw(s));
    s.adc = adc;
    r
}

/// After the hardware is up: the source counts as `Up` only if the ADC converts on its channel with more than one code
/// (#773: the RNG_CFG field once judged here is a separate SAR's debug value, 0 on a live source).
fn go_live(s: &mut Source) {
    match rng::Adc::startup(|| paced_raw(s)) {
        Some(a) => {
            s.adc = a;
            s.state = State::Up;
            kprintln!("entropy: up {} {:05x}", s.chip_major, rng::sar_raw());
        }
        None => {
            s.state = State::Failed;
            kprintln!("entropy: off adc {:05x}", rng::sar_raw());
        }
    }
}

fn bring_up(s: &mut Source) {
    if enable_hw(s) {
        go_live(s);
    }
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

/// Key material for the saved Wi-Fi networks (#863): `COUNTED_WORDS` ADC codes (the source #773 credits, 0.5 bit each: 512 bits
/// for a 256-bit key) then `MIX_WORDS` `RNG_DATA` words (hashed in, uncounted), conditioned by SHA-256. The credit holds only
/// under the health tests, so every counted code goes through the rng service's repetition and proportion tests (`lichen_rng::Health`)
/// and the ADC's own liveness check runs before and after; any failure gives no key. False when the source is not up or fails.
/// Core 0's serve path only. A key is made when none exists, or when the sealed list does not open and is started over (about 32 ms).
pub(crate) fn key_material(out: &mut [u8; 32]) -> bool {
    let mut host = Board;
    if !host.batch_ok() {
        return false;
    }
    let mut health = lichen_rng::Health::new();
    let mut codes = Board;
    let mut mix = Board;
    let key = lichen_kcore::wifistore::key_from_words(
        &mut || codes.code().ok(),
        &mut |c| health.feed(c).is_ok(),
        &mut || mix.sample().ok(),
    );
    let ok = host.batch_ok();
    match key {
        Some(mut k) if ok => {
            *out = k;
            lichen_abi::wipe(&mut k);
            true
        }
        Some(mut k) => {
            lichen_abi::wipe(&mut k);
            false
        }
        None => false,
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
    fn code(&mut self) -> Result<u32, ReadError> {
        let s = src();
        if s.state != State::Up {
            return Err(ReadError);
        }
        paced_code(s).map_err(|_| ReadError)
    }
    fn batch_ok(&mut self) -> bool {
        let s = src();
        if !s.adc.ok() && s.state == State::Up {
            // fail closed for the boot: the ADC stopped converting on its channel (not a statistical verdict)
            s.state = State::Failed;
            kprintln!("entropy: off adc {:05x}", rng::sar_raw());
        }
        s.adc.ok()
    }
}

static SVC: Global<EntropySvc<Board>> = Global::new(EntropySvc::new(Board));

pub(super) fn svc() -> &'static mut EntropySvc<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    unsafe { SVC.get() }
}

/// What the bench image `rng-dump` has on top of prod: the captures of #845 (`capture`), and the older dump of #773 (`rng
/// probe`), in phases, all on the console, one chunk per serve pass so the serve loop's other work goes on. ENTROPY stays `Down`
/// for the whole older dump (the rng process gets no samples while the bench measures), and goes `Up` (or `Failed`) only at its end.
/// - `A`: words with the source NOT brought up: the register alone (what a boot without our bring-up would give).
/// - `B`: the bring-up done, `RNG_SAR_ENABLE` clear (what prod runs). `rngdump B c=<RNG_CFG 28..16>` heads each line of 8 words.
/// - `S1`: raw ADC1 codes with RNG_CFG 28..16 (`rng::sar3_debug`), `<field> <code>` pairs, for SP 800-90B on the codes themselves.
/// - `C`, `S2`: the same with `RNG_SAR_ENABLE` set, to see whether that bit changes the stream or the field.
/// - Between `A` and `B`, `probe`: the analog perturbation (`P`), the registers (`R`, `R2`), the source isolation (`I`, `IB`,
///   `IC`).
///
/// All values are hex; the dump ends with `rngdump end`.
#[cfg(feature = "rng-dump")]
mod rng_dump {
    use super::*;
    use crate::kprint;

    mod capture;

    /// Wait until the line just printed has left the UART. The console's ring buffer is small and a dump line is long: without
    /// this the dump outruns 115200 baud, the ring overflows and bytes are lost (the f4d466e9 bench run). A line takes about
    /// 9 ms, so the whole dump is minutes: that is the price of a capture that survives.
    fn sent() {
        crate::platform::flush();
    }

    /// Words (or pairs) per phase: 256 KiB of words, long enough for the SP 800-90B estimators on 32-bit samples.
    const WORDS: u32 = 65_536;
    const PER_PASS: u32 = 32;

    /// (phase, done in the phase, hardware enabled).
    static ST: Global<(u8, u32, bool)> = Global::new((0, 0, false));

    fn words_line(s: &mut Source, tag: char) {
        let mut w = [0u32; 8];
        for x in w.iter_mut() {
            *x = paced_read(s);
        }
        kprintln!(
            "rngdump {} c={:04x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
            tag,
            rng::sar3_debug(),
            w[0],
            w[1],
            w[2],
            w[3],
            w[4],
            w[5],
            w[6],
            w[7]
        );
        sent();
    }

    fn pairs_line(s: &mut Source, tag: &str) {
        let mut p = [(0u16, 0u32); 8];
        for x in p.iter_mut() {
            pace(s);
            *x = (rng::sar3_debug(), rng::sar_raw());
        }
        kprintln!(
            "rngdump {} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x} {:04x}:{:05x}",
            tag,
            p[0].0,
            p[0].1,
            p[1].0,
            p[1].1,
            p[2].0,
            p[2].1,
            p[3].0,
            p[3].1,
            p[4].0,
            p[4].1,
            p[5].0,
            p[5].1,
            p[6].0,
            p[6].1,
            p[7].0,
            p[7].1
        );
        sent();
    }

    /// Eight raw ADC1 codes, paced, on one `rngdump P <step> <sar3> <codes>` line.
    fn codes_line(s: &mut Source, step: u8) {
        let mut c = [0u32; 8];
        for x in c.iter_mut() {
            pace(s);
            *x = rng::sar_raw();
        }
        kprintln!(
            "rngdump P {} {:04x} {:05x} {:05x} {:05x} {:05x} {:05x} {:05x} {:05x} {:05x}",
            step,
            rng::sar3_debug(),
            c[0],
            c[1],
            c[2],
            c[3],
            c[4],
            c[5],
            c[6],
            c[7]
        );
        sent();
    }

    /// Words per isolation mask for the per-bit statistics.
    const ISO_WORDS: u32 = 4096;

    /// The RNG words under one isolation mask: 16 consecutive words, then over `ISO_WORDS` words how many equalled their
    /// predecessor and each bit's count of ones (`rngdump IB <mask> <repeats> <bits 0..15>`, `IC` bits 16..31).
    fn iso_lines(s: &mut Source, mask: u8) {
        for _ in 0..2 {
            let mut w = [0u32; 8];
            for x in w.iter_mut() {
                *x = paced_read(s);
            }
            kprintln!(
                "rngdump I {} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
                mask,
                w[0],
                w[1],
                w[2],
                w[3],
                w[4],
                w[5],
                w[6],
                w[7]
            );
            sent();
        }
        let (mut ones, mut repeats, mut last) = ([0u16; 32], 0u32, paced_read(s));
        for _ in 0..ISO_WORDS {
            let w = paced_read(s);
            repeats += (w == last) as u32;
            last = w;
            for (i, n) in ones.iter_mut().enumerate() {
                *n += ((w >> i) & 1) as u16;
            }
        }
        for (tag, half) in [("IB", &ones[..16]), ("IC", &ones[16..])] {
            kprint!("rngdump {} {} {}", tag, mask, repeats);
            for n in half {
                kprint!(" {:03x}", n);
            }
            kprintln!("");
            sent();
        }
    }

    /// What reaches the RNG (#773). First the analog writes: the codes after each `rng::perturb` step (initial code, 0 dB, ENT
    /// off) must move if the regi2c writes land. Then source isolation: RNG_DATA under each on/off mix of the RNG timer,
    /// RC_FAST's gate and the ADC trigger; with all off TRM 36.4 promises only pseudo-random words, so a register that turns
    /// static or changes its bit statistics there, and back with the ADC alone, shows which input it mixes. Restored after.
    fn probe(s: &mut Source) {
        for step in 0..4u8 {
            // SAFETY: core 0, after `enable_source`; bench image only; `perturb_undo` below puts IDF's values back.
            unsafe { rng::perturb(step) };
            wait_us(5_000);
            // about half the reads are the zero artefact: 32 codes per step
            for _ in 0..4 {
                codes_line(s, step);
            }
        }
        // SAFETY: as above.
        unsafe { rng::perturb_undo() };
        let r = rng::snapshot();
        kprintln!(
            "rngdump R {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
            r[5],
            r[6],
            r[7]
        );
        sent();
        kprintln!(
            "rngdump R2 {:08x} {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
            r[8],
            r[9],
            r[10],
            r[11],
            r[12],
            r[13],
            r[14]
        );
        sent();
        for mask in (0..=rng::ISO_ALL).rev() {
            // SAFETY: core 0, after `enable_source`; bench image only; `isolate(ISO_ALL)` below restores the bring-up's state.
            unsafe { rng::isolate(mask) };
            wait_us(5_000);
            iso_lines(s, mask);
        }
        // SAFETY: as above.
        unsafe { rng::isolate(rng::ISO_ALL) };
        wait_us(5_000);
        // the ADC runs again (step 9: after the isolation)
        codes_line(s, 9);
    }

    /// The served code rate: `rngdump T <codes> <us>` for one seed's worth of codes through the same path `code` takes
    /// (paced reads, the zero artefact skipped), IPC excluded.
    fn timing(s: &mut Source) {
        const CODES: u32 = 1024;
        let t0 = crate::timebase::now_us();
        let ok = (0..CODES).all(|_| paced_code(s).is_ok());
        let us = crate::timebase::now_us() - t0;
        kprintln!("rngdump T {} {} {}", CODES, us, ok as u8);
        sent();
    }

    /// True: the pass is done here, bring-up included.
    pub(super) fn poll(s: &mut Source) -> bool {
        if !capture::poll(s) {
            return true;
        }
        // SAFETY: core 0's serve loop only, like `src`.
        let (phase, n, hw) = unsafe { ST.get() };
        // phases 0 A words, 1 bring-up, 2 B words, 3 S1, 4 bit 9 on, 5 C words, 6 S2, 7 end
        match *phase {
            0 | 2 | 3 | 5 | 6 => {
                if *n == 0 {
                    kprintln!("rngdump begin phase {} count {}", *phase, WORDS);
                    sent();
                }
                for _ in 0..PER_PASS / 8 {
                    match *phase {
                        0 => words_line(s, 'A'),
                        2 => words_line(s, 'B'),
                        3 => pairs_line(s, "S1"),
                        5 => words_line(s, 'C'),
                        _ => pairs_line(s, "S2"),
                    }
                }
                *n += PER_PASS;
                if *n >= WORDS {
                    (*phase, *n) = (*phase + 1, 0);
                }
            }
            1 => {
                *hw = enable_hw(s);
                wait_us(100_000);
                if *hw {
                    probe(s);
                }
                *phase = if *hw { 2 } else { 7 };
            }
            4 => {
                // SAFETY: core 0; one bit of RNG_CFG, bench image only.
                unsafe { rng::set_sar_enable(true) };
                wait_us(100_000);
                *phase = 5;
            }
            7 => {
                // SAFETY: as above: the bit goes back to its default before the source is offered to the rng process.
                unsafe { rng::set_sar_enable(false) };
                if *hw {
                    go_live(s);
                    timing(s);
                }
                kprintln!("rngdump end");
                sent();
                *phase = 8;
            }
            _ => capture::probe_done(),
        }
        true
    }
}
