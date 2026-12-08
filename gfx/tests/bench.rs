//! #689 graphics bench: the fills it times, the write-back each one costs, and the frame CRC.
use lichen_gfx::*;

struct Wb(Vec<(u32, u32)>);
impl WriteBack for &mut Wb {
    fn write_back(&mut self, off: u32, len: u32) -> bool {
        self.0.push((off, len));
        true
    }
}

const FRAME: u32 = WIDTH * HEIGHT * 2;

/// The write-back ranges one bench fill causes.
fn spans(kind: Fill, i: u32) -> (Vec<u16>, Vec<(u32, u32)>) {
    let mut px = vec![0u16; (WIDTH * HEIGHT) as usize];
    let mut wb = Wb(Vec::new());
    let mut g = FrameMut::new(Frame::new(&mut px, WIDTH as usize).unwrap(), &mut wb);
    bench_fill(&mut g, kind, i);
    assert!(g.commit());
    (px, wb.0)
}

#[test]
fn crc32_is_the_zlib_one() {
    let mut c = Crc32::new();
    c.bytes(b"123456789");
    assert_eq!(c.finish(), 0xCBF4_3926);
    assert_eq!(Crc32::new().finish(), 0);
    // word_le is the bytes in memory order
    let (mut a, mut b) = (Crc32::new(), Crc32::new());
    a.word_le(0x1122_3344);
    b.bytes(&[0x44, 0x33, 0x22, 0x11]);
    assert_eq!(a.finish(), b.finish());
}

#[test]
fn bench_crc_is_pinned() {
    // over a frame that held something else first: the screen paints every pixel
    let mut px = vec![0x1234u16; (WIDTH * HEIGHT) as usize];
    render_screen(&mut Frame::new(&mut px, WIDTH as usize).unwrap(), &bench_status(0));
    assert_eq!(frame_crc(&px), BENCH_CRC, "got {:#010x}", frame_crc(&px));
    // the kernel reads it as little-endian words: the same CRC
    let mut c = Crc32::new();
    for w in px.chunks(2) {
        c.word_le(w[0] as u32 | (w[1] as u32) << 16);
    }
    assert_eq!(c.finish(), BENCH_CRC);
    // one pixel off changes it
    px[12345] ^= 1;
    assert_ne!(frame_crc(&px), BENCH_CRC);
}

#[test]
fn full_fill_writes_back_the_frame() {
    let (px, s) = spans(Fill::Full, 0);
    assert_eq!(s, vec![(0, FRAME)]);
    assert!(px.iter().all(|&p| p == 0xFFFF)); // bar 0, white
}

#[test]
fn vertical_band_is_whole_physical_rows() {
    // logical columns [80, 160) are physical rows [560, 640): 80 rows of 1440 B, 128 B aligned
    let (px, s) = spans(Fill::BandV, 1);
    assert_eq!(s, vec![(560 * 1440, 80 * 1440)]);
    let set = px.iter().filter(|&&p| p != 0).count();
    assert_eq!(set, (80 * HEIGHT) as usize);
}

#[test]
fn horizontal_band_writes_back_the_whole_frame() {
    // logical rows [80, 160) are physical columns [80, 160) of every physical row: 11 % of the pixels, but the
    // guard books whole rows, so the write-back covers the whole frame (the rotation's cost, #689)
    let (px, s) = spans(Fill::BandH, 1);
    assert_eq!(s, vec![(0, FRAME)]);
    assert_eq!(px.iter().filter(|&&p| p != 0).count(), (80 * WIDTH) as usize);
    for row in 0..HEIGHT as usize {
        assert_ne!(px[row * 720 + 80], 0);
        assert_eq!(px[row * 720 + 79], 0);
        assert_eq!(px[row * 720 + 160], 0);
    }
}

#[test]
fn bands_walk_and_stay_inside() {
    for i in 0..40 {
        for k in [Fill::BandH, Fill::BandV] {
            let r = fill_rect(k, i);
            let br = r.bottom_right().unwrap();
            assert!(br.x < WIDTH as i32 && br.y < HEIGHT as i32, "{k:?} {i}");
        }
    }
    assert_ne!(fill_rect(Fill::BandV, 0), fill_rect(Fill::BandV, 1));
}
