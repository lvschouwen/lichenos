/* The radio build's link additions (#735; build.rs adds this script only with the `radio` feature, #734's recovery
 * build has none of it). */
/* The PAC's interrupt vector names every peripheral handler (device.x: each PROVIDEd as DefaultHandler). k_trap
 * dispatches the interrupts itself, so the vector is never jumped through. */
INCLUDE device.x
/* What esp-riscv-rt and esp-hal's runtime half refer to. None of that code is kept or run (see the top); a code
 * symbol lands on lichen_rt_unused (start.S: report and park), a data symbol on address 0, where any access faults. */
PROVIDE(DefaultHandler = lichen_rt_unused);
PROVIDE(ExceptionHandler = lichen_rt_unused);
PROVIDE(_start_trap = lichen_rt_unused);
PROVIDE(_pre_init_trap = lichen_rt_unused);
PROVIDE(main = lichen_rt_unused);
PROVIDE(__sdata = 0);
PROVIDE(__edata = 0);
PROVIDE(__sidata = 0);
PROVIDE(__sbss = 0);
PROVIDE(__ebss = 0);
PROVIDE(_dram_data_start = 0);
PROVIDE(_stack_start = 0);
PROVIDE(__stack_chk_guard = 0);
PROVIDE(_rtc_fast_bss_start = 0);
PROVIDE(_rtc_fast_bss_end = 0);
PROVIDE(_rtc_fast_persistent_start = 0);
PROVIDE(_rtc_fast_persistent_end = 0);
