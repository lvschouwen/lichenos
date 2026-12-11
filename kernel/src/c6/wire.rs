//! The P4 end of the C6 link's bus (#794): `lichen_link_host::Wire` over SDMMC slot 1, shared by prod's link
//! (`prodlink`) and the link bench (`linkbench`). The card is brought up by `sdio::Probe`, one bounded step per call, so a
//! C6 that is absent, booting or stuck never holds core 0's serve loop; the C6's EN line is not touched here (prod boot
//! releases it, `c6::start`).
use crate::global::Global;
use crate::platform::hw::{dma::KernelBuf, sdio, sdmmc};
use crate::timebase::now_us;
use lichen_kcore::backoff::Backoff;
use lichen_link_host::Wire;

/// The C6's firmware needs this long after EN rises before its slave answers CMD5 (#722).
pub const BOOT_WAIT_US: u64 = 700_000;
/// After a lost card: this long before it is enumerated again.
const RETRY_US: u64 = 700_000;
/// Consecutive failures double the pause up to `RETRY_US << BACKOFF_MAX` (11 s), so a dead or wedged C6 costs one short
/// try every few seconds.
const BACKOFF_MAX: u8 = 4;
/// 40 MHz: the highest clock from PLL_F160M, which the SD card's slot also runs from, so switching between the slots
/// never moves the controller's clock source.
const CFG: sdio::Config = sdio::Config { max_hz: 40_000_000, ..sdio::DEFAULT };
/// A packet buffer: the longest frame, whole DMA lines.
const PKT_LEN: usize = 1536;
const SCRATCH_LEN: usize = 64;
const _: () = assert!(PKT_LEN.is_multiple_of(64) && PKT_LEN >= lichen_link::MAX_FRAME);

#[repr(C, align(64))]
struct Aligned<const N: usize>([u8; N]);

static PKT: Global<Aligned<PKT_LEN>> = Global::new(Aligned([0; PKT_LEN]));
static SCRATCH: Global<Aligned<SCRATCH_LEN>> = Global::new(Aligned([0; SCRATCH_LEN]));

/// The pass-through packet buffer and the register scratch line, checked by the DMA map.
pub struct Bufs {
    pkt: KernelBuf,
    scratch: KernelBuf,
}

pub fn bufs() -> Option<Bufs> {
    // SAFETY: only the addresses of the statics are taken; the DMA map checks each lies in kernel RAM, line aligned.
    let (pa, sa) =
        unsafe { (PKT.get() as *mut Aligned<PKT_LEN> as u32, SCRATCH.get() as *mut Aligned<SCRATCH_LEN> as u32) };
    let m = crate::dma::map();
    let pkt = m.buf(pa, PKT_LEN as u32, sdmmc::DMA_ALIGN).ok()?;
    let scratch = m.buf(sa, SCRATCH_LEN as u32, sdmmc::DMA_ALIGN).ok()?;
    Some(Bufs { pkt, scratch })
}

/// The card on slot 1 between passes.
pub struct Card {
    /// Initialised (CMD5 ... clock ladder); false after any bus failure, so a reset C6 is enumerated again.
    pub ok: bool,
    probe: sdio::Probe,
    /// No card step before this time (us).
    retry_at: u64,
    /// Grows with every failed bus step or card init; only a link that came up resets it (`healthy`).
    backoff: Backoff,
    /// The last TOKEN_RDATA word as read (raw, all 32 bits; 0 before the first), for the bench's `ev=down` (#794).
    pub last_token: u32,
}

impl Card {
    /// Not initialised, first probe at `retry_at` (us).
    pub const fn new(retry_at: u64) -> Card {
        let backoff = Backoff::new(RETRY_US, BACKOFF_MAX);
        Card { ok: false, probe: sdio::Probe::new(), retry_at, backoff, last_token: 0 }
    }

    /// The link session came up over this card.
    pub fn healthy(&mut self) {
        self.backoff.healthy();
    }

    /// A bus step failed: the card state is gone (a C6 reset, or a dead bus), enumerate it again after the pause.
    fn lost(&mut self) {
        self.ok = false;
        self.probe = sdio::Probe::new();
        self.retry_at = now_us().saturating_add(self.backoff.failed());
    }

    /// One step of the card init, when due.
    fn bring_up(&mut self, h: &mut sdmmc::Host<sdmmc::Mmio>) {
        if now_us() < self.retry_at {
            return;
        }
        let step = self.probe.step(h, &CFG, &mut |w| {
            let _ = sdio::route_pins(w);
        });
        match step {
            sdio::Step::Wait(us) => self.retry_at = now_us().saturating_add(us as u64),
            sdio::Step::Ready(_) => self.ok = true,
            sdio::Step::Failed(_) => self.lost(),
        }
    }
}

/// The `Wire` over the SDMMC host. Borrowed for one pass.
pub struct Essl<'a> {
    pub h: &'a mut sdmmc::Host<sdmmc::Mmio>,
    pub card: &'a mut Card,
    pub bufs: &'a Bufs,
}

impl Essl<'_> {
    fn ok<T>(&mut self, r: Result<T, sdio::Error>) -> Result<T, ()> {
        r.map_err(|_| self.card.lost())
    }

    /// One 32-bit slave register by CMD53, without marking the card lost on a failure (bench diagnostics).
    #[cfg(feature = "c6-link-bench")]
    pub fn peek(&mut self, reg: u32) -> Option<u32> {
        sdio::essl::Link::read_reg(self.h, &self.bufs.scratch, reg).ok()
    }
}

impl Wire for Essl<'_> {
    type Err = ();

    fn io_ready(&mut self) -> Result<bool, ()> {
        if !self.card.ok {
            self.card.bring_up(self.h);
            return Ok(false);
        }
        let r = sdio::read_byte(self.h, 0, sdio::CCCR_FN_READY);
        self.ok(r).map(|v| v & 2 != 0)
    }

    fn read_conf(&mut self, pos: u32) -> Result<u8, ()> {
        let r = sdio::essl::Link::read_conf(self.h, pos);
        self.ok(r)
    }

    fn send_slave_intr(&mut self, mask: u8) -> Result<(), ()> {
        let r = sdio::essl::Link::send_slave_intr(self.h, mask);
        self.ok(r)
    }

    fn read_token(&mut self) -> Result<u32, ()> {
        let r = sdio::essl::Link::read_reg(self.h, &self.bufs.scratch, sdio::essl::TOKEN_RDATA);
        let word = self.ok(r)?;
        self.card.last_token = word;
        Ok(sdio::essl::token(word))
    }

    fn read_pkt_len(&mut self) -> Result<u32, ()> {
        let r = sdio::essl::Link::read_reg(self.h, &self.bufs.scratch, sdio::essl::PKT_LEN);
        self.ok(r).map(sdio::essl::pkt_len)
    }

    fn write_packet(&mut self, frame: &[u8]) -> Result<(), ()> {
        let r = sdio::essl::fill(self.h, &self.bufs.pkt, frame)
            .and_then(|()| sdio::essl::packet(self.h, true, &self.bufs.pkt, frame.len() as u32));
        self.ok(r)
    }

    fn read_packet(&mut self, out: &mut [u8]) -> Result<(), ()> {
        let r = sdio::essl::packet(self.h, false, &self.bufs.pkt, out.len() as u32)
            .and_then(|()| sdio::essl::drain(self.h, &self.bufs.pkt, out));
        self.ok(r)
    }
}
