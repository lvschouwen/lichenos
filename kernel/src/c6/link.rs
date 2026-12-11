//! UART1 to the C6's ROM loader, pumped against `c6rom::Session` (#719) within a time budget per serve pass.
//!
//! The UART FIFOs hold 128 bytes; at 3.6864 Mbaud that is a third of a millisecond, less than one 1 ms `wfi` between
//! passes. The protocol is stop-and-wait (one request in flight), so what can wait in the RX FIFO between passes is
//! the rest of one reply. A READ_FLASH_SLOW reply (64 data bytes, up to twice that SLIP-escaped) could overflow it,
//! so a pass that used its budget while one is in flight runs on for up to `EXTRA_US` more to take it in (the ROM's
//! turnaround is UNVERIFIED, #642 R2; a reply later than that waits in the FIFO); every other reply is short.
use crate::platform::hw::{self, uart::u1};
use crate::timebase::now_us;
use lichen_kcore::c6rom::{Io, Job, Op, Poll, RomError, Session};

/// The ROM loader's rate after reset (it auto-bauds on SYNC; esptool's default), and the C6's boot log rate.
pub const BASE_BAUD: u32 = 115_200;
/// PLL_F80M: 3.6864 Mbaud is 0.06 % off from it, 0.35 % from the 40 MHz crystal (uart::u1::divider).
const SRC: u1::Source = u1::Source::Pll80M;
/// How far past its budget a pass may run to take in a READ_FLASH_SLOW reply.
const EXTRA_US: u64 = 4_000;

pub struct Link {
    s: Session,
}

impl Link {
    pub const fn new() -> Link {
        Link { s: Session::new(BASE_BAUD) }
    }

    /// UART1 at `baud`, its FIFOs emptied. False if the UART refused the rate.
    pub fn uart(baud: u32) -> bool {
        u1::init(SRC, baud).is_ok()
    }

    /// Reset the C6 into its ROM loader and start a fresh session at 115200 with `Info` (SYNC, security info, chip
    /// magic: a secured or foreign chip is refused before any flash job). Blocks about 150 ms (`c6::enter_rom`: the
    /// reset and boot holds), once per ROM session. Resets the TCA8418 too (#629).
    pub fn enter(&mut self) -> Result<(), RomError> {
        hw::c6::enter_rom();
        if !Self::uart(BASE_BAUD) {
            return Err(RomError::BadArg);
        }
        self.s.restart(BASE_BAUD); // in place: no 1.2 KB session on the stack (#734)
        self.s.start(Job::Info)
    }

    pub fn start(&mut self, job: Job) -> Result<(), RomError> {
        self.s.start(job)
    }

    pub fn baud(&self) -> u32 {
        self.s.baud()
    }

    /// Move bytes both ways and drive the job for about `budget_us`; returns at once on Done, Failed or Idle.
    pub fn pump(&mut self, io: &mut dyn Io, budget_us: u64) -> Poll {
        let t0 = now_us();
        loop {
            let mut b = [0u8; 1];
            while u1::tx_ready() && self.s.next_tx(&mut b) == 1 {
                u1::put_byte(b[0]);
            }
            let mut rx = [0u8; 32];
            let mut n = 0;
            while n < rx.len() {
                match u1::get_byte() {
                    Some(x) => (rx[n], n) = (x, n + 1),
                    None => break,
                }
            }
            self.s.feed_rx(&rx[..n]);
            let p = self.s.poll(now_us(), io);
            // a streamed write waiting for its source (#734): nothing in flight, nothing to pump until it has more
            if !matches!(p, Poll::Progress { .. }) || self.s.starved() {
                return p;
            }
            let spent = now_us() - t0;
            let reading = self.s.waiting() == Some(Op::ReadFlashSlow);
            if spent >= budget_us && !(reading && spent < budget_us + EXTRA_US) {
                return p;
            }
        }
    }
}
