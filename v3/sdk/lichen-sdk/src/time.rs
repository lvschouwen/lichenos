//! Time: the monotonic clock, sleeping and deadlines. Durations are `core::time::Duration`; the clock is TIME_MONO
//! (microseconds since boot), which does not wrap in any lifetime of the badge.
use crate::os::{Error, Os, Result, Sys};
use core::time::Duration;

/// A point on the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(pub u64);

impl Instant {
    pub const fn as_micros(self) -> u64 {
        self.0
    }
    /// `self - earlier`, zero when `earlier` is later.
    pub fn duration_since(self, earlier: Instant) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }
    /// `self + d`, saturating.
    pub fn after(self, d: Duration) -> Instant {
        Instant(self.0.saturating_add(micros(d)))
    }
}

/// `d` in microseconds, saturating at u64::MAX.
pub fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// The clock of one kernel handle (`Sys` for the real one).
#[derive(Clone, Copy, Debug)]
pub struct Clock<O: Os = Sys>(pub O);

impl<O: Os> Clock<O> {
    pub fn now(&self) -> Result<Instant> {
        self.0.time_mono().map(Instant)
    }
    /// Sleeps at least `d`. SLEEP takes u32 microseconds (about 71 minutes), so a longer sleep is several calls.
    pub fn sleep(&self, d: Duration) -> Result<()> {
        let mut left = micros(d);
        while left > 0 {
            let step = left.min(u32::MAX as u64);
            self.0.sleep_us(step as u32)?;
            left -= step;
        }
        Ok(())
    }
    /// Sleeps until `t`; returns at once when it has passed.
    pub fn sleep_until(&self, t: Instant) -> Result<()> {
        let now = self.now()?;
        self.sleep(t.duration_since(now))
    }
}

pub fn now() -> Result<Instant> {
    Clock(Sys).now()
}
pub fn sleep(d: Duration) -> Result<()> {
    Clock(Sys).sleep(d)
}

/// What a kernel without the TIME group answers is ENOSYS; callers that can live without a clock check this.
pub fn unavailable(e: Error) -> bool {
    e == Error::NOSYS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::sys;
    use crate::mock::MockOs;

    #[test]
    fn the_clock_is_the_kernels_64_bit_time() {
        let os = MockOs::new();
        os.advance(0x1_0000_0005);
        assert_eq!(Clock(&os).now(), Ok(Instant(0x1_0000_0005)));
    }

    #[test]
    fn a_long_sleep_is_several_calls_and_advances_the_clock() {
        let os = MockOs::new();
        let c = Clock(&os);
        let d = Duration::from_micros(u32::MAX as u64 * 2 + 10);
        c.sleep(d).unwrap();
        assert_eq!(c.now().unwrap().as_micros(), d.as_micros() as u64);
        let sleeps = || os.syscalls().iter().filter(|&&n| n == sys::SLEEP).count();
        assert_eq!(sleeps(), 3);
        c.sleep_until(Instant(5)).unwrap(); // in the past: no call
        assert_eq!(sleeps(), 3);
    }

    #[test]
    fn instants_saturate() {
        assert_eq!(Instant(5).duration_since(Instant(9)), Duration::ZERO);
        assert_eq!(Instant(u64::MAX - 1).after(Duration::from_secs(1)), Instant(u64::MAX));
        assert_eq!(micros(Duration::MAX), u64::MAX);
    }

    #[test]
    fn host_sys_has_no_clock() {
        assert!(unavailable(now().unwrap_err()));
    }
}
