//! Calendar dates from Unix time (proleptic Gregorian, UTC), without tables or allocation. The day arithmetic is the
//! well-known civil-from-days construction over 400-year eras of 146,097 days.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub year: i32,
    /// 1..=12
    pub month: u8,
    /// 1..=31
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub micro: u32,
}

/// 0 is Sunday.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weekday(pub u8);

impl Weekday {
    pub const NAMES: [&'static str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    pub fn short(self) -> &'static str {
        Self::NAMES[usize::from(self.0 % 7)]
    }
}

pub const fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub const fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 of a valid civil date.
pub const fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
pub const fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y as i32, m, d)
}

/// The weekday of a day count since 1970-01-01 (a Thursday).
pub const fn weekday_of_days(z: i64) -> Weekday {
    Weekday((z + 4).rem_euclid(7) as u8)
}

impl DateTime {
    pub fn from_unix_secs(s: i64, micro: u32) -> DateTime {
        let days = s.div_euclid(86_400);
        let rem = s.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        DateTime {
            year,
            month,
            day,
            hour: (rem / 3600) as u8,
            minute: (rem / 60 % 60) as u8,
            second: (rem % 60) as u8,
            micro,
        }
    }

    pub fn from_utc_us(us: u64) -> DateTime {
        DateTime::from_unix_secs((us / 1_000_000) as i64, (us % 1_000_000) as u32)
    }

    /// Whether every field is in range for its month.
    pub fn is_valid(&self) -> bool {
        (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
            && self.micro < 1_000_000
    }

    /// Seconds since the epoch, or None for an impossible date (31 February, hour 24).
    pub fn to_unix_secs(&self) -> Option<i64> {
        self.is_valid().then(|| {
            days_from_civil(self.year, self.month, self.day) * 86_400
                + i64::from(self.hour) * 3600
                + i64::from(self.minute) * 60
                + i64::from(self.second)
        })
    }

    pub fn weekday(&self) -> Weekday {
        weekday_of_days(days_from_civil(self.year, self.month, self.day))
    }

    /// `YYYY-MM-DDTHH:MM:SS` then `Z` for a zero offset or `+HH:MM` / `-HH:MM`; the text lives in `buf`.
    pub fn iso8601<'a>(&self, offset_secs: i32, buf: &'a mut [u8; 25]) -> &'a str {
        let mut w = Writer { buf, n: 0 };
        w.num(self.year.clamp(0, 9999) as u32, 4);
        w.put(b'-');
        w.num(u32::from(self.month), 2);
        w.put(b'-');
        w.num(u32::from(self.day), 2);
        w.put(b'T');
        w.num(u32::from(self.hour), 2);
        w.put(b':');
        w.num(u32::from(self.minute), 2);
        w.put(b':');
        w.num(u32::from(self.second), 2);
        if offset_secs == 0 {
            w.put(b'Z');
        } else {
            w.put(if offset_secs < 0 { b'-' } else { b'+' });
            let m = offset_secs.unsigned_abs() / 60;
            w.num(m / 60, 2);
            w.put(b':');
            w.num(m % 60, 2);
        }
        let n = w.n;
        core::str::from_utf8(&buf[..n]).unwrap_or("")
    }
}

pub(crate) struct Writer<'a> {
    pub buf: &'a mut [u8],
    pub n: usize,
}

impl Writer<'_> {
    pub fn put(&mut self, b: u8) {
        if self.n < self.buf.len() {
            self.buf[self.n] = b;
            self.n += 1;
        }
    }
    /// `v` in decimal, zero padded to `width` digits.
    pub fn num(&mut self, v: u32, width: usize) {
        let mut d = [0u8; 10];
        let (mut x, mut k) = (v, 0);
        loop {
            d[k] = b'0' + (x % 10) as u8;
            x /= 10;
            k += 1;
            if x == 0 {
                break;
            }
        }
        for _ in k..width {
            self.put(b'0');
        }
        for i in (0..k).rev() {
            self.put(d[i]);
        }
    }
    pub fn text(&mut self, s: &str) {
        for b in s.bytes() {
            self.put(b);
        }
    }
}
