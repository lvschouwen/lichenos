//! HP GPIO (pins 0..54, both register banks) through the GPIO matrix and IO_MUX: plain outputs, peripheral output and
//! input routing, input enable, pulls and drive strength. Register addresses are from the v1.0 headers
//! (`soc/esp32p4/register/hw_ver1/soc/gpio_reg.h`, `io_mux_reg.h`), signal numbers from `soc/gpio_sig_map.h` (IDF 6.1).
use crate::mmio::{modify32, read32, write32};

const GPIO: usize = 0x500E_0000; // DR_REG_GPIO_BASE
                                 // Two banks: pins 0..31 in the first register, 32..54 in the second (gpio_reg.h: GPIO_OUT_W1TS_REG +0x08 /
                                 // GPIO_OUT1_W1TS_REG +0x14, W1TC +0x0C / +0x18, GPIO_ENABLE_W1TS_REG +0x24 / ENABLE1 +0x30, W1TC +0x28 / +0x34,
                                 // GPIO_IN_REG +0x3C / GPIO_IN1_REG +0x40).
const OUT_W1TS: [usize; 2] = [GPIO + 0x08, GPIO + 0x14];
const OUT_W1TC: [usize; 2] = [GPIO + 0x0C, GPIO + 0x18];
const ENABLE_W1TS: [usize; 2] = [GPIO + 0x24, GPIO + 0x30];
const ENABLE_W1TC: [usize; 2] = [GPIO + 0x28, GPIO + 0x34];
const IN: [usize; 2] = [GPIO + 0x3C, GPIO + 0x40];
const FUNC_OUT_SEL_CFG: usize = GPIO + 0x558; // + 4 * pin (GPIO_FUNC0_OUT_SEL_CFG_REG)
const IO_MUX: usize = 0x500E_1000; // DR_REG_IO_MUX_BASE; pin n at + 4 + 4 * n (PERIPHS_IO_MUX_U_PAD_GPIO0 = +0x4, GPIO54 = +0xDC)
const SIG_GPIO_OUT: u32 = 256; // "simple GPIO output": the pin follows GPIO_OUT
                               // FUNCn_OUT_SEL_CFG: OUT_SEL [8:0], OUT_INV_SEL bit 9, OEN_SEL bit 10 (1: GPIO_ENABLE, 0: the peripheral), OEN_INV_SEL bit 11.
const OUT_SEL_MASK: u32 = 0x1FF;
const OUT_INV: u32 = 1 << 9;
const OEN_FROM_GPIO: u32 = 1 << 10;
// IO_MUX pad word: FUN_PD bit 7, FUN_PU bit 8, FUN_IE bit 9, FUN_DRV [11:10], MCU_SEL [14:12] (1 = GPIO function).
const FUN_PD: u32 = 1 << 7;
const FUN_PU: u32 = 1 << 8;
const FUN_IE: u32 = 1 << 9;
const FUN_DRV_MASK: u32 = 0x3 << 10;
const MCU_SEL_MASK: u32 = 0x7 << 12;
const MCU_SEL_GPIO: u32 = 1 << 12;
/// SOC_GPIO_PIN_COUNT.
pub const PADS: usize = 55;

fn check_pin(pin: u32) {
    assert!((pin as usize) < PADS, "gpio: pins are 0..54");
}

/// (bank, bit mask) of `pin`. Panics for a pin that does not exist.
pub const fn bank_bit(pin: u32) -> (usize, u32) {
    assert!((pin as usize) < PADS, "gpio: pins are 0..54");
    if pin < 32 {
        (0, 1 << pin)
    } else {
        (1, 1 << (pin - 32))
    }
}

/// USB_SERIAL_JTAG_CONF0_REG (`usb_serial_jtag_reg.h`), USB_PAD_ENABLE: 1 after a reset.
const USJ_CONF0: usize = 0x500D_2018;
const USJ_PAD_ENABLE: u32 = 1 << 14;
/// PAD_PULL_OVERRIDE (0 after a reset): the four pull bits after it count. DP_PULLUP (1 after a reset): the pull-up on D+.
const USJ_PULL_OVERRIDE: u32 = 1 << 8;
const USJ_DP_PULLUP: u32 = 1 << 9;
/// Whether `pin` is a pad of the USB-Serial-JTAG port: D- on 24, D+ on 25 (`soc/usb_pins.h`). The other internal port, on 26
/// and 27 (USB_WRAP), leaves its pads alone after a reset, and nothing here switches it on.
pub const fn usj_pad(pin: u32) -> bool {
    matches!(pin, 24 | 25)
}
/// Take `pin` from the USB-Serial-JTAG port, which otherwise goes on driving and pulling it whatever the IO_MUX selects (IDF
/// `gpio_ll_func_sel`). The console is UART0, so nobody uses that port. Every function that gives a pad a use calls this.
fn take_from_usb(pin: u32) {
    if usj_pad(pin) {
        let (clear, set) = usj_release(pin);
        // SAFETY: the port's own configuration register, only the bits of its two pads, read-modify-write; its bus clock is
        // on after a reset and never switched off. Core 0 sets up pads, outside any trap handler.
        unsafe { modify32(USJ_CONF0, clear, set) };
    }
}
/// The bits of CONF0 to clear and to set so that the port lets go of `pin`, one of its two. D+ also has a pull-up of the
/// port's, which stays on without its pad function (IDF `gpio_ll_pullup_dis`).
const fn usj_release(pin: u32) -> (u32, u32) {
    match pin {
        25 => (USJ_PAD_ENABLE | USJ_DP_PULLUP, USJ_PULL_OVERRIDE),
        _ => (USJ_PAD_ENABLE, 0),
    }
}
/// The USB-Serial-JTAG port still has its two pads.
pub fn usj_holds_pads() -> bool {
    // SAFETY: as above, a read without side effects.
    unsafe { read32(USJ_CONF0) & USJ_PAD_ENABLE != 0 }
}

/// Make `pin` a push-pull output at `level`, with the input path on so `level_in` reads the pad back.
/// The level is latched before the output is enabled, so the pad never glitches through the other level.
pub fn output(pin: u32, level: bool) {
    check_pin(pin);
    let (bank, bit) = bank_bit(pin);
    take_from_usb(pin);
    // SAFETY: GPIO matrix / IO_MUX / GPIO registers of this chip for a valid pin; this is the pin's whole setup.
    unsafe {
        write32(if level { OUT_W1TS[bank] } else { OUT_W1TC[bank] }, bit);
        write32(FUNC_OUT_SEL_CFG + 4 * pin as usize, SIG_GPIO_OUT);
        modify32(IO_MUX + 4 + 4 * pin as usize, MCU_SEL_MASK, MCU_SEL_GPIO | FUN_IE);
        write32(ENABLE_W1TS[bank], bit);
    }
}
/// The level on the pad (needs the input path on, which `output` does).
pub fn level_in(pin: u32) -> bool {
    check_pin(pin);
    let (bank, bit) = bank_bit(pin);
    // SAFETY: GPIO_IN / GPIO_IN1, a read without side effects.
    let v = unsafe { read32(IN[bank]) };
    v & bit != 0
}
/// Stop driving `pin` (the pad floats or follows its pull).
pub fn output_disable(pin: u32) {
    check_pin(pin);
    let (bank, bit) = bank_bit(pin);
    // SAFETY: GPIO_ENABLE_W1TC of this pin's bank, a write-1-to-clear of one bit.
    unsafe { write32(ENABLE_W1TC[bank], bit) };
}

/// Internal resistor on a pad (FUN_PU / FUN_PD).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull {
    None,
    Up,
    Down,
}
/// Drive strength (FUN_DRV, 0 weakest .. 3 strongest; IDF's default is 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drive {
    Cap0 = 0,
    Cap1 = 1,
    Cap2 = 2,
    Cap3 = 3,
}
/// A pad's IO_MUX setup for the GPIO matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pad {
    pub input: bool,
    pub pull: Pull,
    pub drive: Drive,
}
/// The IO_MUX word for `p`, from the pad's `old` word: the function select goes to GPIO (function 1, which is what the
/// matrix needs) and the other bits stay.
pub const fn pad_word(old: u32, p: Pad) -> u32 {
    let mut w = old & !(MCU_SEL_MASK | FUN_IE | FUN_PU | FUN_PD | FUN_DRV_MASK);
    w |= MCU_SEL_GPIO | ((p.drive as u32) << 10);
    if p.input {
        w |= FUN_IE;
    }
    match p.pull {
        Pull::None => {}
        Pull::Up => w |= FUN_PU,
        Pull::Down => w |= FUN_PD,
    }
    w
}
/// Set a pad's function, input enable, pull and drive strength.
pub fn configure_pad(pin: u32, p: Pad) -> Result<(), RouteError> {
    routable(pin)?;
    take_from_usb(pin);
    let addr = IO_MUX + 4 + 4 * pin as usize;
    // SAFETY: the IO_MUX word of a valid, non-reserved pad; read-modify-write of this pad only.
    unsafe { write32(addr, pad_word(read32(addr), p)) };
    Ok(())
}

/// The IO_MUX word for `p` on the pad's own IO_MUX function `func` (0..=7, a peripheral wired to this pad without the
/// matrix: SDMMC slot 0 is function 0 on pads 39..48), from the pad's `old` word; the other bits stay.
pub const fn iomux_word(old: u32, func: u32, p: Pad) -> u32 {
    let w = pad_word(old, p) & !MCU_SEL_MASK;
    w | (func & 7) << 12
}
/// Put a pad on its IO_MUX function `func` with input enable, pull and drive strength (IDF `gpio_iomux_output` plus
/// `configure_pin_iomux`'s pad settings).
pub fn configure_iomux(pin: u32, func: u32, p: Pad) -> Result<(), RouteError> {
    routable(pin)?;
    if func > 7 {
        return Err(RouteError::Signal);
    }
    take_from_usb(pin);
    let addr = IO_MUX + 4 + 4 * pin as usize;
    // SAFETY: the IO_MUX word of a valid, non-reserved pad; read-modify-write of this pad only.
    unsafe { write32(addr, iomux_word(read32(addr), func, p)) };
    Ok(())
}

/// Pads the matrix API never routes: UART0 console TX/RX (37, 38) and the C6 EN / strap (12, 13).
pub const RESERVED_PINS: [u32; 4] = [12, 13, 37, 38];
const fn reserved(pin: u32) -> bool {
    let mut i = 0;
    while i < RESERVED_PINS.len() {
        if RESERVED_PINS[i] == pin {
            return true;
        }
        i += 1;
    }
    false
}
/// Pin check for the routing API: exists and is not the kernel's.
pub const fn routable(pin: u32) -> Result<(), RouteError> {
    if pin as usize >= PADS {
        Err(RouteError::Pin)
    } else if reserved(pin) {
        Err(RouteError::Reserved)
    } else {
        Ok(())
    }
}

/// Why a routing request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteError {
    /// No such pad (0..54).
    Pin,
    /// A signal number outside what the matrix has for this direction.
    Signal,
    /// A pad the kernel owns: the console (37, 38) and the C6 EN / boot strap (12, 13, driven only by `c6.rs`). The PSRAM
    /// and flash interfaces are dedicated pads outside the matrix.
    Reserved,
    /// A CORE_GPIO signal: U-mode owns that bundle (#609, #622), the kernel never routes a pad to or from it.
    CoreGpio,
}
/// Where a pad's output enable comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oen {
    /// The peripheral decides (UART TX, SPI MOSI, ...).
    Peripheral,
    /// GPIO_ENABLE: the pad drives while the bit is set (`route_output` sets it).
    Gpio,
}
/// FUNCn_OUT_SEL_CFG word for routing output `signal` to a pad. Signal 256 (the plain GPIO output) is `output`'s.
pub const fn out_sel_word(signal: u32, oen: Oen, invert: bool) -> Result<u32, RouteError> {
    if signal >= 256 {
        return Err(RouteError::Signal);
    }
    if signal >= *CORE_GPIO_OUT.start() && signal <= *CORE_GPIO_OUT.end() {
        return Err(RouteError::CoreGpio);
    }
    let mut w = signal & OUT_SEL_MASK;
    if invert {
        w |= OUT_INV;
    }
    if matches!(oen, Oen::Gpio) {
        w |= OEN_FROM_GPIO;
    }
    Ok(w)
}
/// FUNCm_IN_SEL_CFG word for feeding input `signal` from `pin` through the matrix: pad [5:0], IN_INV_SEL bit 6,
/// SIG_IN_SEL bit 7 (1 = through the matrix, not the IO_MUX bypass).
pub const fn in_sel_word(signal: u32, pin: u32, invert: bool) -> Result<u32, RouteError> {
    if signal == 0 || signal > 255 {
        return Err(RouteError::Signal);
    }
    if signal >= *CORE_GPIO_IN.start() && signal <= *CORE_GPIO_IN.end() {
        return Err(RouteError::CoreGpio);
    }
    if let Err(e) = routable(pin) {
        return Err(e);
    }
    Ok(pin | (1 << 7) | if invert { 1 << 6 } else { 0 })
}
/// Route peripheral output `signal` to `pin`. The pad becomes a GPIO-function pad with the input path left as it was;
/// with `Oen::Gpio` the pad's GPIO_ENABLE bit is set as well.
pub fn route_output(pin: u32, signal: u32, oen: Oen, invert: bool) -> Result<(), RouteError> {
    routable(pin)?;
    let word = out_sel_word(signal, oen, invert)?;
    let (bank, bit) = bank_bit(pin);
    let mux = IO_MUX + 4 + 4 * pin as usize;
    take_from_usb(pin);
    // SAFETY: matrix, IO_MUX and GPIO_ENABLE registers of a valid pin; the signal passed the CORE_GPIO check.
    unsafe {
        write32(FUNC_OUT_SEL_CFG + 4 * pin as usize, word);
        modify32(mux, MCU_SEL_MASK, MCU_SEL_GPIO);
        if matches!(oen, Oen::Gpio) {
            write32(ENABLE_W1TS[bank], bit);
        }
    }
    Ok(())
}
/// Feed peripheral input `signal` from `pin` through the matrix; the pad's input path is switched on.
pub fn route_input(pin: u32, signal: u32, invert: bool) -> Result<(), RouteError> {
    let word = in_sel_word(signal, pin, invert)?;
    let mux = IO_MUX + 4 + 4 * pin as usize;
    take_from_usb(pin);
    // SAFETY: matrix and IO_MUX registers of a valid pin and a signal that passed the CORE_GPIO check.
    unsafe {
        modify32(mux, MCU_SEL_MASK, MCU_SEL_GPIO | FUN_IE);
        write32(FUNC_IN_SEL_CFG + 4 * signal as usize, word);
    }
    Ok(())
}

/// FUNCm_IN_SEL_CFG word that ties input `signal` to a constant level: IN_SEL = GPIO_MATRIX_CONST_ONE_INPUT (0x3F) or
/// CONST_ZERO_INPUT (0x3E) (soc/gpio_pins.h), SIG_IN_SEL bit 7 (through the matrix), no inversion. The same signal
/// checks as `in_sel_word`; no pad is named, so there is no pad to refuse.
pub const fn tie_word(signal: u32, level: bool) -> Result<u32, RouteError> {
    if signal == 0 || signal > 255 {
        return Err(RouteError::Signal);
    }
    if signal >= *CORE_GPIO_IN.start() && signal <= *CORE_GPIO_IN.end() {
        return Err(RouteError::CoreGpio);
    }
    Ok(IN_CONST[level as usize] | (1 << 7))
}
/// Tie peripheral input `signal` to a constant level (IDF `esp_rom_gpio_connect_in_signal(GPIO_MATRIX_CONST_*_INPUT,
/// ..)`): the SDMMC's card-detect, write-protect and card-interrupt inputs of a slot without those lines (#722).
/// Writes only the signal's FUNCm_IN_SEL_CFG word: no pad, no IO_MUX, no GPIO_ENABLE.
pub fn tie_input(signal: u32, level: bool) -> Result<(), RouteError> {
    let word = tie_word(signal, level)?;
    // SAFETY: the input-select word of a signal that passed the range and CORE_GPIO checks; nothing else is written.
    unsafe { write32(FUNC_IN_SEL_CFG + 4 * signal as usize, word) };
    Ok(())
}

// The pad interrupt (#628, gpio_reg.h hw_ver1): GPIO_PINn_REG at +0x74 + 4 * n holds INT_TYPE [9:7] and INT_ENA
// [17:13]; bit 13 feeds interrupt source GPIO_INTR0 (IDF `GPIO_LL_INTR0_ENA`). GPIO_STATUS (+0x44 / STATUS1 +0x50)
// latches the pins' interrupt status, W1TC (+0x4C / +0x58) clears it, GPIO_INTR_0 (+0x5C / INTR1_0 +0x60) is the
// status as GPIO_INTR0 sees it (masked by INT_ENA bit 13). All pins share the one source: its owner demultiplexes.
const PIN_REG: usize = GPIO + 0x74;
const STATUS_W1TC: [usize; 2] = [GPIO + 0x4C, GPIO + 0x58];
const INTR0: [usize; 2] = [GPIO + 0x5C, GPIO + 0x60];
const INT_TYPE_SHIFT: u32 = 7;
const INT_TYPE_MASK: u32 = 0x7 << INT_TYPE_SHIFT;
const INT_ENA_MASK: u32 = 0x1F << 13;
const INT_ENA_INTR0: u32 = 1 << 13;

/// What makes a pad raise its interrupt (INT_TYPE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntType {
    Off = 0,
    Rising = 1,
    Falling = 2,
    AnyEdge = 3,
    Low = 4,
    High = 5,
}
/// GPIO_PINn word for `t` from the pin's `old` word: GPIO_INTR0 only (or nothing for `Off`), the other fields kept.
pub const fn pin_int_word(old: u32, t: IntType) -> u32 {
    let w = old & !(INT_TYPE_MASK | INT_ENA_MASK);
    match t {
        IntType::Off => w,
        _ => w | ((t as u32) << INT_TYPE_SHIFT) | INT_ENA_INTR0,
    }
}
/// Make `pin` raise GPIO_INTR0 on `t` (`Off`: never). Its stale status is cleared first, so only an event from now on
/// counts. The pad's input path must be on (`configure_pad` with `input`).
pub fn set_irq(pin: u32, t: IntType) -> Result<(), RouteError> {
    routable(pin)?;
    irq_clear(pin);
    let a = PIN_REG + 4 * pin as usize;
    // SAFETY: GPIO_PINn of a valid, non-reserved pin; read-modify-write of its interrupt fields only.
    unsafe { write32(a, pin_int_word(read32(a), t)) };
    Ok(())
}
/// GPIO_PINn PAD_DRIVER (bit 2): the pad pulls low only and lets go for a high, as an I2C line needs.
const PAD_DRIVER: u32 = 1 << 2;
/// Open drain on or off for `pin` (IDF `GPIO_MODE_INPUT_OUTPUT_OD`); its interrupt fields stay.
pub fn open_drain(pin: u32, on: bool) -> Result<(), RouteError> {
    routable(pin)?;
    let a = PIN_REG + 4 * pin as usize;
    // SAFETY: GPIO_PINn of a valid, non-reserved pad; read-modify-write of the PAD_DRIVER bit only.
    unsafe { modify32(a, PAD_DRIVER, if on { PAD_DRIVER } else { 0 }) };
    Ok(())
}
/// `pin` has an interrupt pending on GPIO_INTR0.
pub fn irq_pending(pin: u32) -> bool {
    let (bank, bit) = bank_bit(pin);
    // SAFETY: GPIO_INTR_0 / GPIO_INTR1_0, a read without side effects.
    unsafe { read32(INTR0[bank]) & bit != 0 }
}
/// Clear `pin`'s interrupt status (the GPIO_INTR0 level drops once no enabled pin has one).
pub fn irq_clear(pin: u32) {
    let (bank, bit) = bank_bit(pin);
    // SAFETY: GPIO_STATUS_W1TC / STATUS1_W1TC, write-1-to-clear of one pin's status bit.
    unsafe { write32(STATUS_W1TC[bank], bit) };
}
/// A pad's raw IO_MUX word, to put it back after a bench row (`set_pad_raw`).
pub fn pad_raw(pin: u32) -> Result<u32, RouteError> {
    routable(pin)?;
    // SAFETY: the IO_MUX word of a valid pad, a read without side effects.
    Ok(unsafe { read32(IO_MUX + 4 + 4 * pin as usize) })
}
pub fn set_pad_raw(pin: u32, w: u32) -> Result<(), RouteError> {
    routable(pin)?;
    // SAFETY: the IO_MUX word of a valid, non-reserved pad, written back with a value read from it.
    unsafe { write32(IO_MUX + 4 + 4 * pin as usize, w) };
    Ok(())
}

/// Matrix signal numbers (soc/gpio_sig_map.h, ESP32-P4), pinned by the tests below.
pub mod sig {
    /// UART1_TXD_PAD_OUT_IDX / UART1_RXD_PAD_IN_IDX.
    pub const U1TXD_OUT: u32 = 13;
    pub const U1RXD_IN: u32 = 13;
    /// I2C0_SCL_PAD_OUT_IDX / _IN_IDX and I2C0_SDA_* (gpio_sig_map.h): the controller's open-drain lines.
    pub const I2C0_SCL: u32 = 68;
    pub const I2C0_SDA: u32 = 69;
    /// SDMMC slot 1 goes through the matrix; the header names its signals SD_CARD_C*_2 (slot 0 is IO_MUX only, pads 39..48).
    /// Out and in numbers are equal: SD_CARD_CCLK_2_PAD_OUT_IDX, SD_CARD_CCMD_2_PAD_{IN,OUT}_IDX, SD_CARD_CDATA<n>_2_PAD_{IN,OUT}_IDX.
    pub const SD1_CCLK_OUT: u32 = 0;
    pub const SD1_CCMD: u32 = 1;
    /// SD_CARD_CDATA0..7_2 (0..=7).
    pub const fn sd1_data(n: u32) -> u32 {
        assert!(n < 8);
        2 + n
    }
    /// SD_CARD_DETECT_N_1 / INT_N_1 / WRITE_PRT_1 (slot 0's inputs, through the matrix even though its pads are
    /// IO_MUX only).
    pub const SD0_DETECT_N_IN: u32 = 126;
    pub const SD0_INT_N_IN: u32 = 128;
    pub const SD0_WRITE_PRT_IN: u32 = 130;
    /// SD_CARD_DETECT_N_2 / INT_N_2 / WRITE_PRT_2 (inputs only).
    pub const SD1_DETECT_N_IN: u32 = 127;
    pub const SD1_INT_N_IN: u32 = 129;
    pub const SD1_WRITE_PRT_IN: u32 = 131;
}

/// The dedicated-GPIO ("CORE_GPIO") signals of the GPIO matrix (gpio_sig_map.h): outputs 214-241
/// (CORE_GPIO_OUT_PAD_OUT0-27), inputs 214-245 (CORE_GPIO_IN_PAD_IN0-31). U-mode can read and write the bundle CSRs
/// 0x803 and 0x805 (#609 row 5), so the kernel never routes a pad to or from them: `core_gpio_routes` is the boot
/// assertion (#622).
pub const CORE_GPIO_OUT: core::ops::RangeInclusive<u32> = 214..=241;
pub const CORE_GPIO_IN: core::ops::RangeInclusive<u32> = 214..=245;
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
    fn the_usb_port_has_two_pads_and_its_register_is_the_idf_one() {
        // io_mux_reg.h hw_ver1: USB_USJ_INT_PHY_DM/DP_GPIO_NUM 24 and 25; usb_serial_jtag_reg.h: CONF0 +0x18, bit 14
        assert!((0..PADS as u32).all(|p| usj_pad(p) == (p == 24 || p == 25)));
        assert_eq!((USJ_CONF0, USJ_PAD_ENABLE), (0x500D_2000 + 0x18, 0x4000));
        // the same header: PAD_PULL_OVERRIDE bit 8, DP_PULLUP bit 9 (D+ is 25); from its value after a reset
        let after = |pin| {
            let (clear, set) = usj_release(pin);
            (0x4200 & !clear) | set
        };
        assert_eq!((after(24), after(25)), (0x0200, 0x0100));
        assert!(usj_pad(crate::i2s::AMP_PIN) && usj_pad(crate::i2s::LRCLK_PIN), "why it matters");
    }

    #[test]
    fn pad_interrupt_registers_are_the_idf_ones() {
        // gpio_reg.h hw_ver1: GPIO_PIN0_REG +0x74, GPIO_STATUS_W1TC_REG +0x4c, GPIO_STATUS1_W1TC_REG +0x58,
        // GPIO_INTR_0_REG +0x5c, GPIO_INTR1_0_REG +0x60.
        assert_eq!(PIN_REG + 4 * 5, 0x500E_0088);
        assert_eq!(STATUS_W1TC, [0x500E_004C, 0x500E_0058]);
        assert_eq!(INTR0, [0x500E_005C, 0x500E_0060]);
    }

    #[test]
    fn pin_int_word_sets_type_and_intr0_and_keeps_the_rest() {
        // INT_TYPE [9:7] = 3 (any edge), INT_ENA bit 13 (GPIO_INTR0), the sync and driver bits kept.
        assert_eq!(pin_int_word(0x1F, IntType::AnyEdge), 0x1F | 3 << 7 | 1 << 13);
        assert_eq!(pin_int_word(0, IntType::High), 5 << 7 | 1 << 13);
        // Off clears both fields, also an NMI enable (bit 14) someone else left.
        assert_eq!(pin_int_word(0x1F | 3 << 7 | 0x1F << 13, IntType::Off), 0x1F);
        assert_eq!(pin_int_word(1 << 14, IntType::Rising), 1 << 7 | 1 << 13);
    }

    #[test]
    fn addresses_match_the_v1_headers() {
        assert_eq!(FUNC_IN_SEL_CFG + 4, 0x500E_015C); // GPIO_FUNC1_IN_SEL_CFG_REG
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 214, 0x500E_04B0); // GPIO_FUNC214_IN_SEL_CFG_REG
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 245, 0x500E_052C); // GPIO_FUNC245_IN_SEL_CFG_REG
        assert_eq!(FUNC_OUT_SEL_CFG + 4 * 54, 0x500E_0630); // GPIO_FUNC54_OUT_SEL_CFG_REG
    }

    #[test]
    fn tie_words() {
        assert_eq!(tie_word(sig::SD1_DETECT_N_IN, false), Ok(0x3E | 1 << 7)); // GPIO_MATRIX_CONST_ZERO_INPUT
        assert_eq!(tie_word(sig::SD1_INT_N_IN, true), Ok(0x3F | 1 << 7)); // GPIO_MATRIX_CONST_ONE_INPUT
        assert_eq!(tie_word(0, true), Err(RouteError::Signal));
        assert_eq!(tie_word(256, true), Err(RouteError::Signal));
        assert_eq!(tie_word(214, false), Err(RouteError::CoreGpio));
        assert_eq!(tie_word(245, true), Err(RouteError::CoreGpio));
        // A tied word names no pad: core_gpio_routes counts it as a constant.
        let w = tie_word(sig::SD1_WRITE_PRT_IN, true).unwrap();
        assert!(IN_CONST.contains(&(w & IN_SEL_MASK)));
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 127, 0x500E_0354); // GPIO_FUNC127_IN_SEL_CFG_REG
    }

    #[test]
    fn banks_split_at_32() {
        assert_eq!(bank_bit(0), (0, 1));
        assert_eq!(bank_bit(31), (0, 1 << 31));
        assert_eq!(bank_bit(32), (1, 1));
        assert_eq!(bank_bit(54), (1, 1 << 22));
    }

    #[test]
    #[should_panic]
    fn pin_55_does_not_exist() {
        bank_bit(55);
    }

    #[test]
    fn bank_registers_match_the_v1_headers() {
        assert_eq!(
            [OUT_W1TS[1], OUT_W1TC[1], ENABLE_W1TS[1], ENABLE_W1TC[1], IN[1]],
            [0x500E_0014, 0x500E_0018, 0x500E_0030, 0x500E_0034, 0x500E_0040]
        );
        assert_eq!(
            [OUT_W1TS[0], OUT_W1TC[0], ENABLE_W1TS[0], ENABLE_W1TC[0], IN[0]],
            [0x500E_0008, 0x500E_000C, 0x500E_0024, 0x500E_0028, 0x500E_003C]
        );
        assert_eq!(IO_MUX + 4 + 4 * 54, 0x500E_10DC); // PERIPHS_IO_MUX_U_PAD_GPIO54
    }

    #[test]
    fn matrix_signal_numbers_are_the_idf_ones() {
        assert_eq!((sig::U1TXD_OUT, sig::U1RXD_IN), (13, 13));
        assert_eq!((sig::I2C0_SCL, sig::I2C0_SDA), (68, 69));
        assert_eq!((sig::SD1_CCLK_OUT, sig::SD1_CCMD), (0, 1));
        for n in 0..8 {
            assert_eq!(sig::sd1_data(n), 2 + n);
        }
        assert_eq!(sig::sd1_data(7), 9);
        assert_eq!((sig::SD1_DETECT_N_IN, sig::SD1_INT_N_IN, sig::SD1_WRITE_PRT_IN), (127, 129, 131));
    }

    #[test]
    fn output_words() {
        assert_eq!(out_sel_word(sig::U1TXD_OUT, Oen::Peripheral, false), Ok(13));
        assert_eq!(out_sel_word(sig::U1TXD_OUT, Oen::Gpio, true), Ok(13 | 1 << 9 | 1 << 10));
        assert_eq!(out_sel_word(256, Oen::Gpio, false), Err(RouteError::Signal));
        assert_eq!(out_sel_word(213, Oen::Peripheral, false), Ok(213));
        assert_eq!(out_sel_word(214, Oen::Peripheral, false), Err(RouteError::CoreGpio));
        assert_eq!(out_sel_word(241, Oen::Peripheral, false), Err(RouteError::CoreGpio));
        assert_eq!(out_sel_word(242, Oen::Peripheral, false), Ok(242));
    }

    #[test]
    fn input_words() {
        assert_eq!(in_sel_word(sig::U1RXD_IN, 15, false), Ok(15 | 1 << 7));
        assert_eq!(in_sel_word(sig::U1RXD_IN, 54, true), Ok(54 | 1 << 7 | 1 << 6));
        assert_eq!(in_sel_word(0, 15, false), Err(RouteError::Signal)); // there is no FUNC0_IN_SEL
        assert_eq!(in_sel_word(256, 15, false), Err(RouteError::Signal));
        assert_eq!(in_sel_word(13, 55, false), Err(RouteError::Pin));
        for pin in RESERVED_PINS {
            assert_eq!(in_sel_word(13, pin, false), Err(RouteError::Reserved));
            assert_eq!(routable(pin), Err(RouteError::Reserved));
        }
        assert_eq!(routable(16), Ok(()));
        assert_eq!(routable(15), Ok(()));
        assert_eq!(in_sel_word(214, 1, false), Err(RouteError::CoreGpio));
        assert_eq!(in_sel_word(245, 1, false), Err(RouteError::CoreGpio));
        assert_eq!(in_sel_word(246, 1, false), Ok(1 | 1 << 7));
        // The register of signal 13 (FUNC13_IN_SEL_CFG_REG).
        assert_eq!(FUNC_IN_SEL_CFG + 4 * 13, 0x500E_018C);
    }

    #[test]
    fn pad_words() {
        let p = Pad { input: true, pull: Pull::Up, drive: Drive::Cap3 };
        assert_eq!(pad_word(0, p), 1 << 12 | FUN_IE | FUN_PU | 3 << 10);
        let p = Pad { input: false, pull: Pull::Down, drive: Drive::Cap0 };
        // Stale function, input, pull-up and drive bits go; unrelated bits (here bit 0, SLP_OE) stay.
        assert_eq!(pad_word(0x7 << 12 | FUN_IE | FUN_PU | 3 << 10 | 1, p), 1 << 12 | FUN_PD | 1);
        assert_eq!(pad_word(0, Pad { input: false, pull: Pull::None, drive: Drive::Cap2 }), 1 << 12 | 2 << 10);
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
