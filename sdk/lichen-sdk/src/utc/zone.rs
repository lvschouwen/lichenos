//! Time zones in userspace: the POSIX `TZ` rule string (the `time.zone` setting), enough of it for the zones people live
//! in. `std offset [dst [offset] , start [/time] , end [/time]]` with `Mm.w.d` rules. There is no zone database: a zone
//! whose rules change is a new string, not a new OS.
//!
//! The offset in the string is POSIX's: positive WEST of Greenwich (`CET-1` is one hour east). `Zone::offset_at` returns
//! the usual sign, seconds EAST of UTC.
use super::civil::{civil_from_days, days_from_civil, days_in_month, weekday_of_days, DateTime, Writer};

pub const NAME_MAX: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    b: [u8; NAME_MAX],
    n: u8,
}

impl Name {
    fn new(s: &[u8]) -> Option<Name> {
        if s.len() < 3 || s.len() > NAME_MAX || !s.iter().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let mut b = [0; NAME_MAX];
        b[..s.len()].copy_from_slice(s);
        Some(Name { b, n: s.len() as u8 })
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.b[..usize::from(self.n)]).unwrap_or("")
    }
}

/// `Mm.w.d/time`: month 1..=12, week 1..=5 (5 is the last), day 0..=6 (0 is Sunday), seconds after local midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub month: u8,
    pub week: u8,
    pub day: u8,
    pub time: i32,
}

impl Rule {
    /// Seconds since the epoch, on the wall clock the rule is stated in, of the rule's moment in `year`.
    fn local_secs(&self, year: i32) -> i64 {
        let first = days_from_civil(year, self.month, 1);
        let wd = i64::from(weekday_of_days(first).0);
        let mut day = 1 + (i64::from(self.day) - wd).rem_euclid(7) + 7 * (i64::from(self.week) - 1);
        if day > i64::from(days_in_month(year, self.month)) {
            day -= 7;
        }
        (first + day - 1) * 86_400 + i64::from(self.time)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dst {
    pub name: Name,
    /// Seconds east of UTC.
    pub offset: i32,
    pub start: Rule,
    pub end: Rule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    pub name: Name,
    /// Seconds east of UTC.
    pub offset: i32,
    pub dst: Option<Dst>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneError {
    Syntax,
}

/// A parse position.
struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        if hit {
            self.i += 1;
        }
        hit
    }
    fn name(&mut self) -> Result<Name, ZoneError> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        Name::new(&self.s[start..self.i]).ok_or(ZoneError::Syntax)
    }
    fn num(&mut self, max: i32) -> Result<i32, ZoneError> {
        let start = self.i;
        let mut v = 0i32;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            v = v * 10 + i32::from(c - b'0');
            if v > max {
                return Err(ZoneError::Syntax);
            }
            self.i += 1;
        }
        if self.i == start {
            Err(ZoneError::Syntax)
        } else {
            Ok(v)
        }
    }
    /// `[+-]hh[:mm[:ss]]` in seconds.
    fn hms(&mut self, max_h: i32) -> Result<i32, ZoneError> {
        let neg = self.eat(b'-');
        if !neg {
            self.eat(b'+');
        }
        let mut s = self.num(max_h)? * 3600;
        if self.eat(b':') {
            s += self.num(59)? * 60;
            if self.eat(b':') {
                s += self.num(59)?;
            }
        }
        Ok(if neg { -s } else { s })
    }
    fn rule(&mut self) -> Result<Rule, ZoneError> {
        if !self.eat(b'M') {
            return Err(ZoneError::Syntax);
        }
        let month = self.num(12)?;
        if !self.eat(b'.') {
            return Err(ZoneError::Syntax);
        }
        let week = self.num(5)?;
        if !self.eat(b'.') {
            return Err(ZoneError::Syntax);
        }
        let day = self.num(6)?;
        if !(1..=12).contains(&month) || week < 1 {
            return Err(ZoneError::Syntax);
        }
        let time = if self.eat(b'/') { self.hms(167)? } else { 7200 };
        Ok(Rule { month: month as u8, week: week as u8, day: day as u8, time })
    }
}

impl Zone {
    pub const UTC: Zone = Zone { name: Name { b: *b"UTC\0\0\0", n: 3 }, offset: 0, dst: None };

    /// Parses a POSIX rule string. Anything outside the supported subset is an error, never a guess.
    pub fn parse(s: &str) -> Result<Zone, ZoneError> {
        let mut p = P { s: s.as_bytes(), i: 0 };
        let name = p.name()?;
        let offset = -p.hms(24)?;
        let mut zone = Zone { name, offset, dst: None };
        if p.peek().is_some() {
            let dname = p.name()?;
            let doff = if matches!(p.peek(), Some(b',')) { offset + 3600 } else { -p.hms(24)? };
            if !p.eat(b',') {
                return Err(ZoneError::Syntax);
            }
            let start = p.rule()?;
            if !p.eat(b',') {
                return Err(ZoneError::Syntax);
            }
            let end = p.rule()?;
            zone.dst = Some(Dst { name: dname, offset: doff, start, end });
        }
        if p.peek().is_some() {
            return Err(ZoneError::Syntax);
        }
        Ok(zone)
    }

    /// Seconds east of UTC and the abbreviation at `utc_secs`, with whether it is daylight time.
    pub fn offset_at(&self, utc_secs: i64) -> (i32, Name, bool) {
        let Some(d) = &self.dst else {
            return (self.offset, self.name, false);
        };
        let (year, _, _) = civil_from_days((utc_secs + i64::from(self.offset)).div_euclid(86_400));
        // the start is stated in standard time, the end in daylight time
        let start = d.start.local_secs(year) - i64::from(self.offset);
        let end = d.end.local_secs(year) - i64::from(d.offset);
        let dst = if start < end { (start..end).contains(&utc_secs) } else { !(end..start).contains(&utc_secs) };
        if dst {
            (d.offset, d.name, true)
        } else {
            (self.offset, self.name, false)
        }
    }

    /// The local time of a UTC reading.
    pub fn local(&self, utc_us: u64) -> Local {
        let secs = (utc_us / 1_000_000) as i64;
        let (offset_secs, abbr, dst) = self.offset_at(secs);
        Local {
            time: DateTime::from_unix_secs(secs + i64::from(offset_secs), (utc_us % 1_000_000) as u32),
            offset_secs,
            abbr,
            dst,
        }
    }
}

/// A wall-clock reading in a zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Local {
    pub time: DateTime,
    pub offset_secs: i32,
    pub abbr: Name,
    pub dst: bool,
}

impl Local {
    /// `YYYY-MM-DD HH:MM:SS ABBR` into `buf`.
    pub fn display<'a>(&self, buf: &'a mut [u8; 27]) -> &'a str {
        let t = &self.time;
        let mut w = Writer { buf, n: 0 };
        w.num(t.year.clamp(0, 9999) as u32, 4);
        w.put(b'-');
        w.num(u32::from(t.month), 2);
        w.put(b'-');
        w.num(u32::from(t.day), 2);
        w.put(b' ');
        w.num(u32::from(t.hour), 2);
        w.put(b':');
        w.num(u32::from(t.minute), 2);
        w.put(b':');
        w.num(u32::from(t.second), 2);
        w.put(b' ');
        w.text(self.abbr.as_str());
        let n = w.n;
        core::str::from_utf8(&buf[..n]).unwrap_or("")
    }
}
