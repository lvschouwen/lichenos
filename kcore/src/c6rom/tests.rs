extern crate std;
use super::*;
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::vec;
use std::vec::Vec;

/// Test-only MD5 (RFC 1321), for the fake ROM's SPI_FLASH_MD5; checked against the RFC's vectors below. kcore has no
/// hash crate, and the protocol code itself never hashes.
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 4 * 4] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    let mut h = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for c in msg.as_chunks::<64>().0 {
        let w = |g: usize| u32::from_le_bytes([c[4 * g], c[4 * g + 1], c[4 * g + 2], c[4 * g + 3]]);
        let [mut a, mut b, mut cc, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & cc) | (!b & d), i),
                1 => ((d & b) | (!d & cc), (5 * i + 1) % 16),
                2 => (b ^ cc ^ d, (3 * i + 5) % 16),
                _ => (cc ^ (b | !d), (7 * i) % 16),
            };
            let t = a.wrapping_add(f).wrapping_add(k[i]).wrapping_add(w(g));
            (a, d, cc) = (d, cc, b);
            b = b.wrapping_add(t.rotate_left(S[(i / 16) * 4 + i % 4]));
        }
        for (x, v) in h.iter_mut().zip([a, b, cc, d]) {
            *x = x.wrapping_add(v);
        }
    }
    let mut out = [0u8; 16];
    for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *o = x.to_le_bytes();
    }
    out
}

fn hex(b: &[u8]) -> Vec<u8> {
    b.iter().flat_map(|x| std::format!("{x:02x}").into_bytes()).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn the_test_md5_and_the_erased_block_constant() {
    assert_eq!(hex(&md5(b"")), b"d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex(&md5(b"abc")), b"900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5(&vec![0xFF; MD5_BLOCK as usize]), ERASED_BLOCK_MD5);
}

// ---- encoding: fixtures are literal bytes from struct.pack of esptool 5.7.0's layouts (not from this encoder) ----

fn enc(c: Cmd) -> Vec<u8> {
    let mut raw = [0u8; RAW_MAX];
    let n = c.encode(&mut raw).unwrap();
    raw[..n].to_vec()
}

#[test]
fn every_command_matches_the_recorded_bytes() {
    let cases: [(Cmd, &str); 11] = [
        (Cmd::Sync, "0008240000000000070712205555555555555555555555555555555555555555555555555555555555555555"),
        (Cmd::ReadReg(Reg::ChipMagic), "000a04000000000000100040"),
        (Cmd::GetSecurityInfo, "0014000000000000"),
        (Cmd::ChangeBaudrate(921_600), "000f08000000000000100e0000000000"),
        (Cmd::SpiAttach, "000d0800000000000000000000000000"),
        (Cmd::SpiSetParams, "000b1800000000000000000000008000000001000010000000010000ffff0000"),
        (Cmd::FlashBegin { offset: 0x10000, size: 5000 }, "00021400000000008813000005000000000400000000010000000000"),
        (Cmd::FlashEnd, "000404000000000001000000"),
        (Cmd::SpiFlashMd5 { addr: 0x10000, size: 5000 }, "001310000000000000000100881300000000000000000000"),
        (Cmd::ReadFlashSlow { addr: 0x8000, len: 64 }, "000e0800000000000080000040000000"),
        (Cmd::FlashData { seq: 3, data: &[] }, ""), // placeholder, checked below
    ];
    for (c, want) in &cases[..10] {
        assert_eq!(enc(*c), unhex(want), "{c:?}");
    }
    // FLASH_DATA: 16-byte header (1024, seq, 0, 0), the block padded with 0xFF, checksum 0xEF ^ data
    let block: Vec<u8> = (0..=255u8).chain(0..=255u8).collect();
    let d = enc(Cmd::FlashData { seq: 3, data: &block });
    assert_eq!(d.len(), 1048);
    assert_eq!(d[..24], unhex("00031004ef00000000040000030000000000000000000000")[..]);
    assert_eq!(&d[24..536], &block[..]);
    assert!(d[536..].iter().all(|&b| b == 0xFF));
    let one = enc(Cmd::FlashData { seq: 0, data: &[1] });
    assert_eq!(one[4], 0x11); // 0xEF ^ 0x01 ^ (1023 x 0xFF)
}

#[test]
fn arguments_outside_the_allowlist_are_not_encodable() {
    let mut raw = [0u8; RAW_MAX];
    let bad = [
        Cmd::FlashBegin { offset: 0x10800, size: 16 },
        Cmd::FlashBegin { offset: FLASH_SIZE - SECTOR, size: SECTOR + 1 },
        Cmd::FlashBegin { offset: 0, size: 0 },
        Cmd::FlashData { seq: 0, data: &[] },
        Cmd::FlashData { seq: 0, data: &[0; BLOCK + 1] },
        Cmd::SpiFlashMd5 { addr: FLASH_SIZE, size: 1 },
        Cmd::SpiFlashMd5 { addr: 0xFFFF_FFFF, size: 2 },
        Cmd::ReadFlashSlow { addr: 0, len: 65 },
        Cmd::ReadFlashSlow { addr: FLASH_SIZE - 32, len: 64 },
        Cmd::ChangeBaudrate(0),
    ];
    for c in bad {
        assert_eq!(c.encode(&mut raw), Err(RomError::BadArg), "{c:?}");
    }
}

/// The allowlist: exactly these ops are encodable, and no register write (0x09) or RAM upload (0x05..0x07) exists.
#[test]
fn the_encoder_command_set_is_exactly_the_allowlist() {
    let want: BTreeSet<u8> = [0x02, 0x03, 0x04, 0x08, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F, 0x13, 0x14].into();
    let known: BTreeSet<u8> = (0..=255u8).filter(|&b| Op::from_u8(b).is_some()).collect();
    assert_eq!(known, want);
    // Wildcard-free matches: a new `Op` or `Cmd` variant does not compile until it is listed here, so the
    // allowlist cannot grow without this test (and its review) changing.
    let op_byte = |o: Op| match o {
        Op::FlashBegin => 0x02,
        Op::FlashData => 0x03,
        Op::FlashEnd => 0x04,
        Op::Sync => 0x08,
        Op::ReadReg => 0x0A,
        Op::SpiSetParams => 0x0B,
        Op::SpiAttach => 0x0D,
        Op::ReadFlashSlow => 0x0E,
        Op::ChangeBaudrate => 0x0F,
        Op::SpiFlashMd5 => 0x13,
        Op::GetSecurityInfo => 0x14,
    };
    let sample = |c: Cmd| -> Cmd {
        match c {
            Cmd::Sync => Cmd::Sync,
            Cmd::ReadReg(r) => Cmd::ReadReg(r),
            Cmd::GetSecurityInfo => Cmd::GetSecurityInfo,
            Cmd::ChangeBaudrate(_) => Cmd::ChangeBaudrate(115_200),
            Cmd::SpiAttach => Cmd::SpiAttach,
            Cmd::SpiSetParams => Cmd::SpiSetParams,
            Cmd::FlashBegin { .. } => Cmd::FlashBegin { offset: 0, size: 1 },
            Cmd::FlashData { .. } => Cmd::FlashData { seq: 0, data: &[0] },
            Cmd::FlashEnd => Cmd::FlashEnd,
            Cmd::SpiFlashMd5 { .. } => Cmd::SpiFlashMd5 { addr: 0, size: 1 },
            Cmd::ReadFlashSlow { .. } => Cmd::ReadFlashSlow { addr: 0, len: 1 },
        }
    };
    assert_eq!(Op::ALL.iter().map(|&o| op_byte(o)).collect::<BTreeSet<u8>>(), want);
    for o in Op::ALL {
        assert_eq!(o as u8, op_byte(o));
    }
    let all = [
        Cmd::Sync,
        Cmd::ReadReg(Reg::ChipMagic),
        Cmd::GetSecurityInfo,
        Cmd::ChangeBaudrate(0),
        Cmd::SpiAttach,
        Cmd::SpiSetParams,
        Cmd::FlashBegin { offset: 0, size: 0 },
        Cmd::FlashData { seq: 0, data: &[] },
        Cmd::FlashEnd,
        Cmd::SpiFlashMd5 { addr: 0, size: 0 },
        Cmd::ReadFlashSlow { addr: 0, len: 0 },
    ];
    let encoded: BTreeSet<u8> = all.iter().map(|&c| enc(sample(c))[1]).collect();
    assert_eq!(encoded, want);
    assert_eq!(all.iter().map(|c| c.op() as u8).collect::<BTreeSet<u8>>(), want);
    for forbidden in [0x05, 0x06, 0x07, 0x09, 0xD0, 0xD1, 0xD2, 0xD3] {
        assert!(!want.contains(&forbidden));
    }
    // READ_REG reaches only the chip-detect word and the three eFuse words with the security bits
    let regs: Vec<u32> = Reg::ALL.iter().map(|r| r.addr()).collect();
    assert_eq!(regs, [0x4000_1000, 0x600B_0830, 0x600B_0834, 0x600B_0838]);
}

#[test]
fn timeouts_follow_bytes_baud_and_the_rom_allowances() {
    assert_eq!(wire_us(11_520, 115_200), 1_000_000);
    assert_eq!(per_mb_us(ERASE_US_PER_MB, 1000), DEFAULT_TIMEOUT_US);
    assert_eq!(per_mb_us(ERASE_US_PER_MB, 2_000_000), 80_000_000);
    assert_eq!(per_mb_us(MD5_US_PER_MB, 1_000_000), 8_000_000);
    // SYNC: 100 ms plus 2 x (44 + 12) + 4 bytes on the wire at 115200
    assert_eq!(timeout_us(Op::Sync, 44, 0, 115_200), 100_000 + wire_us(116, 115_200));
    // a FLASH_DATA block at 115200 needs ~0.2 s of wire on top of the 3 s
    assert!(timeout_us(Op::FlashData, 1048, 0, 115_200) > 3_180_000);
    assert!(timeout_us(Op::FlashBegin, 28, 2 * 1024 * 1024, 921_600) > 83_000_000);
}

// ---- SLIP ----

fn decode_all(d: &mut SlipDecoder, bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for &b in bytes {
        if let Some(n) = d.push(b) {
            out.push(d.frame()[..n].to_vec());
        }
    }
    out
}

#[test]
fn slip_escapes_and_round_trips() {
    let raw = [0x01, SLIP_END, 0x02, SLIP_ESC, SLIP_ESC_END, SLIP_END];
    let mut out = [0u8; 32];
    let n = slip_encode(&raw, &mut out).unwrap();
    assert_eq!(&out[..n], &[0xC0, 0x01, 0xDB, 0xDC, 0x02, 0xDB, 0xDD, 0xDC, 0xDB, 0xDC, 0xC0]);
    let mut d = SlipDecoder::new();
    // boot text before the frame and an empty frame are ignored
    let mut stream = b"ESP-ROM:esp32c6\r\n".to_vec();
    stream.extend_from_slice(&[0xC0, 0xC0]);
    stream.extend_from_slice(&out[1..n]);
    assert_eq!(decode_all(&mut d, &stream), [raw.to_vec()]);
    assert_eq!(slip_encode(&raw, &mut [0u8; 10]), None);
}

#[test]
fn bad_escapes_and_overlong_frames_are_dropped() {
    let mut d = SlipDecoder::new();
    assert!(decode_all(&mut d, &[0xC0, 0x01, 0xDB, 0x02, 0x03, 0xC0]).is_empty());
    let mut long = vec![0xC0];
    long.extend(std::iter::repeat_n(0x11, RX_MAX + 1));
    long.push(0xC0);
    assert!(decode_all(&mut d, &long).is_empty());
    // the decoder recovers on the next frame
    assert_eq!(decode_all(&mut d, &[0xC0, 0x07, 0xC0]), [vec![0x07]]);
}

#[test]
fn status_is_read_after_the_expected_data() {
    assert_eq!(check_status(Op::SpiAttach, &[0, 0, 0, 0], 0), Ok(&[][..]));
    assert_eq!(
        check_status(Op::FlashBegin, &[1, 0x06, 0, 0], 0),
        Err(RomError::Status { op: Op::FlashBegin, reason: 6 })
    );
    let mut md5 = vec![b'a'; 32];
    md5.extend_from_slice(&[0, 0, 0, 0]);
    assert_eq!(check_status(Op::SpiFlashMd5, &md5, 32).map(<[u8]>::len), Ok(32));
    // a short reply: a failed status at its start is still the error, otherwise it is short
    assert_eq!(check_status(Op::SpiFlashMd5, &[1, 0x07], 32), Err(RomError::Status { op: Op::SpiFlashMd5, reason: 7 }));
    assert_eq!(check_status(Op::SpiFlashMd5, &[0, 0, 0, 0], 32), Err(RomError::Short(Op::SpiFlashMd5)));
    assert_eq!(check_status(Op::SpiFlashMd5, &[], 32), Err(RomError::Short(Op::SpiFlashMd5)));
    assert_eq!(parse_md5_hex(b"ecb99e6ffea7be1e5419350f725da86b"), Some(ERASED_BLOCK_MD5));
    assert_eq!(parse_md5_hex(b"ECB99E6FFEA7BE1E5419350F725DA86B"), Some(ERASED_BLOCK_MD5));
    assert_eq!(parse_md5_hex(b"zcb99e6ffea7be1e5419350f725da86b"), None);
    assert_eq!(parse_md5_hex(b"ecb9"), None);
}

// ---- a scripted fake ROM ----

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    #[default]
    None,
    /// Never answer.
    Stall,
    /// Answer with a failed status, reason 0x06.
    BadStatus,
    /// Answer with only the status (no data).
    Short,
    /// Answer "invalid message" under another op.
    Reject,
    /// Answer with 120 frames for another op first.
    Flood,
    /// Answer normally, but only when the next request arrives (a reply that comes after its timeout).
    Late,
}

struct Fake {
    flash: Vec<u8>,
    rx: Vec<u8>,
    in_frame: bool,
    esc: bool,
    out: Vec<u8>,
    chip_id: u32,
    flags: u32,
    crypt: u8,
    /// (op, n-th request with that op, fault)
    faults: Vec<(u8, usize, Fault)>,
    counts: [usize; 256],
    ops: Vec<u8>,
    begun: Option<(u32, u32)>,
    /// A held reply (Fault::Late), sent when the next request comes in.
    late: Vec<u8>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            flash: vec![0xFF; FLASH_SIZE as usize],
            rx: Vec::new(),
            in_frame: false,
            esc: false,
            out: Vec::new(),
            chip_id: CHIP_ID_C6,
            flags: 0,
            crypt: 0,
            faults: Vec::new(),
            counts: [0; 256],
            ops: Vec::new(),
            begun: None,
            late: Vec::new(),
        }
    }

    /// Its own SLIP decoder, independent of the one under test.
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match (self.in_frame, self.esc, b) {
                (false, _, 0xC0) => (self.in_frame, self.rx) = (true, Vec::new()),
                (false, _, _) => {}
                (true, false, 0xC0) if self.rx.is_empty() => {}
                (true, false, 0xC0) => {
                    self.in_frame = false;
                    let f = std::mem::take(&mut self.rx);
                    self.request(&f);
                }
                (true, false, 0xDB) => self.esc = true,
                (true, false, _) => self.rx.push(b),
                (true, true, _) => {
                    self.esc = false;
                    self.rx.push(if b == 0xDC {
                        0xC0
                    } else {
                        assert_eq!(b, 0xDD);
                        0xDB
                    });
                }
            }
        }
    }

    fn send(&mut self, op: u8, value: u32, data: &[u8]) {
        let mut f = vec![1, op];
        f.extend_from_slice(&(data.len() as u16).to_le_bytes());
        f.extend_from_slice(&value.to_le_bytes());
        f.extend_from_slice(data);
        self.out.push(0xC0);
        for b in f {
            match b {
                0xC0 => self.out.extend_from_slice(&[0xDB, 0xDC]),
                0xDB => self.out.extend_from_slice(&[0xDB, 0xDD]),
                _ => self.out.push(b),
            }
        }
        self.out.push(0xC0);
    }

    fn word(p: &[u8], i: usize) -> u32 {
        u32::from_le_bytes(p[4 * i..4 * i + 4].try_into().unwrap())
    }

    fn request(&mut self, f: &[u8]) {
        assert!(f.len() >= 8 && f[0] == 0, "not a request: {f:02x?}");
        let (op, p) = (f[1], &f[8..]);
        assert_eq!(u16::from_le_bytes([f[2], f[3]]) as usize, p.len(), "length field");
        assert!(Op::from_u8(op).is_some(), "op {op:#x} outside the allowlist");
        self.ops.push(op);
        let held = std::mem::take(&mut self.late);
        self.out.extend_from_slice(&held);
        let nth = self.counts[op as usize];
        self.counts[op as usize] += 1;
        let fault = self.faults.iter().find(|x| x.0 == op && x.1 == nth).map_or(Fault::None, |x| x.2);
        match fault {
            Fault::None | Fault::Late => {}
            Fault::Stall => return,
            Fault::BadStatus => return self.send(op, 0, &[1, 0x06, 0, 0]),
            Fault::Short => return self.send(op, 0, &[0, 0, 0, 0]),
            Fault::Reject => return self.send(0x77, 0, &[1, 0x05, 0, 0]),
            Fault::Flood => {
                for _ in 0..120 {
                    self.send(0x08, 0, &[0, 0, 0, 0]);
                }
                return;
            }
        }
        let mark = self.out.len();
        self.answer(op, f);
        if fault == Fault::Late {
            self.late = self.out.split_off(mark);
        }
    }

    fn answer(&mut self, op: u8, f: &[u8]) {
        let p = &f[8..];
        let ok = [0u8, 0, 0, 0];
        match Op::from_u8(op).unwrap() {
            Op::Sync => {
                let mut want = vec![0x07, 0x07, 0x12, 0x20];
                want.extend_from_slice(&[0x55; 32]);
                assert_eq!(p, &want[..]);
                // the ROM answers a SYNC eight times
                for _ in 0..8 {
                    self.send(op, 0x1234_5678, &ok);
                }
            }
            // secure download mode refuses register reads (review-719 L2)
            Op::ReadReg if self.flags & FLAG_SECURE_DOWNLOAD != 0 => self.send(op, 0, &[1, 0x06, 0, 0]),
            Op::ReadReg => {
                assert!(Reg::ALL.iter().any(|r| r.addr() == Self::word(p, 0)));
                self.send(op, 0xC0DB_C0DB, &ok); // a value that needs escaping
            }
            Op::GetSecurityInfo => {
                let mut d = self.flags.to_le_bytes().to_vec();
                d.push(self.crypt);
                d.extend_from_slice(&[0; 7]);
                d.extend_from_slice(&self.chip_id.to_le_bytes());
                d.extend_from_slice(&3u32.to_le_bytes());
                d.extend_from_slice(&ok);
                self.send(op, 0, &d);
            }
            Op::FlashBegin => {
                let (size, blocks, bs, off) = (Self::word(p, 0), Self::word(p, 1), Self::word(p, 2), Self::word(p, 3));
                assert_eq!((bs, blocks, Self::word(p, 4)), (1024, size.div_ceil(1024), 0));
                let end = (off + size).div_ceil(SECTOR) * SECTOR;
                self.flash[off as usize..end as usize].fill(0xFF);
                self.begun = Some((off, size));
                self.send(op, 0, &ok);
            }
            Op::FlashData => {
                let (len, seq) = (Self::word(p, 0) as usize, Self::word(p, 1));
                assert_eq!(len, 1024);
                let data = &p[16..16 + len];
                assert_eq!(u32::from(checksum(data)), u32::from_le_bytes(f[4..8].try_into().unwrap()), "checksum");
                let (off, size) = self.begun.unwrap();
                let at = (off + seq * 1024) as usize;
                let n = len.min((off + size) as usize - at);
                self.flash[at..at + n].copy_from_slice(&data[..n]);
                self.send(op, 0, &ok);
            }
            Op::SpiFlashMd5 => {
                let (a, s) = (Self::word(p, 0) as usize, Self::word(p, 1) as usize);
                let mut d = hex(&md5(&self.flash[a..a + s]));
                d.extend_from_slice(&ok);
                self.send(op, 0, &d);
            }
            Op::ReadFlashSlow => {
                let (a, n) = (Self::word(p, 0) as usize, Self::word(p, 1) as usize);
                let mut d = self.flash[a..a + n].to_vec();
                d.resize(64, 0); // the ROM always sends a 64-byte buffer
                d.extend_from_slice(&ok);
                self.send(op, 0, &d);
            }
            Op::ChangeBaudrate | Op::SpiAttach | Op::SpiSetParams | Op::FlashEnd => self.send(op, 0, &ok),
        }
    }
}

/// Run the session against the fake until the job ends: 1 ms per round, replies fed in 7-byte pieces.
fn drive(s: &mut Session, rom: &mut Fake, now: &mut u64, io: &mut dyn Io) -> Poll {
    for _ in 0..3_000_000 {
        let p = s.poll(*now, io);
        if matches!(p, Poll::Done(_) | Poll::Failed(_) | Poll::Idle) {
            return p;
        }
        let mut buf = [0u8; 61];
        loop {
            let n = s.next_tx(&mut buf);
            if n == 0 {
                break;
            }
            rom.feed(&buf[..n]);
        }
        let out = std::mem::take(&mut rom.out);
        for piece in out.chunks(7) {
            s.feed_rx(piece);
        }
        *now += 1000;
    }
    panic!("the job never ended");
}

fn run_io(s: &mut Session, rom: &mut Fake, job: Job, io: &mut dyn Io) -> Poll {
    let mut now = 0;
    s.start(job).unwrap();
    drive(s, rom, &mut now, io)
}

fn run(s: &mut Session, rom: &mut Fake, job: Job) -> Poll {
    run_io(s, rom, job, &mut NoIo)
}

/// A write job for `data` at `offset`: the part streamed through `PartCheck`, as the kernel must before any erase.
fn wv(offset: u32, data: &[u8], md5: [u8; 16]) -> Job {
    let mut c = PartCheck::new(Part { offset, len: data.len() as u32, crc32: crc32(0, data), md5 });
    for chunk in data.chunks(700) {
        c.update(chunk);
    }
    Job::Write(c.finish().unwrap())
}

fn check(offset: u32, data: &[u8]) -> Result<Verified, RomError> {
    let mut c = PartCheck::new(Part { offset, len: data.len() as u32, crc32: crc32(0, data), md5: [0; 16] });
    c.update(data);
    c.finish()
}

fn info(s: &mut Session, rom: &mut Fake) -> Poll {
    run(s, rom, Job::Info)
}

#[test]
fn info_identifies_an_unsecured_c6() {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    let Poll::Done(Outcome::Info(i)) = info(&mut s, &mut rom) else { panic!() };
    assert_eq!((i.chip_id, i.magic, i.api_version), (13, 0xC0DB_C0DB, 3));
    assert!(s.verified());
    // security info before the register read (review-719 L2)
    assert_eq!(rom.ops, [0x08, 0x14, 0x0A]);
}

/// #734: a session restarted in place (mid-job, after a CHANGE_BAUDRATE) is a fresh one: not verified, at its new
/// rate, nothing in flight, and the next `Info` sends exactly what a new session's does.
#[test]
fn a_restarted_session_is_a_new_one() {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    assert!(matches!(run(&mut s, &mut rom, Job::ChangeBaud(921_600)), Poll::Done(Outcome::Baud(921_600))));
    s.start(Job::Md5 { addr: 0, len: 0x1000 }).unwrap();
    assert!(matches!(s.poll(0, &mut NoIo), Poll::Progress { .. }));
    let mut buf = [0u8; 8];
    assert!(s.next_tx(&mut buf) > 0, "a request half sent");
    s.feed_rx(&[0xC0, 0x01]); // and half a reply
    s.restart(115_200);
    assert!(!s.verified() && s.waiting().is_none());
    assert_eq!((s.baud(), s.next_tx(&mut buf)), (115_200, 0));
    assert_eq!(s.start(Job::Md5 { addr: 0, len: 16 }), Err(RomError::NotVerified));
    let (mut fresh_rom, mut again) = (Fake::new(), Fake::new());
    assert_eq!(info(&mut Session::new(115_200), &mut fresh_rom), info(&mut s, &mut again));
    assert_eq!(fresh_rom.ops, again.ops);
}

#[test]
fn a_secured_or_foreign_chip_is_refused() {
    let cases: [(u32, u32, u8, RomError); 5] = [
        (12, 0, 0, RomError::WrongChip(12)),
        (13, FLAG_SECURE_BOOT, 0, RomError::SecureBoot),
        (13, 0, 0b001, RomError::FlashEncryption),
        (13, 0, 0b111, RomError::FlashEncryption),
        (13, FLAG_SECURE_DOWNLOAD, 0, RomError::SecureDownload),
    ];
    for (id, flags, crypt, want) in cases {
        let mut rom = Fake::new();
        (rom.chip_id, rom.flags, rom.crypt) = (id, flags, crypt);
        let mut s = Session::new(115_200);
        assert_eq!(info(&mut s, &mut rom), Poll::Failed(want));
        assert!(!s.verified());
        assert_eq!(s.start(Job::Md5 { addr: 0, len: 16 }).unwrap_err(), RomError::NotVerified);
    }
    // an even crypt count is flash encryption off
    let mut rom = Fake::new();
    rom.crypt = 0b011;
    assert!(matches!(info(&mut Session::new(115_200), &mut rom), Poll::Done(_)));
}

#[test]
fn flash_jobs_need_info_first_and_a_valid_range() {
    let mut s = Session::new(115_200);
    assert_eq!(s.start(Job::Md5 { addr: 0, len: 16 }), Err(RomError::NotVerified));
    assert_eq!(s.start(Job::FlashEnd), Err(RomError::NotVerified));
    let mut rom = Fake::new();
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    assert_eq!(s.start(Job::Md5 { addr: FLASH_SIZE - 1, len: 2 }), Err(RomError::BadArg));
    // an unaligned or odd-length part never becomes a Verified, so it cannot reach Job::Write
    assert_eq!(check(0x800, &[0; 16]), Err(RomError::BadArg));
    assert_eq!(s.start(Job::ChangeBaud(0)), Err(RomError::BadArg));
    // the ROM path writes whole words: a length that is not a multiple of 4 is refused
    assert_eq!(check(0, &[0; 6]), Err(RomError::BadArg));
    assert_eq!(check(FLASH_SIZE - SECTOR, &[0; SECTOR as usize + 4]), Err(RomError::BadArg));
    s.start(Job::Md5 { addr: 0, len: 16 }).unwrap();
    assert_eq!(s.start(Job::Info), Err(RomError::Busy));
}

#[test]
fn md5_and_baud_change() {
    let mut rom = Fake::new();
    rom.flash[0x2000..0x2010].copy_from_slice(b"0123456789abcdef");
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let want = md5(&rom.flash[0x2000..0x3000]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0x2000, len: 0x1000 }), Poll::Done(Outcome::Md5(want)));
    // the first flash job attaches and sets the 8 MB parameters, once
    assert_eq!(rom.ops[3..], [0x0D, 0x0B, 0x13]);
    run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 1 });
    assert_eq!(rom.ops[6..], [0x13]);
    assert_eq!(run(&mut s, &mut rom, Job::ChangeBaud(921_600)), Poll::Done(Outcome::Baud(921_600)));
    assert_eq!(s.baud(), 921_600);
}

#[test]
fn write_then_md5_check_end_to_end() {
    let mut rom = Fake::new();
    rom.flash[0x10000..0x12000].fill(0x00); // old contents, erased by FLASH_BEGIN
    let part: Vec<u8> = (0..5000u32).map(|i| [0xC0, 0xDB, i as u8, 0x55][i as usize % 4]).collect();
    let want = md5(&part);
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let mut io = Image::with_part(part.clone());
    let r = run_io(&mut s, &mut rom, wv(0x10000, &part, want), &mut io);
    assert_eq!(r, Poll::Done(Outcome::Written));
    assert_eq!(&rom.flash[0x10000..0x10000 + 5000], &part[..]);
    assert!(rom.flash[0x10000 + 5000..0x12000].iter().all(|&b| b == 0xFF));
    // attach, params, begin, five 1 KB blocks, the MD5 of the range; no FLASH_END inside a write
    assert_eq!(rom.ops[3..], [0x0D, 0x0B, 0x02, 0x03, 0x03, 0x03, 0x03, 0x03, 0x13]);
    assert_eq!(run(&mut s, &mut rom, Job::FlashEnd), Poll::Done(Outcome::Ended));
    // the ROM has left the loader: nothing more until a new Info
    assert_eq!(s.start(Job::Md5 { addr: 0, len: 4 }), Err(RomError::NotVerified));
    assert_eq!(*rom.ops.last().unwrap(), 0x04);
}

#[test]
fn a_write_whose_rom_md5_differs_fails() {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let r = run_io(&mut s, &mut rom, wv(0x20000, &[7; 100], [0; 16]), &mut Image::with_part(vec![7; 100]));
    assert_eq!(r, Poll::Failed(RomError::Md5Mismatch));
    let r = run(&mut s, &mut rom, wv(0x20000, &[7; 100], [0; 16]));
    assert_eq!(r, Poll::Failed(RomError::Source));
}

#[derive(Default)]
struct Image {
    bytes: Vec<(u32, Vec<u8>)>,
    erased: Vec<(u32, u32)>,
    fail_at: Option<u32>,
    part: Vec<u8>,
}

impl Image {
    fn with_part(part: Vec<u8>) -> Image {
        Image { part, ..Image::default() }
    }
}

impl Io for Image {
    fn part(&mut self, offset: u32, buf: &mut [u8]) -> bool {
        let Some(src) = self.part.get(offset as usize..offset as usize + buf.len()) else { return false };
        buf.copy_from_slice(src);
        true
    }
    fn data(&mut self, addr: u32, bytes: &[u8]) -> bool {
        self.bytes.push((addr, bytes.to_vec()));
        self.fail_at != Some(addr)
    }
    fn erased(&mut self, addr: u32, len: u32) -> bool {
        self.erased.push((addr, len));
        true
    }
}

#[test]
fn read_skips_erased_blocks_and_reads_the_rest() {
    let mut rom = Fake::new();
    for (i, b) in rom.flash[0xF000..0x10000].iter_mut().enumerate() {
        *b = i as u8;
    }
    rom.flash[0x2_0000] = 0x42; // block 0x20000 is not erased; block 0x10000 is
    rom.flash[0x3_0000..0x3_0040].fill(0xC0);
    let (addr, len) = (0xF000u32, 0x2_1040u32);
    let mut s = Session::new(921_600);
    info(&mut s, &mut rom);
    let mut img = Image::default();
    let r = run_io(&mut s, &mut rom, Job::Read { addr, len }, &mut img);
    assert_eq!(r, Poll::Done(Outcome::Read { erased_blocks: 1 }));
    assert_eq!(img.erased, [(0x1_0000, 0x1_0000)]);
    let mut got = vec![0xFF; len as usize];
    for (a, d) in &img.bytes {
        got[(a - addr) as usize..(a - addr) as usize + d.len()].copy_from_slice(d);
    }
    assert_eq!(&got[..], &rom.flash[addr as usize..(addr + len) as usize]);
    // the partial head is read without an MD5, both whole blocks are MD5'd first, the tail is one 64-byte read
    let md5s = rom.ops.iter().filter(|&&o| o == 0x13).count();
    let reads = rom.ops.iter().filter(|&&o| o == 0x0E).count();
    assert_eq!((md5s, reads), (2, 0x1000 / 64 + 0x1_0000 / 64 + 1));
    let mut img = Image { fail_at: Some(0xF040), ..Image::default() };
    assert_eq!(run_io(&mut s, &mut rom, Job::Read { addr, len }, &mut img), Poll::Failed(RomError::Sink));
}

/// #734: the C6 manager's selector jobs: a 64-byte read at each record sector (one READ_FLASH_SLOW, the bytes at the
/// sector's address) and a 20-byte record written over the sector not in use, the rest of that sector erased.
#[test]
fn a_selector_record_is_read_and_written_at_its_sector() {
    let mut rom = Fake::new();
    let rec: Vec<u8> = (0..20u8).collect();
    rom.flash[0x8000..0x8014].copy_from_slice(&rec);
    rom.flash[0x9000..0xA000].fill(0x00); // an old record and junk, erased by FLASH_BEGIN
    let mut s = Session::new(921_600);
    info(&mut s, &mut rom);
    for at in [0x8000u32, 0x9000] {
        let mut img = Image::default();
        assert_eq!(
            run_io(&mut s, &mut rom, Job::Read { addr: at, len: 64 }, &mut img),
            Poll::Done(Outcome::Read { erased_blocks: 0 })
        );
        assert_eq!(img.bytes.len(), 1, "one READ_FLASH_SLOW");
        assert_eq!(
            (img.bytes[0].0, img.bytes[0].1[..20].to_vec()),
            (at, rom.flash[at as usize..at as usize + 20].to_vec())
        );
    }
    let new: Vec<u8> = (100..120u8).collect();
    let r = run_io(&mut s, &mut rom, wv(0x9000, &new, md5(&new)), &mut Image::with_part(new.clone()));
    assert_eq!(r, Poll::Done(Outcome::Written));
    assert_eq!(&rom.flash[0x9000..0x9014], &new[..]);
    assert!(rom.flash[0x9014..0xA000].iter().all(|&b| b == 0xFF), "the rest of the sector erased");
    assert_eq!(&rom.flash[0x8000..0x8014], &rec[..], "the record in use untouched");
}

fn after_info(faults: Vec<(u8, usize, Fault)>) -> (Session, Fake) {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    rom.faults = faults;
    rom.counts = [0; 256];
    (s, rom)
}

#[test]
fn sync_is_retried_through_a_stall() {
    let mut rom = Fake::new();
    rom.faults = vec![(0x08, 0, Fault::Stall), (0x08, 1, Fault::Stall), (0x08, 2, Fault::Stall)];
    let mut s = Session::new(115_200);
    let mut now = 0;
    s.start(Job::Info).unwrap();
    assert!(matches!(drive(&mut s, &mut rom, &mut now, &mut NoIo), Poll::Done(_)));
    assert_eq!(rom.counts[0x08], 4);
    assert!(now >= 3 * SYNC_TIMEOUT_US);
    // a ROM that never answers: SYNC_TRIES attempts, then a timeout
    let mut rom = Fake::new();
    rom.faults = (0..20).map(|n| (0x08, n, Fault::Stall)).collect();
    assert_eq!(info(&mut s, &mut rom), Poll::Failed(RomError::Timeout(Op::Sync)));
    assert_eq!(rom.counts[0x08], SYNC_TRIES as usize);
}

#[test]
fn a_stalled_reply_times_out_after_its_allowance() {
    let mut rom = Fake::new();
    rom.faults = vec![(0x14, 0, Fault::Stall)];
    let mut s = Session::new(115_200);
    let mut now = 0;
    s.start(Job::Info).unwrap();
    assert_eq!(drive(&mut s, &mut rom, &mut now, &mut NoIo), Poll::Failed(RomError::Timeout(Op::GetSecurityInfo)));
    assert!((DEFAULT_TIMEOUT_US..DEFAULT_TIMEOUT_US + 50_000).contains(&now), "{now}");
    // a stalled erase waits for the per-MB erase allowance, not the default
    let (mut s, mut rom) = after_info(vec![(0x02, 0, Fault::Stall)]);
    let mut now = 0;
    s.start(wv(0, &vec![1; 0x10_0000], [0; 16])).unwrap();
    let mut io = Image::with_part(vec![1; 0x10_0000]);
    assert_eq!(drive(&mut s, &mut rom, &mut now, &mut io), Poll::Failed(RomError::Timeout(Op::FlashBegin)));
    assert!(now >= per_mb_us(ERASE_US_PER_MB, 0x10_0000), "{now}");
}

#[test]
fn bad_status_short_reply_reject_and_flood() {
    let (mut s, mut rom) = after_info(vec![(0x02, 0, Fault::BadStatus)]);
    let r = run_io(&mut s, &mut rom, wv(0, &[1; 12], [0; 16]), &mut Image::with_part(vec![1; 12]));
    assert_eq!(r, Poll::Failed(RomError::Status { op: Op::FlashBegin, reason: 6 }));
    // a failed status is a proper reply: the link stays in step
    assert!(s.verified());
    let (mut s, mut rom) = after_info(vec![(0x13, 0, Fault::Short)]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Failed(RomError::Short(Op::SpiFlashMd5)));
    let (mut s, mut rom) = after_info(vec![(0x0D, 0, Fault::Reject)]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Failed(RomError::Rejected(Op::SpiAttach)));
    assert!(!s.verified());
    let (mut s, mut rom) = after_info(vec![(0x0D, 0, Fault::Flood)]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Failed(RomError::Stray));
    // after noise the link must be re-synced, then the session works again
    assert_eq!(s.start(Job::Md5 { addr: 0, len: 4 }), Err(RomError::NotVerified));
    rom.faults.clear();
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    assert!(matches!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Done(_)));
}

/// A reply that comes after its timeout must not be taken for the next request's: the session refuses flash jobs
/// until a new `Info` has re-synced, so a late MD5 can never make `read` skip the wrong block.
#[test]
fn a_timeout_needs_a_resync_before_the_next_flash_job() {
    let (mut s, mut rom) = after_info(vec![(0x13, 0, Fault::Stall)]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Failed(RomError::Timeout(Op::SpiFlashMd5)));
    assert!(!s.verified());
    assert_eq!(s.start(Job::Read { addr: 0, len: 64 }), Err(RomError::NotVerified));
    assert_eq!(s.start(wv(0, &[0; 4], [0; 16])), Err(RomError::NotVerified));
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    // the re-sync attaches again before the next flash command
    let before = rom.ops.len();
    assert!(matches!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Done(_)));
    assert_eq!(rom.ops[before..], [0x0D, 0x0B, 0x13]);
}

#[test]
fn every_request_a_whole_run_sends_is_on_the_allowlist() {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    run(&mut s, &mut rom, Job::ChangeBaud(460_800));
    let m = md5(&[3; 2048]);
    let w = wv(0x1000, &[3; 2048], m);
    assert_eq!(run_io(&mut s, &mut rom, w, &mut Image::with_part(vec![3; 2048])), Poll::Done(Outcome::Written));
    assert!(matches!(
        run_io(&mut s, &mut rom, Job::Read { addr: 0x1000, len: 200 }, &mut Image::default()),
        Poll::Done(_)
    ));
    run(&mut s, &mut rom, Job::FlashEnd);
    let seen: BTreeSet<u8> = rom.ops.iter().copied().collect();
    let allow: BTreeSet<u8> = Op::ALL.iter().map(|&o| o as u8).collect();
    // the run uses every allowed op, and nothing else
    assert_eq!(seen, allow);
}

proptest! {
    #[test]
    fn slip_round_trips_any_frame(raw in proptest::collection::vec(any::<u8>(), 0..RX_MAX), cut in 1usize..40) {
        let mut out = vec![0u8; 2 * raw.len() + 2];
        let n = slip_encode(&raw, &mut out).unwrap();
        let mut d = SlipDecoder::new();
        let mut frames = Vec::new();
        for piece in out[..n].chunks(cut) {
            frames.extend(decode_all(&mut d, piece));
        }
        if raw.is_empty() {
            prop_assert!(frames.is_empty());
        } else {
            prop_assert_eq!(frames, vec![raw]);
        }
    }

    /// The session's streamed SLIP output equals one-shot encoding, whatever the chunk size.
    #[test]
    fn next_tx_streams_the_encoded_request(words in proptest::collection::vec(any::<u32>(), 1..=BLOCK / 4), cut in 1usize..300) {
        let data: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut rom = Fake::new();
        let mut s = Session::new(115_200);
        info(&mut s, &mut rom);
        let mut io = Image::with_part(data.clone());
        s.attached = true;
        s.start(wv(0, &data, [0; 16])).unwrap();
        s.poll(0, &mut io); // FLASH_BEGIN
        let mut sent = Vec::new();
        let mut buf = vec![0u8; cut];
        loop {
            let n = s.next_tx(&mut buf);
            if n == 0 { break; }
            sent.extend_from_slice(&buf[..n]);
        }
        let mut want = vec![0u8; 64];
        let wn = slip_encode(&enc(Cmd::FlashBegin { offset: 0, size: data.len() as u32 }), &mut want).unwrap();
        prop_assert_eq!(&sent[..], &want[..wn]);
        // the FLASH_DATA after it
        let mut s2 = rom; // reuse the fake to answer the begin
        s2.feed(&sent);
        let out = std::mem::take(&mut s2.out);
        s.feed_rx(&out);
        s.poll(1, &mut io);
        let mut sent = Vec::new();
        loop {
            let n = s.next_tx(&mut buf);
            if n == 0 { break; }
            sent.extend_from_slice(&buf[..n]);
        }
        let mut want = vec![0u8; 2 * RAW_MAX + 2];
        let wn = slip_encode(&enc(Cmd::FlashData { seq: 0, data: &data }), &mut want).unwrap();
        prop_assert_eq!(&sent[..], &want[..wn]);
    }

    /// The frame decoder and the session take any byte stream without panicking, in any job state.
    #[test]
    fn random_input_never_panics(noise in proptest::collection::vec(any::<u8>(), 0..600), job in 0u8..4, polls in 1u64..5) {
        let mut d = SlipDecoder::new();
        let _ = decode_all(&mut d, &noise);
        let _ = parse_reply(&noise);
        for want in [0, 4, 20, 32, 64] {
            let _ = check_status(Op::Sync, &noise, want);
        }
        let _ = parse_md5_hex(&noise);
        let mut rom = Fake::new();
        let mut s = Session::new(115_200);
        if job > 0 {
            info(&mut s, &mut rom);
        }
        let mut img = Image::with_part(vec![0; 3000]);
        let j = match job {
            0 => Job::Info,
            1 => Job::Md5 { addr: 0, len: 64 },
            2 => Job::Read { addr: 0, len: 0x1_0040 },
            _ => wv(0, &[0; 3000], [0; 16]),
        };
        s.start(j).unwrap();
        for t in 0..polls {
            let _ = s.poll(t * 400_000, &mut img);
            let mut buf = [0u8; 64];
            while s.next_tx(&mut buf) > 0 {}
            s.feed_rx(&noise);
        }
    }
}

/// The issue's RAM budget: one 1 KB block buffer and a 1.1 KB SLIP buffer, static. The session holds the unescaped
/// request (escaping happens in `next_tx`), the receive frame and the kept reply.
#[test]
fn the_session_fits_its_ram_budget() {
    let n = core::mem::size_of::<Session>();
    std::println!("Session: {n} B");
    assert!(n <= 1024 + 1126, "{n}");
}

/// review-719 M1: a part whose bytes do not match the header's CRC-32 (an interrupted write-region, flash rot) is
/// refused by the streaming check, so no `Verified` exists and nothing is erased; a short read is refused too.
#[test]
fn a_corrupt_part_is_refused_before_any_erase() {
    let good: Vec<u8> = (0..4096u32).map(|i| (i * 7) as u8).collect();
    let part = Part { offset: 0x10000, len: 4096, crc32: crc32(0, &good), md5: md5(&good) };
    let mut bad = good.clone();
    bad[2049] ^= 0x10;
    let mut c = PartCheck::new(part);
    for chunk in bad.chunks(512) {
        c.update(chunk);
    }
    assert_eq!(c.finish(), Err(RomError::PartCrc));
    let mut c = PartCheck::new(part);
    c.update(&good[..4092]);
    assert_eq!(c.finish(), Err(RomError::PartLength));
    let mut c = PartCheck::new(part);
    c.update(&good);
    c.update(&[0; 4]);
    assert_eq!(c.finish(), Err(RomError::PartLength));
    // the good bytes pass, in any chunking
    let mut c = PartCheck::new(part);
    for chunk in good.chunks(13) {
        c.update(chunk);
    }
    assert_eq!(c.finish().map(|v| v.part()), Ok(part));
    assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926); // the zlib check value
}

/// The source is read twice (check, write): bytes that changed in between are caught before the last block is sent,
/// and the ROM never gets the MD5 request that would end the write.
#[test]
fn bytes_that_change_after_the_check_stop_the_write() {
    let mut rom = Fake::new();
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let good = vec![5u8; 3000];
    let mut changed = good.clone();
    changed[100] = 6;
    let r = run_io(&mut s, &mut rom, wv(0x30000, &good, md5(&good)), &mut Image::with_part(changed));
    assert_eq!(r, Poll::Failed(RomError::PartChanged));
    let data_blocks = rom.ops.iter().filter(|&&o| o == 0x03).count();
    assert_eq!(data_blocks, 2, "the third (last) block must not be sent");
    assert!(!rom.ops.contains(&0x13));
}

/// review-719 L4: a reply that arrives after its timeout, during the re-sync, is a stray; the next MD5 job returns
/// the fresh value, not the stale one.
#[test]
fn a_late_reply_after_the_timeout_is_never_taken() {
    let (mut s, mut rom) = after_info(vec![(0x13, 0, Fault::Late)]);
    rom.flash[0..4].copy_from_slice(&[1, 2, 3, 4]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Failed(RomError::Timeout(Op::SpiFlashMd5)));
    rom.flash[0..4].copy_from_slice(&[9, 9, 9, 9]);
    // the stale MD5 reply goes out when the re-sync's SYNC comes in
    assert!(matches!(info(&mut s, &mut rom), Poll::Done(_)));
    assert!(rom.late.is_empty());
    let fresh = md5(&[9, 9, 9, 9]);
    assert_eq!(run(&mut s, &mut rom, Job::Md5 { addr: 0, len: 4 }), Poll::Done(Outcome::Md5(fresh)));
}

/// A streamed source (#734): the part's bytes arrive in windows; `ready` says no past what has arrived.
struct Windowed {
    part: Vec<u8>,
    avail: usize,
    /// `ready` answers that said no.
    waits: usize,
}

impl Io for Windowed {
    fn part(&mut self, offset: u32, buf: &mut [u8]) -> bool {
        let end = offset as usize + buf.len();
        if end > self.avail {
            return false;
        }
        buf.copy_from_slice(&self.part[offset as usize..end]);
        true
    }
    fn ready(&mut self, offset: u32, len: u32) -> bool {
        let ok = (offset + len) as usize <= self.avail;
        self.waits += usize::from(!ok);
        ok
    }
}

fn streamed(offset: u32, data: &[u8], md5: [u8; 16]) -> Job {
    Job::Stream(Streamed::new(Part { offset, len: data.len() as u32, crc32: crc32(0, data), md5 }).unwrap())
}

/// #734: a part streamed in windows waits, with nothing in flight and no deadline running, while its source has no
/// bytes, then goes on where it stopped; the same requests as a checked write.
#[test]
fn a_streamed_write_waits_for_its_source_and_resumes() {
    let mut rom = Fake::new();
    let part: Vec<u8> = (0..9000u32).map(|i| (i * 7) as u8).collect();
    let want = md5(&part);
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let mut io = Windowed { part: part.clone(), avail: 3000, waits: 0 };
    s.start(streamed(0x40_0000, &part, want)).unwrap();
    let mut now = 0;
    // until the source runs dry: the first two blocks (2 KB) are sent, the third (bytes 2048..3072) is not there
    for _ in 0..200_000 {
        let p = drive_once(&mut s, &mut rom, &mut now, &mut io);
        assert!(matches!(p, Poll::Progress { .. }), "{p:?}");
        if s.starved() {
            break;
        }
    }
    assert!(s.starved() && s.waiting().is_none());
    // a long stall is no timeout: no deadline runs while nothing is in flight
    now += 600_000_000;
    assert!(matches!(s.poll(now, &mut io), Poll::Progress { done: 2048, .. }));
    io.avail = part.len();
    assert_eq!(drive(&mut s, &mut rom, &mut now, &mut io), Poll::Done(Outcome::Written));
    assert_eq!(&rom.flash[0x40_0000..0x40_0000 + part.len()], &part[..]);
    assert!(io.waits > 0);
    let blocks = rom.ops.iter().filter(|&&o| o == 0x03).count();
    assert_eq!(blocks, part.len().div_ceil(1024));
}

/// #734: streamed bytes that do not match the part's CRC never complete the write: the last block is withheld
/// (`PartCrc`), and a part the ROM's MD5 disagrees with fails as a checked one does.
#[test]
fn a_streamed_part_with_the_wrong_bytes_is_never_finished() {
    let mut rom = Fake::new();
    let part = vec![0x5A; 5000];
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let mut bad = part.clone();
    bad[4999] = 0;
    let job = streamed(0x1_0000, &part, md5(&part));
    let mut io = Windowed { part: bad, avail: 5000, waits: 0 };
    assert_eq!(run_io(&mut s, &mut rom, job, &mut io), Poll::Failed(RomError::PartCrc));
    assert_eq!(rom.ops.iter().filter(|&&o| o == 0x03).count(), 4, "the last of five blocks never went out");
    let mut io = Windowed { part: part.clone(), avail: 5000, waits: 0 };
    let job = streamed(0x1_0000, &part, [0; 16]);
    assert_eq!(run_io(&mut s, &mut rom, job, &mut io), Poll::Failed(RomError::Md5Mismatch));
    // the geometry is checked before anything is sent
    let p = |offset, len| Part { offset, len, crc32: 0, md5: [0; 16] };
    for bad in [p(0x800, 16), p(0x1000, 6), p(0x1000, 0), p(FLASH_SIZE - SECTOR, SECTOR + 4)] {
        assert_eq!(Streamed::new(bad), Err(RomError::BadArg));
    }
}

/// #938 (review-938 M1): a head-last stream erases the first sector before anything is written, writes the rest, the
/// first sector last, then checks the whole part's MD5; the first sector stays erased when a phase before the last
/// fails, and a part of one sector or less is erased and written once.
#[test]
fn a_head_last_stream_writes_the_first_sector_last() {
    let mut rom = Fake::new();
    rom.flash[0x40_0000..0x40_4000].fill(0x00); // an old image
    let part: Vec<u8> = (0..9000u32).map(|i| (i * 13) as u8).collect();
    let p = Part { offset: 0x40_0000, len: part.len() as u32, crc32: crc32(0, &part), md5: md5(&part) };
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let job = Job::Stream(Streamed::head_last(p, pre_read(p, &part)).unwrap());
    let mut io = Windowed { part: part.clone(), avail: part.len(), waits: 0 };
    assert_eq!(run_io(&mut s, &mut rom, job, &mut io), Poll::Done(Outcome::Written));
    assert_eq!(&rom.flash[0x40_0000..0x40_0000 + part.len()], &part[..]);
    // attach, params; the first sector erased; the rest (5 blocks); the first sector (4 blocks); the whole part's MD5
    let mut want = vec![0x0D, 0x0B, 0x02, 0x02];
    want.extend([0x03; 5]);
    want.push(0x02);
    want.extend([0x03; 4]);
    want.push(0x13);
    assert_eq!(rom.ops[3..], want[..]);
    // the rest's bytes do not match its CRC: its last block is withheld and the first sector stays erased
    let mut rom = Fake::new();
    rom.flash[0x40_0000..0x40_4000].fill(0x00);
    let mut s = Session::new(115_200);
    info(&mut s, &mut rom);
    let job = Job::Stream(Streamed::head_last(p, pre_read(p, &part)).unwrap());
    // the second read differs in the rest
    let mut other = part.clone();
    other[0x1800] ^= 1;
    let mut io = Windowed { part: other, avail: part.len(), waits: 0 };
    assert_eq!(run_io(&mut s, &mut rom, job, &mut io), Poll::Failed(RomError::PartCrc));
    assert!(rom.flash[0x40_0000..0x40_1000].iter().all(|&b| b == 0xFF), "no first sector");
    // one sector or less: erased first, then written, then the MD5
    let small = vec![0x3C; 2048];
    let p = Part { offset: 0x40_0000, len: 2048, crc32: crc32(0, &small), md5: md5(&small) };
    let job = Job::Stream(Streamed::head_last(p, pre_read(p, &small)).unwrap());
    let mut io = Windowed { part: small.clone(), avail: 2048, waits: 0 };
    let n = rom.ops.len();
    assert_eq!(run_io(&mut s, &mut rom, job, &mut io), Poll::Done(Outcome::Written));
    assert_eq!(&rom.flash[0x40_0000..0x40_0800], &small[..]);
    assert_eq!(rom.ops[n..], [0x02, 0x02, 0x03, 0x03, 0x13]);
}

/// `bytes` read before the erase, as the kernel does it (the MD5 is the caller's).
fn pre_read(p: Part, bytes: &[u8]) -> Checked {
    let mut r = PreRead::new(p);
    r.update(bytes);
    r.finish(md5(bytes)).unwrap()
}

/// #938 (review-938b M1, L4): a body that does not match its description gives nothing to stream with, whatever the
/// chunking; the CRCs split at the first sector.
#[test]
fn the_pre_read_refuses_a_bad_body_and_splits_at_the_first_sector() {
    let part: Vec<u8> = (0..9000u32).map(|i| (i * 7) as u8).collect();
    let p = Part { offset: 0x40_0000, len: 9000, crc32: crc32(0, &part), md5: md5(&part) };
    let whole = pre_read(p, &part);
    for n in [1, 1000, 0x1000, 0x1001, 8999] {
        let mut r = PreRead::new(p);
        part.chunks(n).for_each(|c| r.update(c));
        assert_eq!((r.pos(), r.finish(p.md5)), (9000, Ok(whole)), "chunks of {n}");
    }
    let read = |bytes: &[u8], digest| {
        let mut r = PreRead::new(p);
        r.update(bytes);
        r.finish(digest)
    };
    let mut bad = part.clone();
    bad[5000] ^= 1;
    assert_eq!(read(&bad, md5(&bad)), Err(RomError::PartCrc));
    assert_eq!(read(&part, md5(&bad)), Err(RomError::Md5Mismatch));
    assert_eq!(read(&part[..8996], p.md5), Err(RomError::PartLength));
    // a read of one part never streams another
    let other = Part { offset: 0x50_0000, ..p };
    assert_eq!(Streamed::head_last(other, whole), Err(RomError::BadArg));
}

/// One round of `drive`: a poll, the request bytes to the fake, its replies back.
fn drive_once(s: &mut Session, rom: &mut Fake, now: &mut u64, io: &mut dyn Io) -> Poll {
    let p = s.poll(*now, io);
    let mut buf = [0u8; 61];
    loop {
        let n = s.next_tx(&mut buf);
        if n == 0 {
            break;
        }
        rom.feed(&buf[..n]);
    }
    for piece in std::mem::take(&mut rom.out).chunks(7) {
        s.feed_rx(piece);
    }
    *now += 1000;
    p
}

/// #734: a stage is rewritten with sector 0 blanked first and written last; a stage of one sector has no body.
#[test]
fn a_stage_is_rewritten_header_last() {
    assert_eq!(stage_writes(0x3F00), [(0, 0x1000, true), (0x1000, 0x2F00, false), (0, 0x1000, false)]);
    assert_eq!(stage_writes(0x800), [(0, 0x1000, true), (0x1000, 0, false), (0, 0x800, false)]);
}
