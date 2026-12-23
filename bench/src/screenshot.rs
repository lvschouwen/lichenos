//! `screenshot` (#916): the frame of a `sys-dev-prod` or `sys-dev-net` badge as a PNG. The badge's `screen` word (`lichen_kcore::fbcap`,
//! whose source file this module includes, so both ends run one codec) prints the frame as console lines; this module
//! turns the lines of a session or of any saved log into an image. Pure: no transport, no files.
//!
//! The decoder looks for `screen ...` anywhere in a line (a saved log has a time stamp in front), skips every other
//! line, and takes the last capture in the text. A damaged or missing line costs its row only: the row stays magenta
//! and is reported. A live capture asks again for those rows ([`repair`]).
#[path = "../../kcore/src/fbcap.rs"]
#[allow(dead_code)]
pub mod fbcap;

/// One capture: RGB888 pixels, `w * h * 3` bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Shot {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
    /// Output rows that did not arrive whole.
    pub missing: Vec<usize>,
    /// The screen was unchanged during the capture (`still` of the end line); None without an end line.
    pub still: Option<bool>,
    /// Where the image came from, what a second request for some of its rows needs.
    pub from: Origin,
}

/// The `x y scale buf` of a `screen begin` line: the region's origin in glass pixels and the buffer on the glass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    pub x: usize,
    pub y: usize,
    pub scale: usize,
    pub buf: usize,
}

const BAD_ROW: [u8; 3] = [255, 0, 255];

fn parse_begin(s: &str) -> Option<(usize, usize, Origin)> {
    let mut t = s.strip_prefix("screen begin ")?.split(' ');
    let (w, h) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    let mut n = || t.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let from = Origin { x: n(), y: n(), scale: n(), buf: n() };
    ((1..=4096).contains(&w) && (1..=4096).contains(&h)).then_some((w, h, from))
}

/// The capture in `text`.
pub fn decode(text: &str) -> Result<Shot, String> {
    let lines = || text.lines().filter_map(|l| l.find("screen ").map(|i| l[i..].trim_end()));
    let Some((begin, (w, h, from))) = lines().enumerate().filter_map(|(i, l)| parse_begin(l).map(|d| (i, d))).last()
    else {
        // a refusal comes before any `begin`: say it, not "no answer"
        if let Some(e) = lines().find_map(|l| l.strip_prefix("screen err ")) {
            return Err(format!("the badge refused: {e}"));
        }
        return Err(
            "no `screen begin` line: the word was not answered (a sys-dev-prod or sys-dev-net image with the screen word?)".into()
        );
    };
    if let Some(e) = lines().skip(begin).find_map(|l| l.strip_prefix("screen err ")) {
        return Err(format!("the badge refused: {e}"));
    }
    let mut chunks: Vec<Vec<Option<Vec<u8>>>> = vec![Vec::new(); h];
    let mut still = None;
    for l in lines().skip(begin + 1) {
        if let Some(d) = fbcap::parse_data(l) {
            if let Some(row) = chunks.get_mut(d.row as usize) {
                let i = d.idx as usize;
                if i < 64 {
                    row.resize(row.len().max(i + 1), None);
                    row[i] = Some(d.bytes[..d.len].to_vec());
                    if d.last {
                        row.truncate(i + 1);
                    }
                }
            }
        } else if let Some(e) = l.strip_prefix("screen end ") {
            still = e.split(' ').nth(1).map(|s| s == "1");
        }
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    let mut missing = Vec::new();
    let mut px = vec![0u16; w];
    for (y, row) in chunks.iter().enumerate() {
        let bytes: Option<Vec<u8>> = row.iter().cloned().collect::<Option<Vec<_>>>().map(|c| c.concat());
        if !bytes.as_ref().is_some_and(|b| !row.is_empty() && fbcap::decode_row(b, &mut px)) {
            missing.push(y);
            rgb.extend(BAD_ROW.iter().cycle().take(w * 3));
            continue;
        }
        for &p in &px {
            let (r, g, b) = ((p >> 11) as u8 & 31, (p >> 5) as u8 & 63, p as u8 & 31);
            rgb.extend([r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2]);
        }
    }
    Ok(Shot { w, h, rgb, missing, still, from })
}

impl Shot {
    /// The picture turned from the panel's scan-out order to upright (what the user sees): the surface stores logical
    /// column `c` of a `W x H` upright screen as the run of `H` pixels at `(W - 1 - c) * H` (abi.md, gfx), so a panel row `y`
    /// is an upright column `h - 1 - y` of this image. The result is `h` wide and `w` high.
    pub fn upright(&self) -> Shot {
        let (w, h) = (self.w, self.h);
        let mut rgb = Vec::with_capacity(self.rgb.len());
        for r in 0..w {
            for c in 0..h {
                let i = ((h - 1 - c) * w + r) * 3;
                rgb.extend_from_slice(&self.rgb[i..i + 3]);
            }
        }
        // a missing row is an upright column: the rows are named by the panel's y, which is what the badge sent
        Shot { w: h, h: w, rgb, missing: self.missing.clone(), still: self.still, from: self.from }
    }
}

/// How often [`repair`] goes over the rows still missing.
const ROUNDS: usize = 3;
/// How many requests it makes in all: an unanswered one waits 20 s, and a capture with more holes than this is better
/// taken again.
const ASKS: usize = 12;

/// The runs of consecutive rows in `rows` (ascending), as `(first, count)`.
fn runs(rows: &[usize]) -> Vec<(usize, usize)> {
    let mut v: Vec<(usize, usize)> = Vec::new();
    for &r in rows {
        match v.last_mut() {
            Some((first, n)) if *first + *n == r => *n += 1,
            _ => v.push((r, 1)),
        }
    }
    v
}

/// Copy into `shot` the missing rows that `part` (rows `first..` of it, captured again) has. Refused when the screen is
/// not the one `shot` shows: another buffer, a redraw during the capture, or a row both captures hold that differs.
fn patch(shot: &mut Shot, part: &Shot, first: usize) -> Result<(), &'static str> {
    const CHANGED: &str = "the screen changed before the missing rows came again, take it again";
    let want = Origin { y: shot.from.y + first * shot.from.scale, ..shot.from };
    if part.still != Some(true) || part.w != shot.w || first + part.h > shot.h || part.from != want {
        return Err(CHANGED);
    }
    let n = shot.w * 3;
    let (mut held, mut checked) = (false, false);
    for i in 0..part.h {
        let y = first + i;
        if shot.missing.contains(&y) {
            continue;
        }
        held = true;
        if !part.missing.contains(&i) {
            checked = true;
            if shot.rgb[y * n..(y + 1) * n] != part.rgb[i * n..(i + 1) * n] {
                return Err(CHANGED);
            }
        }
    }
    // the rows around a run are the proof: without one of them this answer is not used
    if held && !checked {
        return Ok(());
    }
    for i in (0..part.h).filter(|i| !part.missing.contains(i)) {
        let y = first + i;
        if let Some(k) = shot.missing.iter().position(|&m| m == y) {
            shot.rgb[y * n..(y + 1) * n].copy_from_slice(&part.rgb[i * n..(i + 1) * n]);
            shot.missing.remove(k);
        }
    }
    Ok(())
}

/// Ask the badge again for the rows `shot` lacks (#963: the console path loses a few bytes of some captures), a region
/// per run of rows with the row on either side. `ask` sends one `screen` word and returns the console text, None when
/// it could not. Only a capture whose screen stood still is filled in; the answer says why rows stay missing.
pub fn repair(shot: &mut Shot, mut ask: impl FnMut(&str) -> Option<String>) -> Option<&'static str> {
    let mut left = ASKS;
    for _ in 0..ROUNDS {
        if shot.missing.is_empty() || shot.still != Some(true) || shot.from.scale == 0 {
            break;
        }
        let runs = runs(&shot.missing);
        let Some(rest) = left.checked_sub(runs.len()) else {
            return Some("too many separate rows are missing, take it again");
        };
        left = rest;
        for (first, n) in runs {
            let (top, end) = (first.saturating_sub(1), (first + n + 1).min(shot.h));
            let Origin { x, y, scale, .. } = shot.from;
            let region = (x, y + top * scale, shot.w * scale, (end - top) * scale);
            let Some(text) = ask(&word(Some(region), scale)) else {
                return Some("asking for the missing rows again failed");
            };
            // a refused or unanswered request is tried again in the next round
            if let Ok(part) = decode(&text)
                && let Err(why) = patch(shot, &part, top)
            {
                return Some(why);
            }
        }
    }
    None
}

/// One `screen` word of a run's capture log, put together with what the helper asked for again (#972).
#[derive(Debug)]
pub struct Picture {
    pub word: String,
    pub shot: Result<Shot, String>,
    /// What kept missing rows from being filled in.
    pub why: Option<&'static str>,
}

impl Picture {
    /// Why this is not the whole picture of one screen, or None when it is.
    pub fn problem(&self) -> Option<String> {
        let s = match &self.shot {
            Ok(s) => s,
            Err(e) => return Some(e.clone()),
        };
        let mut p = Vec::new();
        if !s.missing.is_empty() {
            p.push(format!("{} rows missing", s.missing.len()));
        }
        match s.still {
            Some(false) => p.push("the screen changed during the capture".into()),
            None => p.push("no end line (cut off)".into()),
            Some(true) => {}
        }
        p.extend(self.why.map(String::from));
        (!p.is_empty()).then(|| p.join(", "))
    }
}

/// The helper's (capture.py) frames of its `screen` requests in `log`: `(asked again, word, the text up to the next)`.
fn frames(log: &str) -> Vec<(bool, &str, String)> {
    let mut v: Vec<(bool, &str, String)> = Vec::new();
    let mut open = false;
    for line in log.lines().map(|l| l.trim_end_matches('\r')) {
        let next = line.strip_prefix("--- send ").map(|w| (false, w));
        if let Some((again, word)) = next.or_else(|| line.strip_prefix("--- again ").map(|w| (true, w))) {
            open = fbcap::is_screen(word);
            if open {
                v.push((again, word, String::new()));
            }
        } else if let Some((_, _, text)) = v.last_mut().filter(|_| open) {
            text.push_str(line);
            text.push('\n');
        }
    }
    v
}

/// The pictures of the `screen` words a run sent, in their order, repaired by [`repair`] from the answers the helper
/// got when it asked for the lost rows (it plans them as [`repair`] does).
pub fn pictures(log: &str) -> Vec<Picture> {
    let frames = frames(log);
    let mut out = Vec::new();
    for (i, (again, word, text)) in frames.iter().enumerate() {
        if *again {
            continue;
        }
        let mut answers: Vec<_> = frames[i + 1..].iter().take_while(|f| f.0).map(Some).collect();
        let mut shot = decode(text);
        let why = shot.as_mut().ok().and_then(|s| {
            repair(s, |w| {
                let next = answers.iter_mut().find(|a| a.is_some_and(|a| a.1 == w))?;
                next.take().map(|a| a.2.clone())
            })
        });
        out.push(Picture { word: word.to_string(), shot, why });
    }
    out
}

fn crc32(data: impl IntoIterator<Item = u8>) -> u32 {
    let mut c = !0u32;
    for b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(kind);
    out.extend(data);
    out.extend(crc32(kind.iter().chain(data).copied()).to_be_bytes());
}

/// An 8-bit RGB PNG with stored (uncompressed) deflate blocks: no dependency, any viewer reads it; the size is the raw
/// pixels (1.5 MB for a whole frame), a local file.
pub fn png(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(h * (w * 3 + 1));
    for row in rgb.chunks(w * 3) {
        raw.push(0);
        raw.extend(row);
    }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(*b);
    }
    let (mut a, mut s) = (1u32, 0u32);
    for &b in &raw {
        a = (a + b as u32) % 65521;
        s = (s + a) % 65521;
    }
    z.extend((s << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend((w as u32).to_be_bytes());
    ihdr.extend((h as u32).to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// The `screen` word for a region (`x,y,w,h`) and scale; none: the whole frame.
pub fn word(region: Option<(usize, usize, usize, usize)>, scale: usize) -> String {
    match region {
        Some((x, y, w, h)) => format!("screen {x} {y} {w} {h} {scale}"),
        None if scale == 1 => "screen".into(),
        None => format!("screen {scale}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the badge prints for a frame: the same encoder, over `px`.
    fn badge_says(px: &[u16], w: usize, h: usize) -> Vec<String> {
        let mut v = vec![format!("screen begin {w} {h} 0 0 1 0")];
        for y in 0..h {
            fbcap::emit_row(y as u16, |i| px[y * w + i], w, |l| v.push(l.to_string()));
        }
        v.push(format!("screen end {h} 1"));
        v
    }

    fn frame(w: usize, h: usize) -> Vec<u16> {
        (0..w * h).map(|i| if (i % w) < w / 2 { 0xF800 } else { (i * 37) as u16 }).collect()
    }

    #[test]
    fn a_frame_round_trips_through_the_console_text() {
        let (w, h) = (90, 40);
        let px = frame(w, h);
        // kernel lines in between and a time stamp in front, as a saved log has them
        let mut text = String::from("kernel: heartbeat\n");
        for l in badge_says(&px, w, h) {
            text += &format!("12:00:01 {l}\nkernel: noise\n");
        }
        let s = decode(&text).unwrap();
        assert_eq!((s.w, s.h, s.still), (w, h, Some(true)));
        assert!(s.missing.is_empty());
        let want: Vec<u8> = px
            .iter()
            .flat_map(|&p| {
                let (r, g, b) = ((p >> 11) as u8 & 31, (p >> 5) as u8 & 63, p as u8 & 31);
                [r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2]
            })
            .collect();
        assert_eq!(s.rgb, want);
    }

    #[test]
    fn a_lost_or_damaged_line_costs_its_row_only() {
        let (w, h) = (90, 8);
        let mut lines = badge_says(&frame(w, h), w, h);
        lines.remove(3); // a data line of row 1 or 2
        let k = lines.iter().position(|l| l.starts_with("screen d 5 ")).unwrap();
        lines[k] = lines[k].replacen('A', "B", 1);
        let s = decode(&lines.join("\n")).unwrap();
        assert_eq!(s.missing.len(), 2, "{:?}", s.missing);
        assert!(s.missing.contains(&5));
        let bad = s.missing[0];
        assert_eq!(&s.rgb[bad * w * 3..bad * w * 3 + 3], &BAD_ROW);
    }

    /// The badge for [`repair`]: it answers a `screen` word from `px`, losing the data lines of the rows in `lose`.
    fn answer(px: &[u16], w: usize, word: &str, buf: usize, lose: &[usize]) -> String {
        let h = px.len() / w;
        let r = fbcap::parse(word, w, h).unwrap();
        let (ow, oh) = r.out_size();
        let mut v = format!("screen begin {ow} {oh} {} {} {} {buf}\n", r.x, r.y, r.scale);
        for y in 0..oh {
            let at = r.y + y * r.scale;
            fbcap::emit_row(
                y as u16,
                |i| px[at * w + r.x + i * r.scale],
                ow,
                |l| {
                    if !lose.contains(&at) {
                        v += &format!("{l}\n");
                    }
                },
            );
        }
        v + &format!("screen end {oh} 1\n")
    }

    #[test]
    fn missing_rows_are_asked_for_again_and_filled_in() {
        let (w, h) = (90, 40);
        let px = frame(w, h);
        for first in ["screen", "screen 2", "screen 10 4 60 30 2"] {
            let whole = decode(&answer(&px, w, first, 1, &[])).unwrap();
            let y = |row| whole.from.y + row * whole.from.scale;
            let mut s = decode(&answer(&px, w, first, 1, &[y(0), y(7), y(8), y(whole.h - 1)])).unwrap();
            assert_eq!(s.missing, [0, 7, 8, whole.h - 1]);
            let mut asked = Vec::new();
            // the first answer for rows 7 and 8 loses one of them again
            let why = repair(&mut s, |word| {
                asked.push(word.to_string());
                let lose = if asked.len() == 2 { vec![y(8)] } else { vec![] };
                Some(answer(&px, w, word, 1, &lose))
            });
            assert_eq!((why, asked.len()), (None, 4), "{first}: {asked:?}");
            assert_eq!(s, whole, "{first}");
        }
    }

    /// #972: the log of a run, as capture.py frames it: the words it asked again are the ones `repair` asks.
    #[test]
    fn the_pictures_of_a_run_log_are_repaired_from_what_the_helper_asked_again() {
        let (w, h) = (90, 40);
        let px = frame(w, h);
        let whole = decode(&answer(&px, w, "screen", 0, &[])).unwrap();
        let again = |word: &str, lose: &[usize]| {
            format!("--- again {word}\n{}--- again-done {word} ok\n", answer(&px, w, word, 0, lose))
        };
        let first = format!("--- send screen\n{}--- reply screen ok\n", answer(&px, w, "screen", 0, &[0, 7, 8, 39]));
        let words = ["screen 0 0 90 2 1", "screen 0 6 90 4 1", "screen 0 38 90 2 1", "screen 0 7 90 3 1"];
        let mut log = first.clone();
        for (n, word) in words.iter().enumerate() {
            log += &again(word, if n == 1 { &[8] } else { &[] });
        }
        log += "--- send ver\nver kernel=a stage=b build=c\nok\n--- reply ver ok\n";
        let p = pictures(&log);
        assert_eq!((p.len(), p[0].word.as_str(), p[0].problem()), (1, "screen", None));
        assert_eq!(p[0].shot.as_ref().unwrap(), &whole);
        // nothing asked again, a refusal, and a second screen of the same run
        let p = pictures(&format!("{first}--- send screen\nscreen err reason=busy\n--- reply screen err\n"));
        assert_eq!(p.len(), 2);
        assert!(p[0].problem().unwrap().starts_with("4 rows missing"), "{:?}", p[0].problem());
        assert!(p[1].problem().unwrap().contains("busy"));
        assert!(pictures("--- send ver\nok\n").is_empty());
    }

    #[test]
    fn a_capture_with_too_many_holes_is_not_asked_for_piece_by_piece() {
        let (w, h) = (90, 40);
        let px = frame(w, h);
        let holes = |n: usize| (0..n).map(|i| i * 3).collect::<Vec<_>>();
        let cut = |n: usize| decode(&answer(&px, w, "screen", 0, &holes(n))).unwrap();
        let mut s = cut(ASKS);
        assert_eq!(repair(&mut s, |word| Some(answer(&px, w, word, 0, &[]))), None);
        assert!(s.missing.is_empty());
        let mut s = cut(ASKS + 1);
        assert!(repair(&mut s, |_| panic!("asked")).unwrap().contains("too many"));
        // a badge that answers nothing: the requests are bounded too, whatever the rounds would allow
        let (mut s, mut asked) = (cut(5), 0);
        let why = repair(&mut s, |_| {
            asked += 1;
            Some(String::new())
        });
        assert!(why.unwrap().contains("too many") && asked <= ASKS, "{asked}");
        assert_eq!(s, cut(5));
    }

    #[test]
    fn rows_of_another_screen_are_never_mixed_in() {
        let (w, h) = (90, 40);
        let px = frame(w, h);
        let cut = decode(&answer(&px, w, "screen", 0, &[7])).unwrap();
        let mut other = px.clone();
        other[6 * w] ^= 1; // the row above the missing one
                           // the other buffer, a neighbour that differs, a redraw during the second capture
        let answers: [&dyn Fn(&str) -> String; 3] =
            [&|word| answer(&px, w, word, 1, &[]), &|word| answer(&other, w, word, 0, &[]), &|word| {
                answer(&px, w, word, 0, &[]).replace("screen end 3 1", "screen end 3 0")
            }];
        for a in answers {
            let mut s = decode(&answer(&px, w, "screen", 0, &[7])).unwrap();
            assert!(repair(&mut s, |word| Some(a(word))).unwrap().contains("changed"));
            assert_eq!(s, cut);
        }
        // a first capture the screen moved under is not filled in at all
        let mut s = Shot { still: Some(false), ..cut };
        assert_eq!(repair(&mut s, |_| panic!("asked")), None);
    }

    #[test]
    fn the_last_capture_wins_and_a_refusal_is_the_error() {
        let mut lines = badge_says(&[0; 4], 2, 2);
        lines.extend(badge_says(&[0xFFFF; 4], 2, 2));
        assert_eq!(decode(&lines.join("\n")).unwrap().rgb, vec![255; 12]);
        assert!(decode("screen begin 2 2 0 0 1 0\nscreen err reason=busy").unwrap_err().contains("busy"));
        assert!(decode("kernel: nothing").is_err());
    }

    #[test]
    fn upright_is_the_panel_turned() {
        // a 3 x 2 panel image: row 0 = a b c, row 1 = d e f; upright (c, r) = panel (x = r, y = h - 1 - c)
        let px = |v: u8| [v, 0, 0];
        let rgb: Vec<u8> = [1u8, 2, 3, 4, 5, 6].iter().flat_map(|&v| px(v)).collect();
        let s = Shot { w: 3, h: 2, rgb, missing: vec![], still: Some(true), from: Origin::default() }.upright();
        assert_eq!((s.w, s.h), (2, 3));
        let got: Vec<u8> = s.rgb.chunks(3).map(|p| p[0]).collect();
        assert_eq!(got, [4, 1, 5, 2, 6, 3]);
    }

    #[test]
    fn the_png_has_the_container_a_viewer_needs() {
        let p = png(2, 1, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(&p[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&p[12..16], b"IHDR");
        // crc of IHDR, the known value for a 2x1 8-bit RGB header
        assert_eq!(crc32(*b"123456789"), 0xCBF4_3926);
        assert!(p.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
        // a frame needs several stored blocks
        let big = png(720, 720, &vec![9; 720 * 720 * 3]);
        assert!(big.len() > 720 * 720 * 3);
    }

    #[test]
    fn the_words() {
        assert_eq!(word(None, 1), "screen");
        assert_eq!(word(None, 4), "screen 4");
        assert_eq!(word(Some((1, 2, 30, 40)), 2), "screen 1 2 30 40 2");
        assert!(crate::scenario::send_allowed(&word(None, 2)));
    }

    /// Frame cost on the console: a UI-like frame (flat fills, glyph noise) and the worst case, at 115200 baud.
    #[test]
    fn what_a_frame_costs_on_the_console() {
        let (w, h) = (720, 720);
        let ui: Vec<u16> =
            (0..w * h).map(|i| if (i / w / 24) % 3 == 0 && (i % w) % 9 < 3 { 0xFFFF } else { 0x0841 }).collect();
        let noise: Vec<u16> = (0..w * h).map(|i| (i as u32).wrapping_mul(2654435761).rotate_left(7) as u16).collect();
        for (name, px, max_s) in [("ui", &ui, 60.0), ("noise", &noise, 220.0)] {
            let bytes: usize = badge_says(px, w, h).iter().map(|l| l.len() + 1).sum();
            let secs = bytes as f64 / 11520.0;
            eprintln!("{name}: {bytes} B, {secs:.1} s at 115200 baud");
            assert!(secs < max_s, "{name} {secs}");
        }
    }
}
