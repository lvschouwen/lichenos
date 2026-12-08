# Entry contract (load-ram and stage-booted alike, both profiles): M-mode, interrupts off, a0 = hart id, a1 = the
# BootInfo address 0x4FF00C00 (#740) when stage-booted and junk under load-ram (0x14 was seen), no stack assumed. This
# code only uses t0 and t1 before kmain, so a0 and a1 reach it unchanged.
# ESP32-P4 entry, reached from the v3 boot stage's trampoline or the ROM download mode on hart 0. Interrupts off, mtvec set (CLIC mode, as the P4 hardwires
# it), own stack, mscratch = trap stack top, zero .bss, kmain. Hart 1 (if it ever lands here) parks.
# LICHEN_CHECK (set by main.rs per profile, #659): a check build boots on the bring-up vector (trap_entry,
# boot_check_esp32p4.S) with mscratch = the trap stack top; prod has one trap vector, task_trap_entry (trap.S), from
# the first instruction, with mscratch = 0 ("the kernel runs"), so any trap in prod's kernel code is kernel_fault.
.option norvc

.macro boot_vector
.if LICHEN_CHECK
    la t0, trap_entry
.else
    la t0, task_trap_entry
.endif
    ori t0, t0, 3
    csrw mtvec, t0
.endm
.macro boot_scratch top
.if LICHEN_CHECK
    la t0, \top
    csrw mscratch, t0
.else
    csrw mscratch, zero
.endif
.endm

.section .text.boot, "ax"
.global _start
_start:
    csrci mstatus, 8
    li t0, 0x6000               # mstatus.FS = off: no FPU state for U to see or leave behind
    csrc mstatus, t0
    li t0, 0x200000             # mstatus.TW = 1 requested; TW is WARL and reads back 0, yet a U wfi is still an
    csrs mstatus, t0            # illegal instruction on the P4 (#657, row proc.u-wfi): the process ends
    boot_vector
    csrr t0, mhartid
    bnez t0, hart_park
    # U-visible state starts at zero: HWLP and PIE state OFF, no U access to the cycle counters.
    csrw 0x7f1, zero
    csrw 0x7f2, zero
    csrw 0x306, zero
    la sp, _stack_top
    boot_scratch _trap_stack_top
    la t0, _sbss
    la t1, _ebss
1:  bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:  call kmain
.global hart_park
hart_park:
    wfi
    j hart_park

# Core 1 entry (#612 checkpoint 3): core 0 hands this address to the ROM (ets_set_appcpu_boot_addr) once core 1 is
# clocked and out of reset. The same trap vector as core 0, but its own kernel and trap stacks; bss belongs to core 0
# and is already zeroed (the trap stack only in a check build). Any hart other than 1 that lands here parks.
.global _start1
.balign 4
_start1:
    csrci mstatus, 8
    li t0, 0x6000               # mstatus.FS = off, as _start: no FPU state for U to see or leave behind
    csrc mstatus, t0
    li t0, 0x200000             # mstatus.TW = 1, as _start (reads back 0, WARL); U wfi is illegal anyway (#657)
    csrs mstatus, t0
    boot_vector
    csrr t0, mhartid
    li t1, 1
    bne t0, t1, hart_park
    # As _start (review M2): U-visible state starts at zero on this hart too: HWLP and PIE state OFF, no U access
    # to the cycle counters. These CSRs are per hart; core 0's zeroing does not reach them.
    csrw 0x7f1, zero
    csrw 0x7f2, zero
    csrw 0x306, zero
    la sp, _stack1_top
    boot_scratch _trap_stack1_top
    call kmain1
    j hart_park
