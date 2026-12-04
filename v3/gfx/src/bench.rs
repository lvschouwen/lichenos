//! The graphics bench's pure parts (#689): the fills it times and the CRC that checks the frame the DMA reads. The
//! kernel's `gfx-bench` image (never prod) runs them on the live framebuffer; everything here is host-tested.
//!
//! The panel is mounted on its side (`to_phys`), so the two band fills differ only in their orientation and show
//! what the rotation costs: a logical vertical band is a run of whole physical rows (contiguous memory, a short
//! write-back), a logical horizontal band is a short run in every physical row (strided memory, and a write-back of
//! the whole frame, since `FrameMut` books whole rows).
use crate::frame::{HEIGHT, WIDTH};
use crate::patterns::BARS;
use crate::status::{Boot, Status};
use embedded_graphics::{pixelcolor::Rgb565, prelude::*, primitives::Rectangle};

/// The bands' width in pixels (a v2 LVGL strip was 720 x 80).
pub const BAND_PX: u32 = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    /// The whole frame, one colour.
    Full,
    /// A logical horizontal band, `BAND_PX` rows tall, full width: physical columns, every physical row.
    BandH,
    /// A logical vertical band, `BAND_PX` columns wide, full height: whole physical rows.
    BandV,
}

/// The rectangle fill `kind` covers in frame `i` (the bands walk across the panel so successive frames touch new
/// memory), in logical coordinates.
pub fn fill_rect(kind: Fill, i: u32) -> Rectangle {
    let at = (i * BAND_PX) % (WIDTH - BAND_PX + 1);
    match kind {
        Fill::Full => Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT)),
        Fill::BandH => Rectangle::new(Point::new(0, at as i32), Size::new(WIDTH, BAND_PX)),
        Fill::BandV => Rectangle::new(Point::new(at as i32, 0), Size::new(BAND_PX, HEIGHT)),
    }
}

/// Fill frame `i` of `kind` with colour bar `i % 8`.
pub fn bench_fill<D: DrawTarget<Color = Rgb565>>(d: &mut D, kind: Fill, i: u32) {
    let _ = d.fill_solid(&fill_rect(kind, i), BARS[i as usize % BARS.len()]);
}

/// CRC-32 (IEEE 802.3, reflected, the zlib one), four bits at a time: a 64-byte table, small for the kernel image.
#[derive(Clone, Copy, Debug)]
pub struct Crc32(u32);

const NIBBLE: [u32; 16] = {
    let mut t = [0u32; 16];
    let mut i = 0;
    while i < 16 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 4 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

impl Crc32 {
    pub const fn new() -> Crc32 {
        Crc32(0xFFFF_FFFF)
    }
    pub fn byte(&mut self, b: u8) {
        let mut c = self.0 ^ b as u32;
        c = NIBBLE[(c & 0xF) as usize] ^ (c >> 4);
        c = NIBBLE[(c & 0xF) as usize] ^ (c >> 4);
        self.0 = c;
    }
    pub fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.byte(x);
        }
    }
    /// A word as memory holds it (little-endian): what a read of the framebuffer one u32 at a time sees.
    pub fn word_le(&mut self, w: u32) {
        self.bytes(&w.to_le_bytes());
    }
    pub const fn finish(self) -> u32 {
        !self.0
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Crc32::new()
    }
}

/// The CRC of a frame's pixels in memory order (each RGB565 pixel little-endian).
pub fn frame_crc(px: &[u16]) -> u32 {
    let mut c = Crc32::new();
    for p in px {
        c.bytes(&p.to_le_bytes());
    }
    c.finish()
}

/// The status screen the bench draws in frame `i`: fixed text (no build id, no live values), the uptime moving with
/// `i` so successive cells hold new text. Frame 0 is the CRC frame.
pub fn bench_status(i: u32) -> Status<'static> {
    Status {
        build: "gfx-bench",
        boot: Boot::LoadRam,
        cpu_mhz: Some(360),
        psram_bytes: Some(32 << 20),
        app_mem: Some((9, 9 << 16)),
        apps: Some((9, 9)),
        fps_x100: Some(6245),
        frames: Some(i * 62),
        crash: None,
        uptime_ms: 3_600_000 + i as u64 * 1_001,
    }
}

/// `frame_crc` of `render_screen(&bench_status(0))` over one 720x720 frame (stride 720; the screen paints every
/// pixel), pinned by a host test. The kernel bench draws it through `FrameMut`, reads the frame back through the
/// uncached alias (what the DMA sees) and compares with this (#689 audit L2).
pub const BENCH_CRC: u32 = 0x0E1F_B129;
