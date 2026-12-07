# C6 stage entry (#735). The ROM hands over in M-mode on the single HP core, interrupts off. mtvec MODE 1 (vectored)
# as IDF's C6 vectors use; exceptions arrive at BASE in either mode, and with interrupts off only exceptions arrive.
# Stack, bss clear, stage_main. A trap reports and parks.
.section .text.boot, "ax"
.global _start
_start:
    csrci mstatus, 8
    la t0, trap_entry
    ori t0, t0, 1
    csrw mtvec, t0
    la sp, _stack_top
    la t0, _sbss
    la t1, _ebss
1:  bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:  call stage_main
park:
    wfi
    j park

.section .text.trap, "ax"
.balign 256
.global trap_entry
trap_entry:
    la sp, _stack_top
    csrr a0, mcause
    csrr a1, mepc
    csrr a2, mtval
    call stage_trap
    j park

# Jump to the kernel: a0 = boot_core::c6::ENTRY_MAGIC, a1 = BootInfo address, a2 = entry. fence.i: the kernel's text
# was written with data stores (the C6 runs SRAM code without an instruction cache, but the core prefetches).
.section .text, "ax"
.global c6_jump
c6_jump:
    fence iorw, iorw
    fence.i
    jr a2
