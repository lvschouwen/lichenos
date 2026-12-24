//! ESP32-P4 rev v1.0 hardware layer, hand-written from the v1.0 register headers (hw_ver1), no esp-hal. Each module
//! owns one block. Everything that touches an address goes through `mmio`, so the unsafe surface stays in one file.
//! The M1-B modules (trap, clic, clint, pmp, pma, core1, mailbox) belong to #612 (trap, clic, clint filled; the rest are
//! stubs) and nothing else
//! edits this list.
#![no_std]

// #622: the UM allow bits of the peripheral permission blocks, and the DMA buffer policy.
pub mod apm;
// The stage's LP_STORE13 jump counter, confirmed by the kernel (#615, #665).
pub mod backstop;
pub mod c6;
pub mod cache;
pub mod clock;
// #684 First Light: the MIPI DSI display path.
pub mod dma;
pub mod dsi;
// The kernel's flash writer (#665): bootstate A/B only.
pub mod flash;
pub mod gpio;
pub mod i2c;
// #874: sound out, I2S0 and AHB-DMA to the amplifier.
pub mod i2s;
pub mod icm;
// #628: peripheral sources to core 0's CLIC lines.
pub mod intmtx;
pub mod mem;
pub mod mmio;
// Owned by #620.
pub mod psram;
// #773: the hardware noise source behind the entropy service.
pub mod rng;
pub mod sarbus;
// The RTC watchdog after the boot stage's handover (#615).
pub mod rwdt;
// #722: the SDMMC host core (both slots) and SDIO to the C6 on slot 1; #630: the SD card on slot 0.
pub mod sdcard;
pub mod sdio;
pub mod sdmmc;
// #631: PMU deep sleep, the end of a power-off.
pub mod sleep;
// #764 spike: LP SRAM and LP timer evidence for a clock that survives a reset.
pub mod lpret;
// #628: SYSTIMER comparator 2, the timer peripheral routed through the interrupt matrix.
pub mod systimer_alarm;
pub mod tsens;
pub mod uart;

// Stubs for #612.
pub mod clic;
pub mod clint;
pub mod core1;
pub mod mailbox;
// Raw CSR access (inline RISC-V asm): target only, so the host tests of the register maths still build.
#[cfg(target_arch = "riscv32")]
pub mod pma;
pub mod pmp;
#[cfg(target_arch = "riscv32")]
pub mod trap;
