//! HP GPIO (pins 0..31) as plain outputs, via the GPIO matrix and IO_MUX.
use crate::mmio::{modify32, read32, write32};

const GPIO: usize = 0x500E_0000; // DR_REG_GPIO_BASE
const OUT_W1TS: usize = GPIO + 0x08;
const OUT_W1TC: usize = GPIO + 0x0C;
const ENABLE_W1TS: usize = GPIO + 0x24;
const IN: usize = GPIO + 0x3C;
const FUNC_OUT_SEL_CFG: usize = GPIO + 0x558; // + 4 * pin
const IO_MUX: usize = 0x500E_1000; // DR_REG_IO_MUX_BASE; pin n at + 4 + 4 * n
const SIG_GPIO_OUT: u32 = 256; // "simple GPIO output": the pin follows GPIO_OUT
const MCU_SEL_MASK: u32 = 0x7 << 12;
const MCU_SEL_GPIO: u32 = 1 << 12;
const FUN_IE: u32 = 1 << 9;

fn check_pin(pin: u32) {
    assert!(pin < 32, "gpio: only pins 0..31 are in the first register bank");
}

/// Make `pin` a push-pull output at `level`, with the input path on so `level_in` reads the pad back.
/// The level is latched before the output is enabled, so the pad never glitches through the other level.
pub fn output(pin: u32, level: bool) {
    check_pin(pin);
    // SAFETY: GPIO matrix / IO_MUX / GPIO registers of this chip for a valid pin; this is the pin's whole setup.
    unsafe {
        write32(if level { OUT_W1TS } else { OUT_W1TC }, 1 << pin);
        write32(FUNC_OUT_SEL_CFG + 4 * pin as usize, SIG_GPIO_OUT);
        modify32(IO_MUX + 4 + 4 * pin as usize, MCU_SEL_MASK, MCU_SEL_GPIO | FUN_IE);
        write32(ENABLE_W1TS, 1 << pin);
    }
}
/// The level on the pad (needs the input path on, which `output` does).
pub fn level_in(pin: u32) -> bool {
    check_pin(pin);
    // SAFETY: GPIO_IN, a read without side effects.
    let v = unsafe { read32(IN) };
    v & (1 << pin) != 0
}

/// The dedicated-GPIO ("CORE_GPIO") signals of the GPIO matrix (gpio_sig_map.h): outputs 214-241
/// (CORE_GPIO_OUT_PAD_OUT0-27), inputs 214-245 (CORE_GPIO_IN_PAD_IN0-31). U-mode can read and write the bundle CSRs
/// 0x803 and 0x805 (#609 row 5), so the kernel never routes a pad to or from them: `core_gpio_routes` is the boot
/// assertion (#622).
pub const CORE_GPIO_OUT: core::ops::RangeInclusive<u32> = 214..=241;
pub const CORE_GPIO_IN: core::ops::RangeInclusive<u32> = 214..=245;
/// SOC_GPIO_PIN_COUNT.
pub const PADS: usize = 55;
// Signal n's GPIO_FUNCn_IN_SEL_CFG_REG is at + 4 * n (FUNC1 = GPIO + 0x15C, FUNC214 = GPIO + 0x4B0; there is no FUNC0).
const FUNC_IN_SEL_CFG: usize = GPIO + 0x158;
const IN_SEL_MASK: u32 = 0x3F;
/// GPIO_MATRIX_CONST_ZERO_INPUT / CONST_ONE_INPUT: an input tied to a constant reads no pad.
const IN_CONST: [u32; 2] = [0x3E, 0x3F];

/// Pads whose output follows a CORE_GPIO signal (bit n = pad n), and CORE_GPIO inputs fed by anything but a constant
/// (bit n = signal 214 + n). Fail closed: an input select that names a pad counts whether or not bit 7 (through the
/// matrix) is set, since the reset value is a constant and nothing in Lichen writes these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreGpioRoutes {
    pub out_pads: u64,
    pub in_sigs: u32,
}
impl CoreGpioRoutes {
    pub fn none(&self) -> bool {
        self.out_pads == 0 && self.in_sigs == 0
    }
}

/// Judge the matrix from its words: `out_sel(pad)` = GPIO_FUNCn_OUT_SEL_CFG_REG, `in_sel(sig)` =
/// GPIO_FUNCm_IN_SEL_CFG_REG.
pub fn core_gpio_routes(out_sel: impl Fn(usize) -> u32, in_sel: impl Fn(u32) -> u32) -> CoreGpioRoutes {
    let mut r = CoreGpioRoutes { out_pads: 0, in_sigs: 0 };
    for pad in 0..PADS {
        if CORE_GPIO_OUT.contains(&(out_sel(pad) & 0x1FF)) {
            r.out_pads |= 1 << pad;
        }
    }
    for sig in CORE_GPIO_IN {
        if !IN_CONST.contains(&(in_sel(sig) & IN_SEL_MASK)) {
            r.in_sigs |= 1 << (sig - CORE_GPIO_IN.start());
        }
    }
    r
}

/// Read the GPIO matrix and judge it (`core_gpio_routes`). A one-time check at boot (review-622 A9): it holds because
/// nothing writes the matrix after it yet. The pin drivers (#659 and later) get a matrix-write API that refuses
/// signals 214-245 instead; `output` above only ever selects SIG_GPIO_OUT (256).
pub fn scan_core_gpio() -> CoreGpioRoutes {
    // SAFETY: GPIO matrix configuration registers of this chip (55 output and 32 input words); reads have no side
    // effects.
    core_gpio_routes(
        |pad| unsafe { read32(FUNC_OUT_SEL_CFG + 4 * pad) },
        |sig| unsafe { read32(FUNC_IN_SEL_CFG + 4 * sig as usize) },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_match_the_v1_headers() {
        assert_eq!(FUNC_IN_SEL_CFG + 4, 0x500E_015C); // GPIO_FUNC1_IN_SEL_CFG_REG
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 214, 0x500E_04B0); // GPIO_FUNC214_IN_SEL_CFG_REG
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 245, 0x500E_052C); // GPIO_FUNC245_IN_SEL_CFG_REG
        assert_eq!(FUNC_OUT_SEL_CFG + 4 * 54, 0x500E_0630); // GPIO_FUNC54_OUT_SEL_CFG_REG
    }

    #[test]
    fn reset_state_routes_nothing() {
        // Reset values: OUT_SEL 256 (simple GPIO output), IN_SEL 62 (constant low), bit 7 clear.
        assert!(core_gpio_routes(|_| 256, |_| 62).none());
        assert!(core_gpio_routes(|_| 213 | 1 << 9, |_| 0x3F | 0x80).none());
    }

    #[test]
    fn any_core_gpio_output_or_input_is_found() {
        let r = core_gpio_routes(|p| if p == 54 { 241 } else { 256 }, |_| 62);
        assert_eq!(r, CoreGpioRoutes { out_pads: 1 << 54, in_sigs: 0 });
        let r = core_gpio_routes(|p| if p == 3 { 214 | 1 << 10 } else { 242 }, |_| 62);
        assert_eq!(r.out_pads, 1 << 3); // 242 is PARLIO_TX_CS / CORE_GPIO_IN28 only, not an output of the bundle
        let r = core_gpio_routes(|_| 256, |s| if s == 245 { 5 } else { 62 });
        assert_eq!(r.in_sigs, 1 << 31);
        // Bit 7 clear (IO_MUX bypass) still counts: fail closed.
        let r = core_gpio_routes(|_| 256, |s| if s == 214 { 7 } else { 0x3E | 0x80 });
        assert_eq!(r.in_sigs, 1);
    }
}
