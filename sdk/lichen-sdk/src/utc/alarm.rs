//! When an alarm next fires (#883's clock hook): a wall-clock time of day on chosen weekdays in the user's zone, turned into
//! UTC. Pure arithmetic over `civil` and `zone`: a scheduler keeps UTC deadlines and asks again after each one, and asks
//! again when the zone, the clock or the alarm changes.
//!
//! Daylight time: a time that does not exist (the hour skipped in spring) fires at the same moment the skipped hour's end
//! would, i.e. shifted forward by the gap; a time that happens twice (autumn) fires the first time.
use super::civil::{civil_from_days, weekday_of_days};
use super::zone::Zone;

/// 0b0111_1111 is every day; bit 0 is Sunday.
pub const EVERY_DAY: u8 = 0x7F;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alarm {
    pub hour: u8,
    pub minute: u8,
    /// Weekdays it may fire on (bit 0 Sunday .. bit 6 Saturday); 0 means every day.
    pub days: u8,
}

impl Alarm {
    pub fn is_valid(&self) -> bool {
        self.hour < 24 && self.minute < 60 && self.days & 0x80 == 0
    }

    /// The first UTC instant (microseconds) strictly after `after_us` this alarm fires in `zone`, or None for an invalid
    /// alarm.
    pub fn next_after(&self, zone: &Zone, after_us: u64) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        let after = (after_us / 1_000_000) as i64;
        let days = if self.days == 0 { EVERY_DAY } else { self.days };
        // the local date of `after`, a day earlier in case of the zone's offset, and a week and a day on
        let (off, _, _) = zone.offset_at(after);
        let today = (after + i64::from(off)).div_euclid(86_400);
        let tod = i64::from(self.hour) * 3600 + i64::from(self.minute) * 60;
        for d in today - 1..today + 9 {
            if days & (1 << weekday_of_days(d).0) == 0 {
                continue;
            }
            let local = d * 86_400 + tod;
            if let Some(utc) = local_to_utc(zone, local) {
                if utc * 1_000_000 > after_us as i64 {
                    return Some(utc as u64 * 1_000_000);
                }
            }
        }
        None
    }
}

/// The UTC second of a local wall-clock second: the earlier of the instants that show it, or (in a skipped hour) the one
/// the standard offset gives.
fn local_to_utc(zone: &Zone, local: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    let mut offsets = [zone.offset, zone.dst.map_or(zone.offset, |d| d.offset)];
    if offsets[0] == offsets[1] {
        offsets[1] = i32::MAX; // one candidate only
    }
    for off in offsets.into_iter().filter(|&o| o != i32::MAX) {
        let utc = local - i64::from(off);
        if zone.offset_at(utc).0 == off && best.is_none_or(|b| utc < b) {
            best = Some(utc);
        }
    }
    // a skipped local time: shift forward by the gap
    best.or(Some(local - i64::from(zone.offset)))
}

/// The civil date of a UTC instant in `zone`, for showing "next alarm: Sat 07:30".
pub fn local_date(zone: &Zone, utc_secs: i64) -> (i32, u8, u8) {
    let (off, _, _) = zone.offset_at(utc_secs);
    civil_from_days((utc_secs + i64::from(off)).div_euclid(86_400))
}
