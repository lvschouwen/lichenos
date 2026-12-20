//! The date and time page (#863; docs/ui-standard.md R1 heading, R3 a refusal says why and what next, R5 the notice
//! ends with the next key, R6 one pinned hint, R10 every key changes the screen): year, month, day, hour, minute and
//! zone, each changed with Left and Right, then "Set the clock". The values are local time in the chosen zone; the
//! clock itself is UTC (`TIME_SET`, source Manual), the zone is the `time.zone` setting.
use crate::wifi::PortError;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::utc::civil::{days_in_month, DateTime};
use lichen_sdk::utc::zone::Zone;
use lichen_ui::{Key, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
pub const HINT: &str = "Up and Down: choose. Left and Right: change. Enter on Set: apply. Back: settings.";
/// What the page offers as zones: a POSIX rule string each (the `time.zone` setting) and its name.
pub const ZONES: [(&str, &str); 7] = [
    ("UTC0", "UTC"),
    ("GMT0BST,M3.5.0/1,M10.5.0", "London"),
    ("CET-1CEST,M3.5.0,M10.5.0/3", "Amsterdam, Berlin, Paris"),
    ("EET-2EEST,M3.5.0/3,M10.5.0/4", "Helsinki, Athens"),
    ("EST5EDT,M3.2.0,M11.1.0", "New York"),
    ("PST8PDT,M3.2.0,M11.1.0", "Los Angeles"),
    ("JST-9", "Tokyo"),
];
const LABELS: [&str; 7] = ["Year", "Month", "Day", "Hour", "Minute", "Time zone", "Set the clock"];
const ROWS: usize = LABELS.len();
const SET_ROW: usize = 6;
/// Used when the clock was never set: a date after the build, so the person only walks a little.
const FALLBACK: (i32, u8, u8) = (2026, 12, 20);

/// What the page needs of the system.
pub trait TimePort {
    /// The OS clock in UTC microseconds, None while it was never set.
    fn now(&mut self) -> Option<u64>;
    /// The `time.zone` setting's text.
    fn zone(&mut self, out: &mut [u8]) -> usize;
    fn set_zone(&mut self, rule: &str) -> Result<(), PortError>;
    fn set_clock(&mut self, utc_us: u64) -> Result<(), PortError>;
}

/// The UTC seconds of a local time in `zone`: the offset in force at that moment, found by asking twice (the first
/// guess uses the offset as if the local time were UTC, which is off by at most the offset change).
pub fn local_to_utc(zone: &Zone, local: i64) -> i64 {
    let guess = local - i64::from(zone.offset_at(local).0);
    local - i64::from(zone.offset_at(guess).0)
}

/// The page's values and what happened to them.
pub struct TimeModel {
    /// Year, month, day, hour, minute.
    f: [i32; 5],
    zone: usize,
    notice: Line,
}

impl TimeModel {
    pub fn new<P: TimePort>(port: &mut P) -> Self {
        let mut buf = [0u8; 64];
        let n = port.zone(&mut buf);
        let rule = core::str::from_utf8(&buf[..n]).unwrap_or("").trim();
        let zone = ZONES.iter().position(|z| z.0 == rule).unwrap_or(0);
        let f = match (port.now(), Zone::parse(ZONES[zone].0)) {
            (Some(us), Ok(z)) => {
                let t = z.local(us).time;
                [t.year, i32::from(t.month), i32::from(t.day), i32::from(t.hour), i32::from(t.minute)]
            }
            _ => [FALLBACK.0, i32::from(FALLBACK.1), i32::from(FALLBACK.2), 12, 0],
        };
        TimeModel { f, zone, notice: Line::new() }
    }

    pub fn value(&self, row: usize) -> i32 {
        self.f[row]
    }
    pub fn zone_index(&self) -> usize {
        self.zone
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }

    /// Left (-1) or Right (+1) on `row`: wraps inside the field's range. The day is cut to the month's length.
    pub fn nudge(&mut self, row: usize, by: i32) {
        self.notice = Line::new();
        match row {
            0 => self.f[0] = (self.f[0] + by).clamp(2025, 2099),
            1 => self.f[1] = (self.f[1] - 1 + by).rem_euclid(12) + 1,
            2 => {
                let n = i32::from(days_in_month(self.f[0], self.f[1] as u8));
                self.f[2] = (self.f[2] - 1 + by).rem_euclid(n) + 1;
            }
            3 => self.f[3] = (self.f[3] + by).rem_euclid(24),
            4 => self.f[4] = (self.f[4] + by).rem_euclid(60),
            5 => self.zone = (self.zone as i32 + by).rem_euclid(ZONES.len() as i32) as usize,
            _ => {}
        }
        let n = i32::from(days_in_month(self.f[0], self.f[1] as u8));
        self.f[2] = self.f[2].min(n);
    }

    /// Stores the zone, then sets the clock to the entered local time. A refusal is said and nothing half-done stays
    /// quiet: the zone is written first because the clock reads through it.
    pub fn apply<P: TimePort>(&mut self, port: &mut P) {
        let r = port.set_zone(ZONES[self.zone].0).and_then(|()| {
            let zone = Zone::parse(ZONES[self.zone].0).map_err(|_| PortError::Invalid)?;
            let t = DateTime {
                year: self.f[0],
                month: self.f[1] as u8,
                day: self.f[2] as u8,
                hour: self.f[3] as u8,
                minute: self.f[4] as u8,
                second: 0,
                micro: 0,
            };
            let local = t.to_unix_secs().ok_or(PortError::Invalid)?;
            let utc = u64::try_from(local_to_utc(&zone, local)).map_err(|_| PortError::Invalid)?;
            port.set_clock(utc * 1_000_000)
        });
        self.notice = Line::new();
        let _ = self.notice.write_str(match r {
            Ok(()) => "The clock is set.",
            Err(PortError::Denied) => "Settings may not set the clock.",
            Err(PortError::Invalid) => "That date or time is not accepted: check the year and the zone.",
            Err(PortError::Busy) => "The clock is busy: try again in a moment.",
            Err(_) => "The clock could not be set: the system service did not answer.",
        });
    }

    /// The value shown right of a row.
    pub fn text(&self, row: usize) -> Line {
        let mut l = Line::new();
        let _ = match row {
            0 => write!(l, "{}", self.f[0]),
            1..=4 => {
                let v = self.f[row] as u8;
                l.write_char(char::from(b'0' + v / 10)).and_then(|()| l.write_char(char::from(b'0' + v % 10)))
            }
            5 => l.write_str(ZONES[self.zone].1),
            _ => Ok(()),
        };
        l
    }
}

pub struct TimeScreen<P: TimePort> {
    port: P,
    model: TimeModel,
    ui: State,
}

impl<P: TimePort> TimeScreen<P> {
    pub fn new(mut port: P) -> Self {
        let model = TimeModel::new(&mut port);
        TimeScreen { port, model, ui: State::new() }
    }

    pub fn refocus(&mut self) {
        self.ui.invalidate();
    }

    /// One frame; the page is left when `exit` is true.
    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> (Option<Rect>, bool) {
        let row = (self.ui.focus() != lichen_ui::NONE).then(|| self.ui.focus() as usize).filter(|&i| i < ROWS);
        let mut key = key;
        if let Some(r) = row {
            match key {
                Some(Key::Left) => self.model.nudge(r, -1),
                Some(Key::Right) => self.model.nudge(r, 1),
                Some(Key::Enter) if r == SET_ROW => self.model.apply(&mut self.port),
                Some(Key::Enter) => self.model.nudge(r, 1),
                Some(Key::Up | Key::Down | Key::Back) => self.model.notice = Line::new(),
                _ => {}
            }
            if matches!(key, Some(Key::Left | Key::Right | Key::Enter)) {
                key = None;
            }
        }
        let b = s.bounds();
        let m = &self.model;
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Settings", "Date and time");
            for (i, label) in LABELS.iter().enumerate() {
                let r = Rect::new(MARGIN, 140 + i as i32 * ROW_H, b.w - 2 * MARGIN, ROW_H);
                ui.row(i as u16, r, label, m.text(i).as_str());
            }
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), m.notice(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
        });
        (out.damage, out.back)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        now: Option<u64>,
        zone: &'static str,
        set: Vec<u64>,
        zones: Vec<String>,
        refuse: Option<PortError>,
    }
    impl TimePort for Fake {
        fn now(&mut self) -> Option<u64> {
            self.now
        }
        fn zone(&mut self, out: &mut [u8]) -> usize {
            out[..self.zone.len()].copy_from_slice(self.zone.as_bytes());
            self.zone.len()
        }
        fn set_zone(&mut self, rule: &str) -> Result<(), PortError> {
            self.zones.push(rule.into());
            Ok(())
        }
        fn set_clock(&mut self, utc_us: u64) -> Result<(), PortError> {
            self.refuse.map_or_else(
                || {
                    self.set.push(utc_us);
                    Ok(())
                },
                Err,
            )
        }
    }
    fn fake(now: Option<u64>, zone: &'static str) -> Fake {
        Fake { now, zone, set: vec![], zones: vec![], refuse: None }
    }

    #[test]
    fn every_zone_offered_parses() {
        for (rule, _) in ZONES {
            assert!(Zone::parse(rule).is_ok(), "{rule}");
        }
    }

    #[test]
    fn the_page_starts_at_the_local_time_of_the_clock() {
        // 2026-12-20 13:05 UTC is 14:05 in Amsterdam
        let mut p = fake(Some(1_797_771_900_000_000), ZONES[2].0);
        let m = TimeModel::new(&mut p);
        assert_eq!([m.value(0), m.value(1), m.value(2), m.value(3), m.value(4)], [2026, 12, 20, 14, 5]);
        assert_eq!(m.zone_index(), 2);
        let m = TimeModel::new(&mut fake(None, ""));
        assert_eq!((m.value(0), m.zone_index()), (2026, 0), "no clock: a fallback date, UTC");
    }

    #[test]
    fn fields_wrap_and_the_day_follows_the_month() {
        let mut m = TimeModel::new(&mut fake(None, ""));
        m.nudge(1, 1); // December wraps to January
        assert_eq!(m.value(1), 1);
        m.nudge(2, -1); // day 20 -> 19
        for _ in 0..19 {
            m.nudge(2, 1);
        }
        assert_eq!(m.value(2), 7, "wraps past the 31st of January to the 1st and on");
        for _ in 0..7 {
            m.nudge(2, -1);
        }
        assert_eq!(m.value(2), 31);
        m.nudge(1, 1); // February has no 31st
        assert_eq!(m.value(2), 28);
        m.nudge(3, 24);
        m.nudge(4, -1);
        assert_eq!((m.value(3), m.value(4)), (12, 59));
    }

    #[test]
    fn apply_sets_the_zone_then_the_clock_in_utc() {
        let mut p = fake(Some(1_797_771_900_000_000), ZONES[2].0);
        let mut m = TimeModel::new(&mut p);
        m.apply(&mut p);
        assert_eq!(p.zones, [ZONES[2].0]);
        assert_eq!(p.set, [1_797_771_900_000_000], "14:05 Amsterdam is 13:05 UTC");
        assert_eq!(m.notice(), "The clock is set.");
    }

    #[test]
    fn summer_time_is_found_from_the_local_time() {
        let z = Zone::parse(ZONES[2].0).unwrap();
        let local = DateTime { year: 2026, month: 7, day: 1, hour: 12, minute: 0, second: 0, micro: 0 };
        let l = local.to_unix_secs().unwrap();
        assert_eq!(local_to_utc(&z, l), l - 7200);
        let winter = DateTime { month: 1, ..local }.to_unix_secs().unwrap();
        assert_eq!(local_to_utc(&z, winter), winter - 3600);
    }

    #[test]
    fn a_refusal_says_why_and_the_page_stays() {
        let mut p = fake(None, "");
        p.refuse = Some(PortError::Denied);
        let mut m = TimeModel::new(&mut p);
        m.apply(&mut p);
        assert_eq!(m.notice(), "Settings may not set the clock.");
        m.nudge(0, 1);
        assert_eq!(m.notice(), "", "a key ends the notice");
    }
}
