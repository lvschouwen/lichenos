//! Logs on a scripted history: reading it whole, scrolling, the jump to the crash record and what a refusal says.
use lichen_logs::model::{rows, Chunk, LogError, LogPort, Logs, Press, COLS, KEEP, ROWS};
use lichen_logs::screen::LogsScreen;
use lichen_ui::{Key, Surface};

/// A history the way the kernel serves it: absolute indices, chunks of 160 bytes, an oldest byte that moves.
struct Hist {
    start: u32,
    text: Vec<u8>,
    deny: Option<LogError>,
}

impl LogPort for Hist {
    fn read(&mut self, from: u32, out: &mut [u8]) -> Result<Chunk, LogError> {
        if let Some(e) = self.deny {
            return Err(e);
        }
        let at = from.max(self.start);
        let off = (at - self.start) as usize;
        let n = self.text.len().saturating_sub(off).min(out.len()).min(160);
        out[..n].copy_from_slice(&self.text[off..off + n]);
        Ok(Chunk { at, total: self.start + self.text.len() as u32, len: n })
    }
}

fn hist(lines: usize) -> Hist {
    let text: String = (0..lines).map(|i| format!("[{i:>4}.000000] 0 kernel: line {i}\n")).collect();
    Hist { start: 0, text: text.into_bytes(), deny: None }
}

fn key(k: Key) -> Press {
    Press(k)
}

#[test]
fn the_whole_history_is_read_in_chunks_and_the_newest_rows_show() {
    let l = Logs::new(hist(40));
    assert_eq!(rows(l.data()).count(), 40);
    assert_eq!(l.top(), 40 - ROWS);
    assert!(rows(l.data()).last().unwrap().ends_with(b"line 39"));
}

#[test]
fn a_ring_that_lost_its_start_is_read_from_where_it_begins() {
    let mut h = hist(30);
    h.start = 1000;
    let l = Logs::new(h);
    assert_eq!(rows(l.data()).count(), 30, "the offset 0 was answered from byte 1000");
}

#[test]
fn arrows_scroll_within_the_rows_and_newest_comes_back() {
    let mut l = Logs::new(hist(40));
    let end = l.top();
    assert!(!l.press(key(Key::Down)));
    assert_eq!(l.top(), end, "already at the bottom");
    for _ in 0..5 {
        l.press(key(Key::Up));
    }
    assert_eq!(l.top(), end - 5);
    l.press(key(Key::Right));
    assert_eq!(l.top(), end);
    for _ in 0..100 {
        l.press(key(Key::Up));
    }
    assert_eq!(l.top(), 0);
    assert!(l.press(key(Key::Back)), "Back ends the app");
}

#[test]
fn left_jumps_to_the_crash_record_or_says_there_is_none() {
    let mut l = Logs::new(hist(40));
    l.press(key(Key::Left));
    assert_eq!(l.notice(), "No crash is recorded in this log.");
    let mut h = hist(40);
    h.text.splice(100..100, b"[   0.1] 0 kernel: last crash: panic at x\n".iter().copied());
    // the record sits in a row of its own after the splice
    let mut l = Logs::new(h);
    l.press(key(Key::Left));
    let row = l.top();
    assert!(rows(l.data()).nth(row).is_some());
    assert!(rows(l.data()).skip(row).take(ROWS).any(|r| r.windows(11).any(|w| w == b"last crash:")));
    assert_eq!(l.notice(), "");
}

#[test]
fn long_lines_wrap_and_blank_lines_stay() {
    let long = vec![b'x'; COLS * 2 + 3];
    assert_eq!(rows(&long).map(<[u8]>::len).collect::<Vec<_>>(), [COLS, COLS, 3]);
    assert_eq!(rows(b"a\n\nb\r\n").collect::<Vec<_>>(), [&b"a"[..], b"", b"b"]);
    let exactly = [vec![b'y'; COLS], b"\nz".to_vec()].concat();
    assert_eq!(rows(&exactly).map(<[u8]>::len).collect::<Vec<_>>(), [COLS, 1]);
    assert!(KEEP >= 4096);
}

#[test]
fn a_refusal_or_a_missing_history_is_an_error_the_screen_words() {
    for e in [LogError::Denied, LogError::Unavailable] {
        let mut h = hist(3);
        h.deny = Some(e);
        let l = Logs::new(h);
        assert_eq!(l.error(), Some(e));
        assert!(l.data().is_empty());
    }
}

#[test]
fn enter_reads_again_and_the_screen_draws_every_state() {
    let mut px = vec![0u16; 720 * 720];
    let mut s = LogsScreen::new(hist(40));
    let mut frame = |sc: &mut LogsScreen<Hist>, p: Option<Press>| {
        let mut surf = Surface::new_panel(&mut px, 720, 720).unwrap();
        sc.frame(&mut surf, p)
    };
    assert!(frame(&mut s, None).0.is_some());
    s.logs().press(key(Key::Up));
    assert!(frame(&mut s, Some(key(Key::Enter))).0.is_some());
    assert_eq!(s.logs().notice(), "Read again.");
    assert!(frame(&mut s, Some(key(Key::Left))).0.is_some());
    assert!(frame(&mut s, Some(key(Key::Back))).1);
}
