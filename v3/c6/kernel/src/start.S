# C6 kernel entry (#735). From the stage: a0 = boot_core::c6::ENTRY_MAGIC, a1 = the BootInfo bytes, M-mode,
# interrupts off. Both survive in s0/s1 across the bss clear; kmain gets them unchanged.
.section .text.start, "ax"
.global _start
_start:
    csrci mstatus, 8
    la t0, trap_entry
    ori t0, t0, 1
    csrw mtvec, t0
    la sp, _stack_top
    mv s0, a0
    mv s1, a1
    la t0, _sbss
    la t1, _ebss
1:  bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:  mv a0, s0
    mv a1, s1
    call kmain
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
    call ktrap
    j park
