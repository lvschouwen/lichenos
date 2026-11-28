//! The core 0 console commands (#660): `ver boot up clk wdt ipc help` on UART0, one `key=value` reply per command (the
//! grammar is `lichen_kcore::console`). Prod only: its `mod` line in main.rs is in both esp32p4 profiles, so the file
//! gates itself.
//!
//! Core 0's `serve` loop calls `poll` once per pass (every tick at most a millisecond late). `poll` takes at most
//! `RX_BURST` bytes from the RX FIFO, never waits, and is never called from a trap. State is read by copy on core 0
//! (the RWDT registers, the service totals, the BootInfo copy), so nothing a running app does is held up or raced.
//! `mem ps faults run kill` parse but answer `err reason=not_implemented` until W3 (#660 slice D).
#![cfg(all(feature = "esp32p4", not(feature = "check")))]

use crate::global::Global;
use crate::platform::hw;
use crate::prod::BUILD_ID;
use crate::sched::MAX_PROCS;
use lichen_kcore::console::{
    self as con, Action, BootInfo as BootView, ClockInfo, Command, IpcInfo, Rx, Snapshot, VersionInfo, WdtInfo,
};

/// RX bytes taken per `poll`: bounds the time spent here when the host streams.
const RX_BURST: usize = 64;
/// Production clocks (prod::boot: CPU 360 MHz, PSRAM 120 MHz).
const CPU_HZ: u32 = 360_000_000;
const PSRAM_HZ: u32 = 120_000_000;

static RX: Global<Rx> = Global::new(Rx::new());

/// Room the console ring must have free before a reply starts: the longest reply line is under 128 bytes and a
/// reply is at most two lines, so with this free the whole reply fits and no app output is pushed out of the ring.
const REPLY_ROOM: usize = 256;
/// Room for the `err reason=busy` line alone.
const BUSY_ROOM: usize = 24;

/// Poll the console: assemble received bytes into lines and answer each complete one. Core 0, outside a trap.
pub fn poll() {
    // SAFETY: core 0's service loop is the only caller; the reference ends with this call and no reply path re-enters.
    let rx = unsafe { RX.get() };
    rx.poll(RX_BURST, MAX_PROCS as u8, hw::uart::get_byte, act);
}

fn act(a: Action) {
    let free = crate::platform::console_free();
    if free < REPLY_ROOM {
        // The ring is full of app output: say so if even that fits, else the request is dropped (host retries).
        if free >= BUSY_ROOM {
            reply_error("busy");
        }
        return;
    }
    match a {
        Action::Reject(r) => reply_error(r),
        Action::Do(Command::Mem | Command::Ps | Command::Faults | Command::Run(_) | Command::Kill(_)) => {
            reply_error("not_implemented")
        }
        Action::Do(cmd) => reply(&cmd),
    }
}

fn reply_error(reason: &str) {
    let _ = con::render_error(&mut crate::console::Console, reason);
}

fn reply(cmd: &Command) {
    let mut hex = [0u8; 8];
    let stage = con::hex_u32(crate::bootstate::booted().map_or(0, |i| i.stage_build), &mut hex);
    let booted = crate::bootstate::booted();
    let mut rbuf = [0u8; 13];
    let reset = booted.map_or("none", |i| con::reset_name(i.reset_reason[0], &mut rbuf));
    let t = crate::services::totals();
    let wd = crate::health::feed_stats();
    let snap = Snapshot {
        version: VersionInfo {
            kernel: "lichen-v3",
            stage: if booted.is_some() { stage } else { "-" },
            build: BUILD_ID,
        },
        // No BootInfo under load-ram: slot 0, count 0, reset "none".
        boot: BootView { slot: booted.map_or(0, |i| i.slot), reset, count: booted.map_or(0, |i| i.attempts as u32) },
        uptime_ms: crate::timebase::now_us() / 1000,
        clock: ClockInfo { cpu_hz: CPU_HZ, psram_hz: PSRAM_HZ },
        pools: &[],
        procs: &[],
        // Forwarded syscalls only: core 1 serves its own without core 0.
        ipc: IpcInfo { sent: t.sent, recv: t.recv, dropped: t.dropped, syscalls: t.recv },
        faults: &[],
        wdt: WdtInfo {
            enabled: wd.armed && hw::rwdt::enabled(),
            timeout_ms: wd.timeout_ms.min(u32::MAX as u64) as u32,
            feeds: wd.feeds,
            since_feed_ms: wd.since_feed_ms.unwrap_or(0).min(u32::MAX as u64) as u32,
        },
    };
    let _ = con::render_or_truncated(cmd, &snap, &mut crate::console::Console);
}
