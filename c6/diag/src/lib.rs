//! The C6's diag line (#735, directive §7): one `key=value` ASCII line with everything the P4's diag path needs to
//! judge the C6's health. The kernel prints it on the UART every 10 s now; when the SDIO slave (N3) brings the link up,
//! the same line goes out on lichen-link's Diag channel (channel 1) as its payload, so the P4 shows it unchanged in its
//! existing line-based diag console. The wire use of channel 1 is a proposal for the P4 side (#636 / N1); the payload is this line without its newline.
//!
//! Field order is fixed and new fields are only appended (the P4 parses by key, but a fixed order keeps lines
//! comparable by eye). A value the C6 cannot measure yet is left out, never invented.
//!
//! `c6 up s=<uptime s> fw=<8 hex> rst=<reset reason> cpu=<MHz measured> load=<%> flash=<qio|dio><MHz>
//!  sram_static=<B> sw=<switches> pre=<preemptions> wdt_miss=<ticks MWDT0 was not fed> wd_resets=<watchdog resets
//!  before this boot> stray=<stray interrupts> [heap_free=<B> heap_min=<B> [heap_big=<B>]] stack_free=<B>,<B>,...
//!  guards=<stacks guarded|fail-<why>> [<key>=<n> ...]`
//!
//! The optional tail is a subsystem's counters (`Snapshot::tail`; the SDIO slave's `sd_*`, #736), appended last.
#![no_std]
#![forbid(unsafe_code)]

use boot_core::console::Console;

pub mod users;

/// The heap's numbers (low-water mark and largest free block); none until the C6 has a heap. `largest` is `None` when
/// the allocator cannot tell (esp-alloc 0.11 reports free and peak use, not its largest block, #735): left out, not guessed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Heap {
    pub free: u32,
    pub min_free: u32,
    pub largest: Option<u32>,
}

/// What the PMP stack guards came to at start (#754): how many stacks are guarded, or why the plan was refused (then
/// none is, and an overflow corrupts silently again; rev-754 L2 makes that visible after the boot lines scrolled away).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guards {
    Installed(u32),
    /// A stack not on a guard boundary.
    Layout,
    Overlap,
    /// No free PMP entries.
    Entries,
    /// An active PMP entry the ROM left would decide the access first.
    Shadowed,
}

impl Guards {
    const FAIL_MAX: usize = "fail-shadowed".len();
    fn write<C: Console>(self, c: &mut C) {
        c.puts(match self {
            Guards::Installed(n) => return c.dec(n),
            Guards::Layout => "fail-layout",
            Guards::Overlap => "fail-overlap",
            Guards::Entries => "fail-entries",
            Guards::Shadowed => "fail-shadowed",
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshot<'a> {
    pub uptime_s: u32,
    pub fw_id: u32,
    pub reset_reason: Option<u32>,
    pub cpu_mhz: u32,
    pub load_permille: u32,
    /// From the stage's BootInfo; `None` without one.
    pub flash: Option<(bool, u8)>,
    /// SRAM the image, bss and stacks take (the link map), of 512 KB.
    pub sram_static: u32,
    pub switches: u32,
    pub preemptions: u32,
    pub wdt_miss: u32,
    pub wd_resets: u32,
    pub stray: u32,
    pub heap: Option<Heap>,
    /// Unused bytes per live thread (fill-pattern high-water marks), in thread-slot order.
    pub stack_free: &'a [u32],
    /// `None` before the kernel installs guards.
    pub guards: Option<Guards>,
    /// Counters of a subsystem, appended after `guards` as ` key=value` (at most [`TAIL_MAX`]; the SDIO slave's, #736).
    pub tail: &'a [(&'a str, u32)],
}

/// Most tail fields a line carries, each at most [`TAIL_KEY_MAX`] key characters and a u32.
pub const TAIL_MAX: usize = 24;
pub const TAIL_KEY_MAX: usize = 10;

pub const PREFIX: &str = "c6 up s=";

pub fn write_line<C: Console>(c: &mut C, s: &Snapshot) {
    c.puts(PREFIX);
    c.dec(s.uptime_s);
    c.puts(" fw=");
    for i in (0..8).rev() {
        c.put(b"0123456789abcdef"[((s.fw_id >> (i * 4)) & 0xF) as usize]);
    }
    if let Some(r) = s.reset_reason {
        c.puts(" rst=");
        c.dec(r);
    }
    c.puts(" cpu=");
    c.dec(s.cpu_mhz);
    c.puts(" load=");
    c.dec(s.load_permille / 10);
    c.put(b'%');
    if let Some((qio, mhz)) = s.flash {
        c.puts(" flash=");
        c.puts(if qio { "qio" } else { "dio" });
        c.dec(mhz as u32);
    }
    for (k, v) in [
        (" sram_static=", s.sram_static),
        (" sw=", s.switches),
        (" pre=", s.preemptions),
        (" wdt_miss=", s.wdt_miss),
        (" wd_resets=", s.wd_resets),
        (" stray=", s.stray),
    ] {
        c.puts(k);
        c.dec(v);
    }
    if let Some(h) = s.heap {
        for (k, v) in [(" heap_free=", Some(h.free)), (" heap_min=", Some(h.min_free)), (" heap_big=", h.largest)] {
            if let Some(v) = v {
                c.puts(k);
                c.dec(v);
            }
        }
    }
    c.puts(" stack_free=");
    for (i, v) in s.stack_free.iter().enumerate() {
        if i > 0 {
            c.put(b',');
        }
        c.dec(*v);
    }
    if let Some(g) = s.guards {
        c.puts(" guards=");
        g.write(c);
    }
    for (k, v) in s.tail.iter().take(TAIL_MAX) {
        c.put(b' ');
        c.puts(k);
        c.put(b'=');
        c.dec(*v);
    }
    c.put(b'\n');
}

/// The longest line `write_line` can produce (all fields at their widest, `threads` stacks): a link frame or a UART
/// buffer that holds this holds every line.
pub const fn max_len(threads: usize) -> usize {
    // fixed text and the widest numbers: u32 decimal 10 digits, fw 8 hex
    let fixed = PREFIX.len() + 10 + " fw=".len() + 8 + " rst=".len() + 10 + " cpu=".len() + 10 + " load=".len() + 3 + 1;
    let flash = " flash=".len() + 3 + 3;
    let counters = " sram_static=".len()
        + " sw=".len()
        + " pre=".len()
        + " wdt_miss=".len()
        + " wd_resets=".len()
        + " stray=".len()
        + 6 * 10;
    let heap = " heap_free=".len() + " heap_min=".len() + " heap_big=".len() + 3 * 10;
    let stacks = " stack_free=".len() + threads * 11;
    let guards = " guards=".len() + if Guards::FAIL_MAX > 10 { Guards::FAIL_MAX } else { 10 };
    let tail = TAIL_MAX * (1 + TAIL_KEY_MAX + 1 + 10);
    fixed + flash + counters + heap + stacks + guards + tail + 1
}

/// A line formatted in memory first (rev-735-r2 L1): the kernel writes it to the UART afterwards with interrupts on,
/// so the ~17 ms a full line takes at 115200 no longer masks the tick. Bytes past `N` are dropped and counted.
pub struct Line<const N: usize> {
    buf: [u8; N],
    n: usize,
    pub dropped: usize,
}

impl<const N: usize> Default for Line<N> {
    fn default() -> Self {
        Line { buf: [0; N], n: 0, dropped: 0 }
    }
}

impl<const N: usize> Line<N> {
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.n]
    }
}

impl<const N: usize> Console for Line<N> {
    fn put(&mut self, b: u8) {
        if self.n < N {
            self.buf[self.n] = b;
            self.n += 1;
        } else {
            self.dropped += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    struct Buf(Vec<u8>);
    impl Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b);
        }
    }
    fn line(s: &Snapshot) -> String {
        let mut b = Buf(Vec::new());
        write_line(&mut b, s);
        String::from_utf8(b.0).unwrap()
    }

    #[test]
    fn the_line_has_every_field_in_order() {
        let stacks = [812, 400, 2100, 600, 640];
        let s = Snapshot {
            uptime_s: 20,
            fw_id: 0xba45_cc36,
            reset_reason: Some(1),
            cpu_mhz: 160,
            load_permille: 305,
            flash: Some((true, 80)),
            sram_static: 31_606,
            switches: 4_000,
            preemptions: 12,
            wdt_miss: 0,
            wd_resets: 0,
            stray: 0,
            heap: None,
            stack_free: &stacks,
            guards: Some(Guards::Installed(6)),
            tail: &[("sd_rx", 3), ("sd_up", 1)],
        };
        assert_eq!(
            line(&s),
            "c6 up s=20 fw=ba45cc36 rst=1 cpu=160 load=30% flash=qio80 sram_static=31606 sw=4000 pre=12 wdt_miss=0 \
             wd_resets=0 stray=0 stack_free=812,400,2100,600,640 guards=6 sd_rx=3 sd_up=1\n"
        );
    }

    #[test]
    fn a_refused_guard_plan_shows_in_every_line() {
        for (g, t) in [
            (Guards::Layout, " guards=fail-layout\n"),
            (Guards::Overlap, " guards=fail-overlap\n"),
            (Guards::Entries, " guards=fail-entries\n"),
            (Guards::Shadowed, " guards=fail-shadowed\n"),
        ] {
            let l = line(&Snapshot { stack_free: &[1], guards: Some(g), ..Default::default() });
            assert!(l.ends_with(&std::format!("stack_free=1{t}")), "{l}");
        }
        assert!(!line(&Snapshot { stack_free: &[], ..Default::default() }).contains("guards="));
    }

    #[test]
    fn unknown_values_are_left_out_and_the_heap_appears_when_there_is_one() {
        let s = Snapshot { stack_free: &[], ..Default::default() };
        let l = line(&s);
        assert!(!l.contains("rst=") && !l.contains("flash=") && !l.contains("heap"), "{l}");
        let h = Snapshot {
            heap: Some(Heap { free: 1, min_free: 2, largest: Some(3) }),
            stack_free: &[],
            ..Default::default()
        };
        assert!(line(&h).contains(" heap_free=1 heap_min=2 heap_big=3 stack_free=\n"));
        let no_big = Snapshot {
            heap: Some(Heap { free: 1, min_free: 2, largest: None }),
            stack_free: &[],
            ..Default::default()
        };
        assert!(line(&no_big).contains(" heap_free=1 heap_min=2 stack_free=\n"), "{}", line(&no_big));
    }

    #[test]
    fn a_line_buffer_holds_the_widest_line_and_counts_overflow() {
        let mut l = Line::<{ max_len(8) }>::default();
        let stacks = [u32::MAX; 8];
        let tail = [("abcdefghij", u32::MAX); TAIL_MAX];
        let w = Snapshot { uptime_s: u32::MAX, stack_free: &stacks, tail: &tail, ..Default::default() };
        write_line(&mut l, &w);
        assert_eq!(l.dropped, 0);
        assert_eq!(l.bytes().last(), Some(&b'\n'));
        let mut small = Line::<4>::default();
        small.puts("c6 up");
        assert_eq!((small.bytes(), small.dropped), (&b"c6 u"[..], 1));
    }

    #[test]
    fn the_widest_line_fits_max_len() {
        let stacks = [u32::MAX; 8];
        let s = Snapshot {
            uptime_s: u32::MAX,
            fw_id: u32::MAX,
            reset_reason: Some(u32::MAX),
            cpu_mhz: u32::MAX,
            load_permille: 1000,
            flash: Some((false, 255)),
            sram_static: u32::MAX,
            switches: u32::MAX,
            preemptions: u32::MAX,
            wdt_miss: u32::MAX,
            wd_resets: u32::MAX,
            stray: u32::MAX,
            heap: Some(Heap { free: u32::MAX, min_free: u32::MAX, largest: Some(u32::MAX) }),
            stack_free: &stacks,
            guards: Some(Guards::Installed(u32::MAX)),
            tail: &[("abcdefghij", u32::MAX); TAIL_MAX],
        };
        assert!(line(&s).len() <= max_len(8), "{} > {}", line(&s).len(), max_len(8));
        let s = Snapshot { guards: Some(Guards::Shadowed), ..s };
        assert!(line(&s).len() <= max_len(8), "{} > {}", line(&s).len(), max_len(8));
    }
}
