//! The Logs state machine: the history as read, the row at the top and where the last crash is. No drawing.
use core::fmt::Write;
use lichen_home::home::Line;

/// The bytes kept: the kernel's history is 4 KiB, so this holds all of it.
pub const KEEP: usize = 4096;
/// Characters per row at the body size; a longer line wraps.
pub const COLS: usize = 60;
/// Rows per screen.
pub const ROWS: usize = 17;
/// What the kernel prints before its last crash record (`kernel/src/health.rs`).
pub const CRASH_MARK: &[u8] = b"last crash:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogError {
    /// This app may not read it (no capability).
    Denied,
    /// This build keeps no history, or the service is not there.
    Unavailable,
}

/// One answer of the port: where the bytes start in the history, how many were written, how many were copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub at: u32,
    pub total: u32,
    pub len: usize,
}

pub trait LogPort {
    fn read(&mut self, from: u32, out: &mut [u8]) -> Result<Chunk, LogError>;
}

/// The keys the app uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Press(pub lichen_ui::Key);

pub fn press_of(code: u16) -> Option<Press> {
    lichen_home::keys::ui_key(code).map(Press)
}

/// The rows of `data`: lines split at newlines and wrapped at `COLS`.
pub fn rows(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = data;
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let window = &rest[..rest.len().min(COLS + 1)];
        match window.iter().position(|&b| b == b'\n') {
            Some(p) => {
                let line = &rest[..p];
                rest = &rest[p + 1..];
                Some(line.strip_suffix(b"\r").unwrap_or(line))
            }
            None => {
                let n = rest.len().min(COLS);
                let line = &rest[..n];
                rest = &rest[n..];
                Some(line)
            }
        }
    })
}

pub struct Logs<P: LogPort> {
    port: P,
    buf: [u8; KEEP],
    len: usize,
    /// The row at the top.
    top: usize,
    err: Option<LogError>,
    notice: Line,
}

impl<P: LogPort> Logs<P> {
    pub fn new(port: P) -> Self {
        let mut l = Logs { port, buf: [0; KEEP], len: 0, top: 0, err: None, notice: Line::new() };
        l.reload();
        l
    }

    pub fn data(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    pub fn top(&self) -> usize {
        self.top
    }
    pub fn error(&self) -> Option<LogError> {
        self.err
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }
    fn row_count(&self) -> usize {
        rows(self.data()).count()
    }

    /// Reads the history again, from its oldest byte to the newest, and shows the newest rows.
    pub fn reload(&mut self) {
        self.len = 0;
        self.err = None;
        let mut from = 0u32;
        while self.len < KEEP {
            match self.port.read(from, &mut self.buf[self.len..]) {
                Ok(c) => {
                    self.len += c.len;
                    from = c.at.wrapping_add(c.len as u32);
                    if c.len == 0 || from >= c.total {
                        break;
                    }
                }
                Err(e) => {
                    self.err = Some(e);
                    break;
                }
            }
        }
        self.end();
    }

    fn end(&mut self) {
        self.top = self.row_count().saturating_sub(ROWS);
    }

    fn say(&mut self, text: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(text);
    }

    /// One key. True when the app should end (Back).
    pub fn press(&mut self, p: Press) -> bool {
        use lichen_ui::Key;
        // a notice ends with the next key (R5)
        self.notice = Line::new();
        let max = self.row_count().saturating_sub(ROWS);
        match p.0 {
            Key::Back => return true,
            Key::Down => self.top = (self.top + 1).min(max),
            Key::Up => self.top = self.top.saturating_sub(1),
            Key::Right => self.end(),
            Key::Enter => {
                self.reload();
                self.say("Read again.");
            }
            Key::Left => self.show_crash(),
        }
        false
    }

    /// Scrolls so the last crash record is the top row.
    fn show_crash(&mut self) {
        let found =
            rows(self.data()).enumerate().filter(|(_, r)| r.windows(CRASH_MARK.len()).any(|w| w == CRASH_MARK)).last();
        match found {
            Some((i, _)) => self.top = i.min(self.row_count().saturating_sub(ROWS)),
            None => self.say("No crash is recorded in this log."),
        }
    }
}
