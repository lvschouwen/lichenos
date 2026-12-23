//! The LoRa thread (#637): the SX1262's pins for `lichen_c6_sdio::sx1262`, and the loop that runs it. The radio is idle
//! (asleep, TXEN low) until the P4 asks to receive; a frame is sent only when the C6's own policy (`LoraPath`) accepted it.
//!
//! **Pins** (Ra-01SH on this badge; BUSY and DIO1 are bodge wires): RESET GPIO1, MISO 2, TXEN 3, NSS 4, DIO1 5, SCK 6,
//! MOSI 7, BUSY 11. SPI mode 0 is bit-banged over the GPIO registers: a command is a few bytes and the longest frame 2 ms,
//! so no peripheral, clock or DMA is set up for it. Register offsets: IDF `soc/esp32c6/register/soc/{gpio,io_mux}_reg.h`.
//!
//! In the `lora-dry` bench build no pin is touched: the radio is pretended (`sdio::lora_dry_step`).
#[cfg(feature = "lora-dry")]
use crate::threads;

/// Between passes while the radio is off.
const IDLE_MS: u32 = 20;

#[cfg(feature = "lora-dry")]
pub fn thread() -> ! {
    loop {
        crate::sdio::lora_dry_step();
        threads::sleep_ms(IDLE_MS);
    }
}

#[cfg(not(feature = "lora-dry"))]
pub use driver::thread;

#[cfg(not(feature = "lora-dry"))]
mod driver {
    use super::IDLE_MS;
    use crate::{hw, threads};
    use lichen_c6_sdio::lora::LoraPath;
    use lichen_c6_sdio::sx1262::{Bus, Port, Service, quiet};
    use lichen_link::lora::{RadioMode, RadioState};

    /// Between passes while the radio is on: DIO1 is polled, and the chip holds a heard frame until the next one.
    const BUSY_POLL_MS: u32 = 2;

    const GPIO: usize = 0x6009_1000;
    const OUT_W1TS: usize = GPIO + 0x08;
    const OUT_W1TC: usize = GPIO + 0x0C;
    const ENABLE_W1TS: usize = GPIO + 0x24;
    const IN: usize = GPIO + 0x3C;
    const FUNC0_OUT_SEL: usize = GPIO + 0x554;
    const IO_MUX_GPIO0: usize = 0x6009_0004;
    /// GPIO matrix: the "plain GPIO output" signal, output enable from `GPIO_ENABLE`.
    const OUT_GPIO: u32 = 128 | (1 << 9);
    /// IO_MUX: function 1 is GPIO, drive strength 2; bit 9 enables the input.
    const MUX_GPIO: u32 = (1 << 12) | (2 << 10);
    const MUX_INPUT: u32 = 1 << 9;

    const RESET: u32 = 1;
    const MISO: u32 = 2;
    const TXEN: u32 = 3;
    const NSS: u32 = 4;
    const DIO1: u32 = 5;
    const SCK: u32 = 6;
    const MOSI: u32 = 7;
    const BUSY: u32 = 11;

    /// SYSTIMER ticks (16 MHz) per microsecond.
    const TICKS_PER_US: u64 = 16;
    /// The longest wait for BUSY (a calibration takes under 4 ms).
    const BUSY_LIMIT_US: u64 = 20_000;

    fn wr(addr: usize, v: u32) {
        // SAFETY: the GPIO and IO_MUX registers named above, 4-byte aligned, M-mode writable.
        unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
    }

    fn set(pin: u32, high: bool) {
        wr(if high { OUT_W1TS } else { OUT_W1TC }, 1 << pin);
    }

    fn get(pin: u32) -> bool {
        // SAFETY: the GPIO input register, a read.
        let v = unsafe { core::ptr::read_volatile(IN as *const u32) };
        v & (1 << pin) != 0
    }

    fn now_us() -> u64 {
        hw::systimer() / TICKS_PER_US
    }

    fn delay_us(us: u64) {
        let until = now_us() + us;
        while now_us() < until {}
    }

    /// The pins, set up once: levels first (TXEN low, NSS high, the chip not in reset), then the pads become outputs.
    struct Pins;

    impl Pins {
        fn take() -> Pins {
            for (pin, high) in [(TXEN, false), (NSS, true), (RESET, true), (SCK, false), (MOSI, false)] {
                set(pin, high);
                wr(IO_MUX_GPIO0 + 4 * pin as usize, MUX_GPIO);
                wr(FUNC0_OUT_SEL + 4 * pin as usize, OUT_GPIO);
                wr(ENABLE_W1TS, 1 << pin);
            }
            for pin in [MISO, DIO1, BUSY] {
                wr(IO_MUX_GPIO0 + 4 * pin as usize, MUX_GPIO | MUX_INPUT);
            }
            Pins
        }

        /// One byte each way, most significant bit first: MOSI set while SCK is low, MISO read while it is high.
        fn byte(&mut self, out: u8) -> u8 {
            let mut got = 0;
            for bit in (0..8).rev() {
                set(MOSI, out & (1 << bit) != 0);
                set(SCK, true);
                got |= u8::from(get(MISO)) << bit;
                set(SCK, false);
            }
            got
        }
    }

    impl Bus for Pins {
        fn reset(&mut self) {
            set(RESET, false);
            delay_us(200);
            set(RESET, true);
            delay_us(100);
        }
        fn wait_ready(&mut self) -> bool {
            let start = now_us();
            while get(BUSY) {
                let waited = now_us().wrapping_sub(start);
                if waited > BUSY_LIMIT_US {
                    return false;
                }
                // past a millisecond this is a calibration or a dead chip: let other threads run
                if waited > 1_000 {
                    threads::sleep_ms(1);
                }
            }
            true
        }
        fn transfer(&mut self, head: &[u8], data: &[u8], rx: &mut [u8]) {
            set(NSS, false);
            for &b in head.iter().chain(data) {
                self.byte(b);
            }
            for r in rx.iter_mut() {
                *r = self.byte(0);
            }
            set(NSS, true);
        }
        fn txen(&mut self, on: bool) {
            set(TXEN, on);
        }
        fn dio1(&mut self) -> bool {
            get(DIO1)
        }
        fn delay_us(&mut self, us: u64) {
            delay_us(us);
        }
        #[cfg(feature = "sweep-trace")]
        fn now_us(&mut self) -> u64 {
            now_us()
        }
    }

    /// The link engine's LoRa path, borrowed for one short call at a time.
    struct Engine;

    impl Port for Engine {
        fn path<R>(&mut self, f: impl FnOnce(&mut LoraPath) -> R) -> R {
            crate::sdio::lora_with(f)
        }
    }

    pub fn thread() -> ! {
        let mut pins = Pins::take();
        let mut port = Engine;
        let mut service = Service::new();
        // a chip the previous boot left receiving or sending goes to sleep; one that does not answer shows at bring-up
        let _ = quiet(&mut pins);
        let mut shown = RadioState::Off;
        loop {
            service.step(&mut pins, &mut port, now_us());
            let (state, mode) = port.path(|p| (p.state(), p.mode()));
            if state != shown {
                shown = state;
                threads::print(match state {
                    RadioState::Off => b"c6 lora: radio off\n",
                    RadioState::Ready => b"c6 lora: radio ready, receiving\n",
                    RadioState::Fault => b"c6 lora: radio fault\n",
                });
            }
            threads::sleep_ms(if mode == RadioMode::Rx { BUSY_POLL_MS } else { IDLE_MS });
        }
    }
}
