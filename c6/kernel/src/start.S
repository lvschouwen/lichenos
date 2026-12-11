# C6 kernel entry and traps (#735). The entry is `lichen_start`, not `_start`: esp-hal's `rt` (linked for
# esp_hal::init only) brings esp-riscv-rt's own `_start`, which link.ld never keeps. From the stage: a0 = boot_core::c6::ENTRY_MAGIC, a1 = the BootInfo bytes, M-mode,
# interrupts off. Both survive in s0/s1 across the bss clear; kmain gets them unchanged.
#
# Traps: mtvec in vectored mode (MODE 1, as IDF's C6 vectors): exceptions land on entry 0, CPU interrupt n on entry
# n, 4 bytes each (norvc, so every entry is one 4-byte jump). All go to trap_common, which saves a full frame on the
# interrupted thread's own stack, runs k_trap on the kernel stack (kmain's, which never returns) and resumes the frame
# k_trap returns: the same one, or another thread's (the context switch). Frame layout (FRAME bytes): word 0 mepc,
# word i the register xi (x2 unused: sp is the frame address + FRAME), word MSTATUS/4 mstatus. threads.rs builds a
# new thread's first frame with the same constants (passed in as const operands).
.section .text.start, "ax"
.global lichen_start
lichen_start:
    csrci mstatus, 8
    la t0, trap_vectors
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
.option push
.option norvc
.balign 256
.global trap_vectors
trap_vectors:
    .rept 32
    j trap_common
    .endr
.option pop

trap_common:
    # Load (5) and store (7) access faults take a fast path that never touches the faulting thread's stack: after a
    # stack overflow its sp sits in the PMP guard (#754), and pushing the frame there would fault again forever.
    csrw mscratch, t0
    csrr t0, mcause
    bltz t0, 1f
    addi t0, t0, -5
    beqz t0, access_fault
    addi t0, t0, -2
    beqz t0, access_fault
1:  csrr t0, mscratch
    addi sp, sp, -{FRAME}
    sw x1, 4(sp)
    sw x3, 12(sp)
    sw x4, 16(sp)
    sw x5, 20(sp)
    sw x6, 24(sp)
    sw x7, 28(sp)
    sw x8, 32(sp)
    sw x9, 36(sp)
    sw x10, 40(sp)
    sw x11, 44(sp)
    sw x12, 48(sp)
    sw x13, 52(sp)
    sw x14, 56(sp)
    sw x15, 60(sp)
    sw x16, 64(sp)
    sw x17, 68(sp)
    sw x18, 72(sp)
    sw x19, 76(sp)
    sw x20, 80(sp)
    sw x21, 84(sp)
    sw x22, 88(sp)
    sw x23, 92(sp)
    sw x24, 96(sp)
    sw x25, 100(sp)
    sw x26, 104(sp)
    sw x27, 108(sp)
    sw x28, 112(sp)
    sw x29, 116(sp)
    sw x30, 120(sp)
    sw x31, 124(sp)
    csrr t0, mepc
    sw t0, 0(sp)
    csrr t0, mstatus
    sw t0, {MSTATUS}(sp)
    csrr a0, mcause
    mv a1, sp
    la sp, _stack_top
    call k_trap
    # fall through: a0 = the frame to resume (nothing may sit between this call and k_resume; check.sh pins it)

# k_resume(frame): restore a frame and mret into it (also the first entry into the threads, from kmain).
.global k_resume
k_resume:
    mv sp, a0
    lw t0, 0(sp)
    csrw mepc, t0
    lw t0, {MSTATUS}(sp)
    csrw mstatus, t0
    lw x1, 4(sp)
    lw x3, 12(sp)
    lw x4, 16(sp)
    lw x5, 20(sp)
    lw x6, 24(sp)
    lw x7, 28(sp)
    lw x8, 32(sp)
    lw x9, 36(sp)
    lw x10, 40(sp)
    lw x11, 44(sp)
    lw x12, 48(sp)
    lw x13, 52(sp)
    lw x14, 56(sp)
    lw x15, 60(sp)
    lw x16, 64(sp)
    lw x17, 68(sp)
    lw x18, 72(sp)
    lw x19, 76(sp)
    lw x20, 80(sp)
    lw x21, 84(sp)
    lw x22, 88(sp)
    lw x23, 92(sp)
    lw x24, 96(sp)
    lw x25, 100(sp)
    lw x26, 104(sp)
    lw x27, 108(sp)
    lw x28, 112(sp)
    lw x29, 116(sp)
    lw x30, 120(sp)
    lw x31, 124(sp)
    addi sp, sp, {FRAME}
    mret

# The access-fault fast path's landing (#754), after k_resume's mret so no fall-through can reach it.
access_fault:
    csrr a0, mcause
    mv a1, sp
    la sp, _stack_top
    call k_access_fault
    j park
