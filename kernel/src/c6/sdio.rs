//! `c6 sdio` (#722 S7a, hosted by the c6 dev image): the SDMMC host on slot 1 against the C6's own SDIO slave, the
//! first time the host core runs on the chip. The sequence from #722: on core 0 claim the host (once per boot, its
//! descriptor table a 64-byte line of kernel RAM checked by the DMA map), route the slot's pins one bit wide, reset
//! the C6 into its own flash, wait at least 700 ms for its firmware to bring the slave up, then `sdio::init` (CMD5 to
//! the clock ladder). The record carries the init result, the card's manufacturer id, bus width, speed and clock, and
//! ANA_PLL_CTRL0 bit 4 (rev-722 L4: does the SDIO PLL report its calibration on rev 1?).
//!
//! Dev-image limit (rev-720 L1): `sdio::init` runs in one serve pass and is bounded by its own retry constants, not
//! by a pass budget. A slave that answers CMD5 but never reports ready costs up to about 2.2 s (100 OP_COND tries at
//! 10 ms, then the function-ready polls): no console, IPC or RWDT feed meanwhile, above the health monitor's 1 s gap
//! (it restarts its stable run) and under its 3 s hang limit. A step machine across passes comes with the C1 link
//! driver (#636); the init's tries are #722's constants, not a `Config` field, so this command does not shorten them.
// The c6-link-bench image (#794) shares the claim and the card init; the record printing is c6-dev's.
#![cfg_attr(not(feature = "c6-dev"), allow(dead_code))]
use crate::global::Global;
use crate::platform::hw::{self, sdio, sdmmc};
use crate::{kreply, kreplyln};
use core::fmt::{self, Write};

/// The C6's firmware needs this long after EN rises before its slave answers CMD5 (#722).
pub const BOOT_WAIT_US: u64 = 700_000;

/// The IDMAC descriptor table: `sdmmc::TABLE_BYTES` (4 descriptors), on a `DMA_ALIGN` line, in the kernel's .bss.
#[repr(C, align(64))]
struct Table([u8; sdmmc::TABLE_BYTES as usize]);
const _: () = assert!(sdmmc::TABLE_BYTES == 64 && sdmmc::DMA_ALIGN == 64);

static TABLE: Global<Table> = Global::new(Table([0; sdmmc::TABLE_BYTES as usize]));
static HOST: Global<Option<sdmmc::Host<sdmmc::Mmio>>> = Global::new(None);

/// Claim the host (first time), route the pins and reset the C6: the init may run `BOOT_WAIT_US` later.
pub fn start() -> Result<(), &'static str> {
    // SAFETY: core 0's serve loop only, outside any trap; the reference ends with this function.
    let host = unsafe { HOST.get() };
    if host.is_none() {
        // SAFETY: only the address of the static is taken; the DMA map checks it lies in kernel RAM.
        let addr = unsafe { TABLE.get() } as *mut Table as u32;
        let table = crate::dma::map().buf(addr, sdmmc::TABLE_BYTES, sdmmc::DMA_ALIGN).map_err(|_| "dma_table")?;
        // SAFETY: core 0, outside any trap handler. The host has one owner per boot: if another driver (the SD card,
        // #630) claimed it first, `claim` returns None and this command answers `sdmmc_claimed`.
        match unsafe { sdmmc::claim(table) } {
            Some(Ok(h)) => *host = Some(h),
            Some(Err(_)) => return Err("sdmmc_init"),
            None => return Err("sdmmc_claimed"),
        }
    }
    sdio::route_pins(sdmmc::Width::One).map_err(|_| "route")?;
    hw::c6::reset_pulse();
    Ok(())
}

/// The card init, then its record. Ok when the card came up.
pub fn finish() -> Result<(), &'static str> {
    // SAFETY: as in `start`.
    let Some(h) = (unsafe { HOST.get() }).as_mut() else { return Err("sdmmc_claimed") };
    let r = sdio::init(h, &sdio::DEFAULT, &mut |w| {
        let _ = sdio::route_pins(w);
    });
    let pll = hw::clock::sdmmc::sdio_pll_cal_end() as u8;
    match &r {
        Ok(c) => {
            let (manf, card) = c.manfid.map_or((None, None), |(m, k)| (Some(m), Some(k)));
            kreplyln!(
                "c6sdio init=ok manfid={} card={} width={} hs={} hz={} rca={} cccr={} pll_cal_end={pll}",
                Hex16(manf),
                Hex16(card),
                if c.width == sdmmc::Width::Four { 4 } else { 1 },
                c.high_speed as u8,
                c.hz,
                c.rca,
                c.cccr_rev
            )
        }
        Err(e) => {
            kreply!("c6sdio init=");
            let _ = write!(Token(&mut crate::console::Raw), "{e:?}");
            kreplyln!(" manfid=- card=- width=- hs=0 hz=0 rca=0 cccr=0 pll_cal_end={pll}");
        }
    }
    r.map(|_| ()).map_err(|_| "sdio")
}

struct Hex16(Option<u16>);
impl fmt::Display for Hex16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(v) => write!(f, "{v:#06x}"),
            None => f.write_char('-'),
        }
    }
}

/// A `Debug` text as one reply token: anything but letters, digits and `_` becomes `_`.
struct Token<'a, W: Write>(&'a mut W);
impl<W: Write> Write for Token<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.chars().try_for_each(|c| self.0.write_char(if c.is_ascii_alphanumeric() { c } else { '_' }))
    }
}

/// The claimed host, once `start` has run (the link bench's glue drives it; core 0 only).
#[cfg(feature = "c6-link-bench")]
pub fn host() -> Option<&'static mut sdmmc::Host<sdmmc::Mmio>> {
    // SAFETY: core 0's serve loop only, one pass at a time; the reference ends with that pass.
    unsafe { HOST.get() }.as_mut()
}

/// The card init without a record (the link bench re-enumerates after every C6 reset).
#[cfg(feature = "c6-link-bench")]
pub fn init_quiet(h: &mut sdmmc::Host<sdmmc::Mmio>) -> Result<(), sdio::Error> {
    sdio::init(h, &sdio::DEFAULT, &mut |w| {
        let _ = sdio::route_pins(w);
    })
    .map(|_| ())
}
