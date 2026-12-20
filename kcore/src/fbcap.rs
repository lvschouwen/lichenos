//! Remote framebuffer capture (#916, the `sys-dev` images only): the console word `screen`, its line format and the
//! pixel codec. Pure and dependency-free so the kernel (the encoder, cold code) and `lichen-bench` (the decoder,
//! which includes this file by path, `bench/src/screenshot.rs`) run the same code and the host tests cover both.
//!
//! Words (the bench's `[a-z0-9 ]` grammar): `screen` (the whole frame), `screen <scale>` (1..=8), or
//! `screen <x> <y> <w> <h> <scale>`. A region is in glass pixels; the image sent is `w / scale` by `h / scale`, point
//! sampled at the scale step.
//!
//! Lines, one per console line, all ASCII, never `:` or `-` joined hex pairs (the bench masks those):
//! - `screen begin <ow> <oh> <x> <y> <scale> <buf>`: the image size, the region and the buffer (0 or 1) that was on the glass;
//! - `screen d <row> <idx> <last> <base64> <crc>`: chunk `idx` of output row `row` (`last` is 1 on its final chunk), the
//!   chunk's bytes in standard base64 (at most `CHUNK` bytes), `crc` four lowercase hex digits of CRC-16/CCITT-FALSE over
//!   `row` (LE u16), `idx`, `last` and the chunk bytes. A row is independent of every other, so a lost or damaged line
//!   costs that row only;
//! - `screen end <rows> <still>`: rows sent, and 1 when the same buffer was still on the glass at the end (0: the
//!   screen changed during the capture, take it again).
//!
//! A row's bytes are tokens: `1..=0x7F` = a run of that many copies of the next pixel (u16 LE, RGB565), `0x81..=0xFF`
//! = that many minus `0x80` literal pixels follow. A frame of flat colour costs 3 bytes per run; noise costs 2 bytes
//! per pixel plus one token byte per 127.

/// Bytes of encoded row per line: 45 bytes are 60 base64 characters, the line stays under 100 characters.
pub const CHUNK: usize = 45;
/// The largest scale a word may ask for.
pub const SCALE_MAX: usize = 8;
/// The longest run or literal group one token carries.
pub const TOKEN_MAX: usize = 127;
/// The longest line `emit_row` hands out (`screen d ` + row + idx + last + 60 characters + crc).
pub const LINE_MAX: usize = 96;

/// What a `screen` word asks for, in glass pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub scale: usize,
}

impl Region {
    /// The image's width and height.
    pub const fn out_size(&self) -> (usize, usize) {
        (self.w / self.scale, self.h / self.scale)
    }
}

/// Whether `line` is a `screen` word (well formed or not): the dev console answers it, nothing else does.
pub fn is_screen(line: &str) -> bool {
    line == "screen" || line.starts_with("screen ")
}

fn num(s: &str) -> Option<usize> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The region a `screen` word names, checked against a `fw` x `fh` frame; the error is the reason the console prints.
pub fn parse(line: &str, fw: usize, fh: usize) -> Result<Region, &'static str> {
    let mut it = line.split(' ');
    if it.next() != Some("screen") {
        return Err("word");
    }
    let mut a = [0usize; 5];
    let mut n = 0;
    for t in it {
        if n == a.len() {
            return Err("args");
        }
        a[n] = num(t).ok_or("number")?;
        n += 1;
    }
    let r = match n {
        0 => Region { x: 0, y: 0, w: fw, h: fh, scale: 1 },
        1 => Region { x: 0, y: 0, w: fw, h: fh, scale: a[0] },
        5 => Region { x: a[0], y: a[1], w: a[2], h: a[3], scale: a[4] },
        _ => return Err("args"),
    };
    if !(1..=SCALE_MAX).contains(&r.scale) {
        return Err("scale");
    }
    // overflow-free: every field is at most 9999
    if r.w < r.scale || r.h < r.scale || r.x + r.w > fw || r.y + r.h > fh {
        return Err("region");
    }
    Ok(r)
}

/// CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF), bitwise: a few instructions of code, the lines are short.
pub fn crc16(crc: u16, data: &[u8]) -> u16 {
    let mut c = crc;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64 of `src` into `out`; returns the characters written (`out` is `4 * src.len().div_ceil(3)` long).
pub fn b64_encode(src: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0;
    for c in src.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            let sextet = (v >> (18 - 6 * k)) & 63;
            out[n] = if k <= c.len() { B64[sextet as usize] } else { b'=' };
            n += 1;
        }
    }
    n
}

/// Standard padded base64 into `out`; the bytes written, None for a bad character, bad padding or a short `out`.
pub fn b64_decode(src: &[u8], out: &mut [u8]) -> Option<usize> {
    if src.len() % 4 != 0 {
        return None;
    }
    let mut n = 0;
    for (qi, q) in src.chunks(4).enumerate() {
        let last = (qi + 1) * 4 == src.len();
        let pad = q.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut v = 0u32;
        for &c in &q[..4 - pad] {
            let s = B64.iter().position(|&b| b == c)? as u32;
            v = v << 6 | s;
        }
        v <<= 6 * pad as u32;
        for k in 0..3 - pad {
            *out.get_mut(n)? = (v >> (16 - 8 * k)) as u8;
            n += 1;
        }
    }
    Some(n)
}

/// Encode the `n` pixels `px(0..n)` as tokens into `sink`. `px` is read at random (a run is measured ahead, then the
/// pixels are read again), which keeps the encoder free of buffers.
pub fn encode_row(mut px: impl FnMut(usize) -> u16, n: usize, mut sink: impl FnMut(u8)) {
    let run_at = |px: &mut dyn FnMut(usize) -> u16, i: usize| {
        let p = px(i);
        let mut r = 1;
        while r < TOKEN_MAX && i + r < n && px(i + r) == p {
            r += 1;
        }
        r
    };
    let mut i = 0;
    while i < n {
        let r = run_at(&mut px, i);
        if r >= 3 {
            let p = px(i);
            sink(r as u8);
            sink(p as u8);
            sink((p >> 8) as u8);
            i += r;
            continue;
        }
        // literals until the next run of three or more starts (or the group is full)
        let mut l = r;
        while l < TOKEN_MAX && i + l < n && run_at(&mut px, i + l) < 3 {
            l += 1;
        }
        sink(0x80 + l as u8);
        for k in 0..l {
            let p = px(i + k);
            sink(p as u8);
            sink((p >> 8) as u8);
        }
        i += l;
    }
}

/// Decode a row's tokens into `out` (its length is the row's width); false when the bytes are not exactly one row.
pub fn decode_row(bytes: &[u8], out: &mut [u16]) -> bool {
    let (mut i, mut o) = (0, 0);
    while i < bytes.len() {
        let t = bytes[i];
        i += 1;
        let (count, run) = match t {
            1..=0x7F => (t as usize, true),
            0x81..=0xFF => ((t - 0x80) as usize, false),
            _ => return false,
        };
        if o + count > out.len() {
            return false;
        }
        if run {
            let Some(b) = bytes.get(i..i + 2) else { return false };
            let p = u16::from_le_bytes([b[0], b[1]]);
            out[o..o + count].fill(p);
            i += 2;
        } else {
            let Some(b) = bytes.get(i..i + 2 * count) else { return false };
            for (d, c) in out[o..o + count].iter_mut().zip(b.chunks(2)) {
                *d = u16::from_le_bytes([c[0], c[1]]);
            }
            i += 2 * count;
        }
        o += count;
    }
    o == out.len()
}

/// A fixed buffer for one console line.
pub struct LineBuf {
    buf: [u8; LINE_MAX],
    len: usize,
}

impl LineBuf {
    pub const fn new() -> Self {
        Self { buf: [0; LINE_MAX], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    fn push(&mut self, s: &[u8]) {
        self.buf[self.len..self.len + s.len()].copy_from_slice(s);
        self.len += s.len();
    }
    fn push_num(&mut self, mut v: u32) {
        let mut d = [0u8; 10];
        let mut n = 0;
        loop {
            d[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            self.push(&d[n..n + 1]);
        }
    }
}

impl Default for LineBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// One data line for chunk `idx` of `row`.
fn data_line(row: u16, idx: u16, last: bool, chunk: &[u8]) -> LineBuf {
    let mut crc = crc16(0xFFFF, &row.to_le_bytes());
    crc = crc16(crc, &idx.to_le_bytes());
    crc = crc16(crc, &[last as u8]);
    crc = crc16(crc, chunk);
    let mut l = LineBuf::new();
    l.push(b"screen d ");
    l.push_num(row as u32);
    l.push(b" ");
    l.push_num(idx as u32);
    l.push(if last { b" 1 " } else { b" 0 " });
    let mut enc = [0u8; 4 * CHUNK.div_ceil(3)];
    let n = b64_encode(chunk, &mut enc);
    l.push(&enc[..n]);
    l.push(b" ");
    for k in (0..4).rev() {
        l.push(&[b"0123456789abcdef"[(crc >> (4 * k)) as usize & 15]]);
    }
    l
}

/// Encode output row `row` (`n` pixels from `px`) and hand each of its lines to `line`.
pub fn emit_row(row: u16, px: impl FnMut(usize) -> u16, n: usize, mut line: impl FnMut(&str)) {
    let mut chunk = [0u8; CHUNK];
    let (mut len, mut idx) = (0usize, 0u16);
    encode_row(px, n, |b| {
        if len == CHUNK {
            line(data_line(row, idx, false, &chunk).as_str());
            idx += 1;
            len = 0;
        }
        chunk[len] = b;
        len += 1;
    });
    line(data_line(row, idx, true, &chunk[..len]).as_str());
}

/// A parsed data line.
#[derive(Debug, PartialEq, Eq)]
pub struct Data {
    pub row: u16,
    pub idx: u16,
    pub last: bool,
    pub len: usize,
    pub bytes: [u8; CHUNK],
}

/// Parse and check one `screen d` line: None when it is not one, or its base64, length or CRC is wrong.
pub fn parse_data(line: &str) -> Option<Data> {
    let mut t = line.strip_prefix("screen d ")?.split(' ');
    let row: u16 = t.next()?.parse().ok()?;
    let idx: u16 = t.next()?.parse().ok()?;
    let last = match t.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let (b64, crc) = (t.next()?, t.next()?);
    if t.next().is_some() || crc.len() != 4 {
        return None;
    }
    let mut bytes = [0u8; CHUNK];
    let len = b64_decode(b64.as_bytes(), &mut bytes)?;
    let mut c = crc16(0xFFFF, &row.to_le_bytes());
    c = crc16(c, &idx.to_le_bytes());
    c = crc16(c, &[last as u8]);
    c = crc16(c, &bytes[..len]);
    (u16::from_str_radix(crc, 16).ok()? == c).then_some(Data { row, idx, last, len, bytes })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{format, string::ToString};

    fn roundtrip(pixels: &[u16]) -> usize {
        let mut bytes = std::vec::Vec::new();
        encode_row(|i| pixels[i], pixels.len(), |b| bytes.push(b));
        let mut out = std::vec![0u16; pixels.len()];
        assert!(decode_row(&bytes, &mut out));
        assert_eq!(out, pixels);
        bytes.len()
    }

    #[test]
    fn rows_round_trip() {
        assert_eq!(roundtrip(&[7]), 3);
        assert_eq!(roundtrip(&[1, 2, 3, 4]), 9);
        assert_eq!(roundtrip(&[5; 720]), 3 * 6); // 127 * 5 + 85
        let mixed: std::vec::Vec<u16> =
            (0..720).map(|i| if (i / 40) % 2 == 0 { 0xF800 } else { (i * 31) as u16 }).collect();
        roundtrip(&mixed);
        // two equal pixels are cheaper as literals than a run, and a run of exactly 3 is a run
        roundtrip(&[1, 1, 2, 2, 3, 3, 3, 9]);
    }

    /// Rows made of runs (what a UI draws: tiles of flat colour with text between), every length: through the line text and back.
    #[test]
    fn run_structured_rows_round_trip_through_lines() {
        let mut x = 0x1234_5678u32;
        let mut rnd = |m: u32| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 8) % m
        };
        for _ in 0..3000 {
            let n = 1 + rnd(720) as usize;
            let mut px = std::vec::Vec::new();
            while px.len() < n {
                let c = (rnd(5) * 0x1111) as u16;
                let long = rnd(3) == 0;
                let len = 1 + rnd(if long { 300 } else { 6 });
                for _ in 0..len {
                    px.push(c);
                }
            }
            px.truncate(n);
            let mut lines = std::vec::Vec::new();
            emit_row(7, |i| px[i], n, |l| lines.push(l.to_string()));
            let mut bytes = std::vec::Vec::new();
            for (k, l) in lines.iter().enumerate() {
                let d = parse_data(l).unwrap_or_else(|| panic!("line {k} of {} refused: {l}", lines.len()));
                assert_eq!((d.idx as usize, d.last), (k, k + 1 == lines.len()));
                bytes.extend_from_slice(&d.bytes[..d.len]);
            }
            let mut out = std::vec![0u16; n];
            assert!(decode_row(&bytes, &mut out), "n={n}");
            assert_eq!(out, px);
        }
    }

    #[test]
    fn noise_costs_two_bytes_a_pixel_and_a_token_per_group() {
        let noise: std::vec::Vec<u16> =
            (0..720u32).map(|i| (i.wrapping_mul(2654435761) >> 7) as u16 ^ i as u16).collect();
        let n = roundtrip(&noise);
        assert!(n <= 720 * 2 + 720usize.div_ceil(TOKEN_MAX), "{n}");
    }

    #[test]
    fn a_row_through_lines_and_back() {
        let px: std::vec::Vec<u16> = (0..300).map(|i| ((i * 7) % 50) as u16 * 3).collect();
        let mut lines = std::vec::Vec::new();
        emit_row(41, |i| px[i], px.len(), |l| lines.push(l.to_string()));
        assert!(lines.len() > 1);
        let mut bytes = std::vec::Vec::new();
        for (k, l) in lines.iter().enumerate() {
            assert!(l.len() < LINE_MAX, "{l}");
            let d = parse_data(l).unwrap();
            assert_eq!((d.row, d.idx as usize, d.last), (41, k, k + 1 == lines.len()));
            bytes.extend_from_slice(&d.bytes[..d.len]);
        }
        let mut out = std::vec![0u16; px.len()];
        assert!(decode_row(&bytes, &mut out));
        assert_eq!(out, px);
    }

    #[test]
    fn a_damaged_line_is_refused() {
        let mut lines = std::vec::Vec::new();
        emit_row(3, |i| i as u16, 50, |l| lines.push(l.to_string()));
        let l = &lines[0];
        assert!(parse_data(l).is_some());
        for bad in [
            l.replace("screen d 3", "screen d 4"),
            l.replacen("A", "B", 1),
            l[..l.len() - 1].to_string(),
            format!("{l} x"),
        ] {
            assert_eq!(parse_data(&bad), None, "{bad}");
        }
    }

    #[test]
    fn base64_matches_the_standard() {
        let mut out = [0u8; 16];
        for (src, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")] {
            let n = b64_encode(src.as_bytes(), &mut out);
            assert_eq!(&out[..n], want.as_bytes());
            let mut back = [0u8; 8];
            let n = b64_decode(want.as_bytes(), &mut back).unwrap();
            assert_eq!(&back[..n], src.as_bytes());
        }
        assert_eq!(b64_decode(b"Zg=", &mut out), None);
        assert_eq!(b64_decode(b"Z!==", &mut out), None);
        assert_eq!(b64_decode(b"Zg==Zm9v", &mut out), None);
    }

    #[test]
    fn the_word_grammar() {
        let r = |l| parse(l, 720, 720);
        assert_eq!(r("screen"), Ok(Region { x: 0, y: 0, w: 720, h: 720, scale: 1 }));
        assert_eq!(r("screen 4").unwrap().out_size(), (180, 180));
        assert_eq!(r("screen 10 20 100 50 2").unwrap().out_size(), (50, 25));
        for bad in [
            "screen 0",
            "screen 9",
            "screen 1 2",
            "screen 700 0 100 10 1",
            "screen 0 0 720 721 1",
            "screen x",
            "screen 1 2 3 4 5 6",
            "screen 0 0 1 1 2",
        ] {
            assert!(r(bad).is_err(), "{bad}");
        }
        assert!(is_screen("screen") && is_screen("screen 2") && !is_screen("screens"));
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc16(0xFFFF, b"123456789"), 0x29B1);
    }
}
