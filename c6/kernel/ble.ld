/* The Bluetooth test build's link additions (#873; build.rs adds this script only with the `ble` feature). */
/* Its heap takes what the SRAM has left; 16 KB stay free, as in every estimate of what a shipped image could hold. */
ASSERT(_stack_top + 16K <= 0x4086E610, "the ble build leaves less than 16 KB of SRAM: lower ble::HEAP_BYTES")
