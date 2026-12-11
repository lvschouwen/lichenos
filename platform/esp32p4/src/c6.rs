//! The C6's two control lines and how they are driven: GPIO13 is the C6 GPIO9 boot strap (low when EN rises = ROM
//! download mode, high = its own flash), GPIO12 is the C6 EN (reset). Sequences as v2's flasher
//! (esp-serial-flasher `esp32_uart_enter_bootloader`: reset hold 100 ms, boot hold 50 ms).
//!
//! GPIO12 also resets the TCA8418 keyboard chip (#629): every EN pulse here, `enter_rom`, `reset_pulse` and `hold_reset` (not the level-only `release`),
//! resets the keyboard controller too, so its configuration has to be written again afterwards.
use crate::gpio;
use crate::psram::systimer;
use crate::sleep;
use crate::uart;

pub const STRAP_PIN: u32 = 13;
pub const EN_PIN: u32 = 12;
/// EN low long enough for the C6 to reset fully (SERIAL_FLASHER_RESET_HOLD_TIME_MS).
pub const RESET_HOLD_US: u32 = 100_000;
/// The strap stays low this long after EN rises, so the ROM has sampled it (SERIAL_FLASHER_BOOT_HOLD_TIME_MS).
pub const BOOT_HOLD_US: u32 = 50_000;

/// One line change or wait of a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Strap(bool),
    En(bool),
    WaitUs(u32),
}
/// The level-only release (no pulse, no wait): strap high first, then EN high.
pub const RELEASE: [Step; 2] = [Step::Strap(true), Step::En(true)];
/// ROM download mode: strap low, EN low, hold, EN high, hold while the ROM samples, strap high.
pub const ENTER_ROM: [Step; 6] = [
    Step::Strap(false),
    Step::En(false),
    Step::WaitUs(RESET_HOLD_US),
    Step::En(true),
    Step::WaitUs(BOOT_HOLD_US),
    Step::Strap(true),
];
/// A reset that boots the C6 from its own flash: strap high first, then an EN pulse. The C6 samples the strap when EN rises.
/// EN rises through the C6's reset RC after the P4 lets go, so the pad is still low when read straight after the write
/// (#818 bench: `c6.en` read level 0 right after a pulse, 1 after a power-on, which has no edge). The pulse waits this
/// long, far above the RC, before it returns.
pub const EN_SETTLE_US: u32 = 5_000;
pub const RESET_PULSE: [Step; 5] =
    [Step::Strap(true), Step::En(false), Step::WaitUs(RESET_HOLD_US), Step::En(true), Step::WaitUs(EN_SETTLE_US)];
/// Hold the C6 in reset: strap high so the next reset boots normally, EN low and left there.
pub const HOLD_RESET: [Step; 2] = [Step::Strap(true), Step::En(false)];

/// Wait by SYSTIMER so the delay does not move with the CPU clock. A dead timer falls back to a long spin, and a timer
/// that answers but does not advance ends after a bounded number of polls (each poll takes well over 10 ns, so
/// 100 polls per microsecond is more than the wait needs).
fn wait_us(us: u32) {
    match systimer::now_ticks() {
        Some(t0) => {
            let want = us as u64 * systimer::TICKS_PER_US;
            let mut polls = us as u64 * 100 + 1000;
            while polls > 0 && systimer::now_ticks().is_some_and(|t| systimer::elapsed(t0, t) < want) {
                polls -= 1;
            }
        }
        None => uart::spin(us.saturating_mul(400)), // at least a cycle per 1/400 us
    }
}
fn run(steps: &[Step]) {
    // a power-off's hold on EN outlives a wake from deep sleep: every sequence takes the pad back first
    sleep::pad_hold(EN_PIN, false);
    for s in steps {
        match *s {
            Step::Strap(l) => gpio::output(STRAP_PIN, l),
            Step::En(l) => gpio::output(EN_PIN, l),
            Step::WaitUs(us) => wait_us(us),
        }
    }
}

/// Reset the C6 into its ROM download mode (the flasher's sync, the C6 `ROM` log). Blocks about 150 ms. Resets the TCA8418.
pub fn enter_rom() {
    run(&ENTER_ROM);
}
/// Level-only release (prod boot after a power-on only, see `kcore::c6boot`): strap high, then EN high, no pulse and no wait. Use it when the
/// C6 is not running yet (power-on); `reset_pulse` is the one for a running C6.
pub fn release() {
    run(&RELEASE);
}
/// Reset a running C6 so it boots its own flash: strap high, EN pulse. Blocks about 100 ms. Resets the TCA8418.
pub fn reset_pulse() {
    run(&RESET_PULSE);
}
/// Hold the C6 in reset until `release` or `enter_rom`. Resets the TCA8418 and keeps it in reset.
pub fn hold_reset() {
    run(&HOLD_RESET);
}
/// `hold_reset`, with EN held low by the pad itself so it stays through deep sleep (#631): floating, it would rise, boot
/// the C6 and keep the board's load above what the IP5306 cuts at.
pub fn hold_through_sleep() {
    hold_reset();
    sleep::pad_hold(EN_PIN, true);
}
/// ROM `rtc_get_reset_reason(cpu)` (esp32p4.rom.ld: 0x4fc00018), the same call the stage logs.
const ROM_RTC_GET_RESET_REASON: usize = 0x4FC0_0018;
/// The P4's core 0 reset reason (`soc/reset_reasons.h`: 1 power-on), for the C6 start decision (#818).
pub fn p4_reset_reason() -> u32 {
    // SAFETY: a fixed ROM entry point of this chip; it reads the LP reset-cause registers.
    let f: extern "C" fn(u32) -> u32 = unsafe { core::mem::transmute(ROM_RTC_GET_RESET_REASON) };
    f(0)
}
pub fn strap_level() -> bool {
    gpio::level_in(STRAP_PIN)
}
pub fn en_level() -> bool {
    gpio::level_in(EN_PIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The (strap, EN) levels after each line change, to check the order the C6 sees.
    fn trace<const N: usize>(steps: &[Step]) -> [(bool, bool); N] {
        let (mut strap, mut en) = (true, true);
        let mut out = [(true, true); N];
        let mut n = 0;
        for s in steps {
            match *s {
                Step::Strap(l) => strap = l,
                Step::En(l) => en = l,
                Step::WaitUs(_) => continue,
            }
            out[n] = (strap, en);
            n += 1;
        }
        assert_eq!(n, N);
        out
    }

    #[test]
    fn rom_mode_has_the_strap_low_when_en_rises() {
        // EN rises on the step after the strap went low and the reset was held.
        let t = trace::<4>(&ENTER_ROM);
        assert_eq!(t, [(false, true), (false, false), (false, true), (true, true)]);
        let rise = ENTER_ROM.iter().position(|s| *s == Step::En(true)).unwrap();
        assert!(ENTER_ROM[..rise].contains(&Step::Strap(false)));
        // The strap goes back high only after the boot hold.
        assert_eq!(ENTER_ROM[rise + 1], Step::WaitUs(BOOT_HOLD_US));
        assert_eq!(ENTER_ROM[rise + 2], Step::Strap(true));
        assert_eq!(ENTER_ROM[2], Step::WaitUs(RESET_HOLD_US));
    }
    #[test]
    fn reset_pulse_has_the_strap_high_before_and_when_en_rises() {
        let t = trace::<3>(&RESET_PULSE);
        assert_eq!(t, [(true, true), (true, false), (true, true)]);
        assert_eq!(RESET_PULSE[0], Step::Strap(true));
        // The sequence ends with a settle after EN rises, so a read straight after the pulse sees EN high (#818).
        assert_eq!(RESET_PULSE[3], Step::En(true));
        assert_eq!(RESET_PULSE[4], Step::WaitUs(EN_SETTLE_US));
    }
    #[test]
    fn release_is_level_only_as_prod_boot_was() {
        // Byte-for-byte the old order: strap high, EN high, nothing else (no pulse, no wait).
        assert_eq!(RELEASE, [Step::Strap(true), Step::En(true)]);
    }
    #[test]
    fn hold_reset_ends_with_en_low_and_strap_high() {
        assert_eq!(trace::<2>(&HOLD_RESET), [(true, true), (true, false)]);
    }
    #[test]
    fn timings_are_the_flashers() {
        assert_eq!((RESET_HOLD_US, BOOT_HOLD_US), (100_000, 50_000));
        assert_eq!((STRAP_PIN, EN_PIN), (13, 12));
    }
}
