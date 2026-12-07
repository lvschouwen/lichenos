//! The A/B suite (#648 P3b): the same kernels twice per repeat, once with autoload verified off (A) and once with the build's knob on
//! (B), alternating (A B, B A, A B ...) inside one boot. Median and spread per kernel come from `lichen_perflab::ab`.
//!
//! Every kernel checks its data against a reference that does not read memory (`ab::fill_*`) or against the first A arm (the random
//! reads and the ring's end pointer), so a prefetch that corrupts or serves stale data stops the run at once as a failed point.
use crate::autoload;
use crate::con::{begin, check, pass_if, perf};
use crate::cores;
use crate::cpu;
use crate::hw::{ticks, TICK_HZ};
use crate::irq;
use crate::mem::*;
use crate::membench::{build_ring, chase, copy_words, random_reads, read_words, verify_ring, write_words};
use core::hint::black_box;
use lichen_kcore::check::Verdict;
use lichen_perflab::ab::{b_first, fill_crc, fill_xor, Better, Samples, MAX_RUNS, MIN_RUNS};
use lichen_perflab::autoload::{Knob, Plan, Pre, PRE_L1D, PRE_L2};
use lichen_perflab::kern::crc32_update;
use lichen_perflab::line::Val;
use lichen_perflab::rate::{mb_s_x100, ns_x100};
use lichen_perflab::rng::Rng;

const SEQ: usize = 4 << 20;
const WORDS: u32 = (SEQ / 4) as u32;
const RING: usize = 8 << 20;
const FILL: u32 = 0x5A5A_1234;
const WRITE_FILL: u32 = 0xA5A5_4321;
const CRC_BYTES: usize = 256 << 10;
const CODE_ADDS: usize = (512 << 10) / 4 - 1;
const HOPS: u32 = 100_000;
const RAND_N: u32 = 65_536;

/// (name with its unit, better, hundredths)
const KERNS: [(&str, Better, bool); 13] = [
    ("seq_read_mb_s", Better::Higher, true),
    ("seq_write_mb_s", Better::Higher, true),
    ("copy_mb_s", Better::Higher, true),
    ("rand_read_ns", Better::Lower, true),
    ("chase_8m_ns", Better::Lower, true),
    ("stream_read_mb_s", Better::Higher, true),
    ("code_psram_cycles_per_instr", Better::Lower, true),
    ("crc_256k_mb_s", Better::Higher, true),
    ("dual_c0_read_mb_s", Better::Higher, true),
    ("dual_c1_read_mb_s", Better::Higher, true),
    ("irq_latency_median_ns", Better::Lower, false),
    ("irq_latency_max_ns", Better::Lower, false),
    ("irq_jitter_max_ns", Better::Lower, false),
];

/// What the first A arm saw: the references that cannot be computed without reading the ring.
#[derive(Default)]
struct Golden {
    rand_xor: Option<u32>,
    chase_end: Option<u32>,
}
fn golden(slot: &mut Option<u32>, v: u32) -> bool {
    *slot.get_or_insert(v) == v
}

/// Fail the run with the kernel's name.
fn need(ok: bool, kernel: &str, what: &str) -> Option<()> {
    if !ok {
        check("648.ab.integrity", Verdict::Fail, format_args!("{kernel}: {what}"));
    }
    ok.then_some(())
}

fn setup(expect_crc: &mut u32) -> Option<()> {
    let o = &PSRAM_OFFSETS;
    write_words(cached(o.read), SEQ / 4, FILL);
    wb_inv(cached(o.read), SEQ);
    // the ring: built and verified once, with autoload off; the kernels only read it
    let slots = RING / 128;
    // SAFETY: the permutation scratch is 1 MB of the permutation window (the code copy overwrites it later); `slots` u32 fit.
    let perm = unsafe { core::slice::from_raw_parts_mut(cached(o.perm) as *mut u32, slots) };
    let base = cached(o.chase);
    build_ring(base, 128, perm, &mut Rng::new(RING as u32 ^ 128));
    wb_inv(base, RING);
    need(verify_ring("lab.ab.ring", base, 128, perm), "setup", "the ring read back wrong")?;
    need(cpu::code_write(cached(o.perm), CODE_ADDS, CODE_ADDS + 1), "setup", "code does not fit")?;
    *expect_crc = fill_crc(FILL, (CRC_BYTES / 4) as u32);
    Some(())
}

fn rate(bytes: usize, t: u64) -> u32 {
    mb_s_x100(bytes as u64, t, TICK_HZ) as u32
}

fn seq_read() -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.read);
    wb_inv(base, SEQ);
    let t0 = ticks();
    let s = read_words(base, SEQ / 4);
    let t = ticks() - t0;
    need(s == fill_xor(FILL, WORDS), "seq_read", "checksum differs from the fill")?;
    Some(rate(SEQ, t))
}

fn seq_write() -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.write);
    wb_inv(base, SEQ);
    let t0 = ticks();
    write_words(base, SEQ / 4, WRITE_FILL);
    wb_inv(base, SEQ);
    let t = ticks() - t0;
    // the lines are gone: this read is what the chip holds
    need(
        read_words(base, SEQ / 4) == fill_xor(WRITE_FILL, WORDS),
        "seq_write",
        "read-back differs from what was written",
    )?;
    Some(rate(SEQ, t))
}

fn copy() -> Option<u32> {
    let o = &PSRAM_OFFSETS;
    let (src, dst) = (cached(o.read), cached(o.copy_dst));
    wb_inv(src, SEQ);
    wb_inv(dst, SEQ);
    let t0 = ticks();
    copy_words(dst, src, SEQ / 4);
    wb_inv(dst, SEQ);
    let t = ticks() - t0;
    need(read_words(dst, SEQ / 4) == fill_xor(FILL, WORDS), "copy", "the copy read back wrong")?;
    Some(rate(SEQ, t))
}

fn rand_read(g: &mut Golden) -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.chase);
    wb_inv(base, RING);
    let t0 = ticks();
    let s = random_reads(base, (RING / 4) as u32, RAND_N, &mut Rng::new(0x1234_5678));
    let t = ticks() - t0;
    need(golden(&mut g.rand_xor, s), "rand_read", "checksum differs from the first arm")?;
    Some(ns_x100(t, RAND_N as u64, TICK_HZ) as u32)
}

fn chase_8m(g: &mut Golden) -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.chase);
    wb_inv(base, RING);
    let t0 = ticks();
    let end = chase(base, HOPS);
    let t = ticks() - t0;
    need(golden(&mut g.chase_end, end as u32), "chase_8m", "the chase ended elsewhere than in the first arm")?;
    Some(ns_x100(t, HOPS as u64, TICK_HZ) as u32)
}

/// 4 MB read in blocks, the next block preloaded while the current one is read when `pre` asks for it (B arm only).
fn stream_read(pre: Pre, use_pre: bool, line: u32) -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.read);
    wb_inv(base, SEQ);
    // one block per preload command (the L1D size field is 14 bits, L2's 16)
    let (engine, block) = match pre {
        Pre::L1d => (&PRE_L1D, 8usize << 10),
        _ => (&PRE_L2, 32usize << 10),
    };
    let preload = use_pre && pre != Pre::Off;
    let blocks = SEQ / block;
    let (t0, mut x) = (ticks(), 0u32);
    if preload {
        autoload::preload_start(engine, base, engine.chunk(block as u32, line, block as u32));
    }
    for i in 0..blocks {
        if preload {
            need(autoload::preload_wait(engine), "stream_read", "a preload did not finish")?;
            if i + 1 < blocks {
                let next = base + (i + 1) * block;
                autoload::preload_start(engine, next, engine.chunk(block as u32, line, block as u32));
            }
        }
        x ^= read_words(base + i * block, block / 4);
    }
    let t = ticks() - t0;
    need(x == fill_xor(FILL, WORDS), "stream_read", "checksum differs from the fill")?;
    Some(rate(SEQ, t))
}

fn crc_256k(expect: u32) -> Option<u32> {
    let base = cached(PSRAM_OFFSETS.read);
    wb_inv(base, CRC_BYTES);
    // SAFETY: 256 KB of the mapped read window, nothing writes it now.
    let data = unsafe { core::slice::from_raw_parts(base as *const u8, CRC_BYTES) };
    let t0 = ticks();
    let c = crc32_update(!0, data);
    let t = ticks() - t0;
    need(c == expect, "crc_256k", "CRC over the cached read differs from the reference")?;
    Some(rate(CRC_BYTES, t))
}

fn dual(mhz: u64) -> Option<(u32, u32)> {
    wb_inv(cached(PSRAM_OFFSETS.read), SEQ);
    wb_inv(cached(PSRAM_OFFSETS.write), SEQ);
    let Some((c0, c1, x)) = cores::ab_pair(mhz) else {
        check("648.ab.dual", Verdict::Fail, format_args!("core 1 did not answer"));
        return None;
    };
    need(x == fill_xor(FILL, WORDS), "dual", "core 0's read differs from the fill")?;
    Some((c0, c1))
}

struct Ctx {
    mhz: u64,
    line: u32,
    pre: Pre,
    expect_crc: u32,
    g: Golden,
}

fn arm_run(c: &mut Ctx, b: bool) -> Option<[u32; KERNS.len()]> {
    let o = &PSRAM_OFFSETS;
    // (rev-648p L2) the temperature is not sampled per arm-run: the integrity passes that follow log it every few seconds
    let mut v = [0u32; KERNS.len()];
    v[0] = seq_read()?;
    v[1] = seq_write()?;
    v[2] = copy()?;
    v[3] = rand_read(&mut c.g)?;
    v[4] = chase_8m(&mut c.g)?;
    v[5] = stream_read(c.pre, b, c.line)?;
    v[6] = cpu::code_cold_rate(cached(o.perm), CODE_ADDS, 8) as u32;
    v[7] = crc_256k(c.expect_crc)?;
    (v[8], v[9]) = dual(c.mhz)?;
    wb_inv(cached(o.chase), RING);
    (v[10], v[11], v[12]) = irq::ab_sample()?;
    black_box(&v);
    Some(v)
}

/// Switch to arm A (off, read back off) or B (the knob's plan). False with the engines off when it did not take.
fn switch(b: bool, plan: &Plan) -> bool {
    if b {
        autoload::apply(plan)
    } else {
        autoload::off_raw() && autoload::all_off()
    }
}

fn report(s: &[Samples; KERNS.len()], runs: usize) {
    let (mut win, mut loss, mut noise) = (0u64, 0u64, 0u64);
    for (i, (name, better, x100)) in KERNS.iter().enumerate() {
        let Some(c) = s[i].compare(*better) else { continue };
        let val = |v: u32| if *x100 { Val::F2(v as i64) } else { Val::U(v as u64) };
        let mut metric = [0u8; 64];
        let m = join(&mut metric, "lab.ab.", name);
        perf(
            m,
            &[
                ("runs", Val::U(c.runs as u64)),
                ("a_median", val(c.a.median)),
                ("a_min", val(c.a.min)),
                ("a_max", val(c.a.max)),
                ("b_median", val(c.b.median)),
                ("b_min", val(c.b.min)),
                ("b_max", val(c.b.max)),
                ("delta_pct", Val::F2(c.delta_pct_x100)),
                ("verdict", Val::U(c.verdict.code())),
            ],
        );
        match c.verdict.code() {
            1 => win += 1,
            2 => {
                loss += 1;
                check(
                    "648.ab.loss",
                    Verdict::Info,
                    format_args!(
                        "{name}: B worse than A, ranges apart, {:+} hundredths of a percent",
                        c.delta_pct_x100
                    ),
                );
            }
            _ => noise += 1,
        }
    }
    perf(
        "lab.ab.summary",
        &[("runs", Val::U(runs as u64)), ("win", Val::U(win)), ("loss", Val::U(loss)), ("noise", Val::U(noise))],
    );
}

fn join<'a>(buf: &'a mut [u8; 64], a: &str, b: &str) -> &'a str {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    buf[..x.len()].copy_from_slice(x);
    buf[x.len()..x.len() + y.len()].copy_from_slice(y);
    core::str::from_utf8(&buf[..x.len() + y.len()]).unwrap_or("lab.ab.bad")
}

/// `runs` repeats of A and B. False at the first failed point (corruption, a stalled core, an arm that did not switch).
pub fn run(knob: Knob, plan: &Plan, runs: usize, mhz: u64, l2_line: u32) -> bool {
    begin("autoload");
    if !(MIN_RUNS..=MAX_RUNS).contains(&runs) {
        check("648.ab", Verdict::Fail, format_args!("{runs} repeats: allowed {MIN_RUNS}..={MAX_RUNS}"));
        return false;
    }
    let mut ctx = Ctx { mhz, line: l2_line, pre: knob.pre, expect_crc: 0, g: Golden::default() };
    if !cores::ab_start() {
        return false;
    }
    irq::ab_setup();
    autoload::off_raw();
    if setup(&mut ctx.expect_crc).is_none() {
        return false;
    }
    check("648.ab", Verdict::Info, format_args!("{runs} repeats of A (off) and B ({knob}), alternating, one boot"));
    let mut s = [Samples::new(); KERNS.len()];
    let mut switched_b = 0;
    for r in 0..runs {
        for k in 0..2 {
            let b = (k == 1) != b_first(r);
            if !pass_if_switch(switch(b, plan), b) {
                return false;
            }
            switched_b += b as u32;
            let Some(v) = arm_run(&mut ctx, b) else { return false };
            for (i, x) in v.iter().enumerate() {
                s[i].push(b, *x);
            }
        }
    }
    autoload::off_raw();
    pass_if(
        autoload::all_off(),
        "648.ab.arms",
        format_args!("{switched_b} B arms enabled and read back, every A arm read back off"),
    );
    report(&s, runs);
    true
}

fn pass_if_switch(ok: bool, b: bool) -> bool {
    if !ok {
        check("648.ab.arm", Verdict::Fail, format_args!("arm {} did not take", if b { "B" } else { "A" }));
    }
    ok
}
