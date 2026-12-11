//! The display and keyboard backlights (#736): LEDC low-speed timer 0 at 25 kHz, 8 bits, from the crystal; channel 0 on
//! GPIO15 (display) and channel 1 on GPIO10 (keyboard), both active high. The pins, the timer and the 30 % / 10 % boot
//! levels are v2's `c6/main/backlight.c` (`legacy/v2`, same owner, Apache-2.0); the levels and the 0 / 10..=80 % rule are
//! `lichen_c6_sdio::backlight` (host-tested). Registers and sequence: IDF v6.1 `esp_hal_ledc` (`esp32c6/ledc_ll.h`) and
//! `soc/esp32c6/register/soc/{ledc,pcr,gpio,io_mux}_reg.h`, as a register reference only.
//!
//! A reply states what the hardware shows: after a write this waits two PWM periods (the duty register a read sees
//! changes at the next period start) and reads the channel's current duty back.
use crate::hw;
use lichen_c6_sdio::backlight as lv;
use lichen_c6_sdio::engine::Backlight;

#[inline(always)]
unsafe fn rd(addr: usize) -> u32 {
    // SAFETY: caller passes a 4-byte aligned readable register.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
#[inline(always)]
unsafe fn wr(addr: usize, v: u32) {
    // SAFETY: caller passes a 4-byte aligned writable register.
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

const LEDC: usize = 0x6000_7000;
const CH_STRIDE: usize = 0x14;
const CH_CONF0: usize = 0x0;
const CH_HPOINT: usize = 0x4;
const CH_DUTY: usize = 0x8;
const CH_CONF1: usize = 0xC;
const CH_DUTY_R: usize = 0x10;
const TIMER0_CONF: usize = LEDC + 0xA0;
const PCR_LEDC_CONF: usize = 0x6009_6034;
const PCR_LEDC_SCLK_CONF: usize = 0x6009_6038;
const GPIO: usize = 0x6009_1000;
const GPIO_ENABLE_W1TS: usize = GPIO + 0x24;
const GPIO_FUNC0_OUT_SEL: usize = GPIO + 0x554;
/// Per channel: the gamma RAM write data (+0x100 + 0x10 n), its range address (+0x104) and the entry count (0x180 + 4 n).
const GAMMA_WR: usize = LEDC + 0x100;
const GAMMA_STRIDE: usize = 0x10;
const GAMMA_WR_ADDR: usize = 4;
const GAMMA_CONF: usize = LEDC + 0x180;
const IO_MUX_GPIO0: usize = 0x6009_0004;

const CONF0_SIG_OUT_EN: u32 = 1 << 2;
const CONF0_PARA_UP: u32 = 1 << 4;
const CONF1_DUTY_START: u32 = 1 << 31;
/// Timer 0: duty resolution [4:0], clock divider [22:5] (8 fractional bits), pause 23, reset 24, para_up 26.
const T0_RES: u32 = lv::BITS;
/// 40 MHz / (25 kHz * 2^8) = 6.25, times 256.
const T0_DIV: u32 = 1600;
const T0_PAUSE: u32 = 1 << 23;
const T0_RST: u32 = 1 << 24;
const T0_PARA_UP: u32 = 1 << 26;
const SCLK_XTAL: u32 = 3 << 20;
const SCLK_SEL_MASK: u32 = 3 << 20;
const SCLK_EN: u32 = 1 << 22;
/// GPIO matrix: the LEDC low-speed output signals (channel n is signal n), and the pad's own output-enable register.
const OEN_SEL: u32 = 1 << 9;
/// IO_MUX: function 1 is GPIO (matrix routing), drive strength 2 as the reset default.
const MUX_GPIO_FUNC: u32 = (1 << 12) | (2 << 10);

/// Display on channel 0 / GPIO15, keyboard on channel 1 / GPIO10.
const PINS: [usize; 2] = [15, 10];
/// v2's boot levels: the screen's boost driver is dim, the keyboard LEDs are low.
const BOOT: [u8; 2] = [30, 10];
/// Two PWM periods (40 us each at 25 kHz) in SYSTIMER ticks (16 MHz).
const SETTLE_TICKS: u64 = 2 * 640;

/// 5 us in SYSTIMER ticks: IDF's workaround for the gamma RAM's write-address sync.
const GAMMA_SYNC_TICKS: u64 = 80;

fn delay(ticks: u64) {
    let t0 = hw::systimer();
    while hw::systimer().wrapping_sub(t0) < ticks {}
}

/// Program channel `n`'s gamma RAM as a plain duty write (IDF `ledc_duty_config`: range 0, one range in use, the left-off
/// ranges cleared), so the duty write does not start a fade from whatever the RAM powered up with.
fn plain_gamma(n: usize) {
    let (wr_data, wr_addr) = (GAMMA_WR + n * GAMMA_STRIDE, GAMMA_WR + n * GAMMA_STRIDE + GAMMA_WR_ADDR);
    for (range, word) in lv::gamma_sequence() {
        // SAFETY: the channel's gamma write registers, in IDF's order: address, wait, data, address again, wait.
        unsafe {
            wr(wr_addr, range);
            delay(GAMMA_SYNC_TICKS);
            wr(wr_data, word);
            wr(wr_addr, range);
        }
        delay(GAMMA_SYNC_TICKS);
    }
    // SAFETY: the channel's gamma entry count.
    unsafe { wr(GAMMA_CONF + 4 * n, lv::GAMMA_ENTRIES_IN_USE) };
}

fn ch(n: usize, reg: usize) -> usize {
    LEDC + n * CH_STRIDE + reg
}

fn set_duty(n: usize, duty: u32) {
    // SAFETY: LEDC channel `n`'s duty (4 fractional bits), then the update bits, as IDF's ledc_set_duty/update_duty.
    unsafe {
        wr(ch(n, CH_DUTY), duty << 4);
        wr(ch(n, CH_CONF1), CONF1_DUTY_START);
        wr(ch(n, CH_CONF0), rd(ch(n, CH_CONF0)) | CONF0_SIG_OUT_EN | CONF0_PARA_UP);
    }
}

fn duty_read(n: usize) -> u32 {
    // SAFETY: the channel's current-duty register (read only).
    unsafe { rd(ch(n, CH_DUTY_R)) >> 4 }
}

/// Timer, channels at their boot levels, then the pads: the duty is in place before a pin changes hands, so the
/// backlight never flashes. Runs once, early in `kmain` (the stage left GPIO15 high and GPIO10 off).
pub fn init() {
    // SAFETY: the LEDC block, its clock selection and the two pads, which nothing else uses.
    unsafe {
        // clock on and out of reset: esp_hal::init (#735) gated and reset LEDC just before (PCR_LEDC_CLK_EN bit 0,
        // PCR_LEDC_RST_EN bit 1)
        wr(PCR_LEDC_CONF, (rd(PCR_LEDC_CONF) & !2) | 1);
        wr(PCR_LEDC_SCLK_CONF, (rd(PCR_LEDC_SCLK_CONF) & !SCLK_SEL_MASK) | SCLK_XTAL | SCLK_EN);
        wr(TIMER0_CONF, T0_RES | (T0_DIV << 5) | T0_PAUSE | T0_RST);
        wr(TIMER0_CONF, T0_RES | (T0_DIV << 5) | T0_PAUSE);
        wr(TIMER0_CONF, T0_RES | (T0_DIV << 5)); // resume
        wr(TIMER0_CONF, T0_RES | (T0_DIV << 5) | T0_PARA_UP);
        for (n, level) in BOOT.iter().enumerate() {
            wr(ch(n, CH_CONF0), 0); // timer 0, idle level low
            wr(ch(n, CH_HPOINT), 0);
            plain_gamma(n);
            set_duty(n, lv::duty(*level));
        }
        for (n, pin) in PINS.iter().enumerate() {
            wr(IO_MUX_GPIO0 + 4 * pin, MUX_GPIO_FUNC);
            wr(GPIO_FUNC0_OUT_SEL + 4 * pin, n as u32 | OEN_SEL);
            wr(GPIO_ENABLE_W1TS, 1 << pin);
        }
    }
}

/// The LEDC as the link engine's backlight.
pub struct Ledc;

impl Backlight for Ledc {
    fn apply(&mut self, display: u8, keyboard: u8) -> Option<(u8, u8)> {
        set_duty(0, lv::duty(display));
        set_duty(1, lv::duty(keyboard));
        let t0 = hw::systimer();
        while hw::systimer().wrapping_sub(t0) < SETTLE_TICKS {}
        Some(self.level())
    }

    fn level(&self) -> (u8, u8) {
        (lv::percent(duty_read(0)), lv::percent(duty_read(1)))
    }
}
