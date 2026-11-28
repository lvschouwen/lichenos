# Entry contract (load-ram and stage-booted alike): M-mode, interrupts off, a0 = hart id, a1 = boot-info pointer or NULL,
# no stack assumed. This code only uses t0 and t1 before kmain, so a0 and a1 reach it unchanged.
# ESP32-P4 entry, reached from the ROM download mode on hart 0. Interrupts off, mtvec set (CLIC mode, as the P4 hardwires
# it), own stack, mscratch = trap stack top, zero .bss, kmain. Hart 1 (if it ever lands here) parks.
.option norvc

.section .text.boot, "ax"
.global _start
_start:
    csrci mstatus, 8
    li t0, 0x6000               # mstatus.FS = off: no FPU state for U to see or leave behind
    csrc mstatus, t0
    li t0, 0x200000             # mstatus.TW = 1 requested; TW is WARL and reads back 0, yet a U wfi is still an
    csrs mstatus, t0            # illegal instruction on the P4 (#657, row proc.u-wfi): the process ends
    la t0, trap_entry
    ori t0, t0, 3
    csrw mtvec, t0
    csrr t0, mhartid
    bnez t0, park
    # U-visible state starts at zero: HWLP and PIE state OFF, no U access to the cycle counters.
    csrw 0x7f1, zero
    csrw 0x7f2, zero
    csrw 0x306, zero
    la sp, _stack_top
    la t0, _trap_stack_top
    csrw mscratch, t0
    la t0, _sbss
    la t1, _ebss
1:  bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:  call kmain
park:
    wfi
    j park

# Core 1 entry (#612 checkpoint 3): core 0 hands this address to the ROM (ets_set_appcpu_boot_addr) once core 1 is
# clocked and out of reset. The same trap vector as core 0, but its own kernel and trap stacks; bss belongs to core 0
# and is already zeroed. Any hart other than 1 that lands here parks.
.global _start1
.balign 4
_start1:
    csrci mstatus, 8
    li t0, 0x6000               # mstatus.FS = off, as _start: no FPU state for U to see or leave behind
    csrc mstatus, t0
    li t0, 0x200000             # mstatus.TW = 1, as _start (reads back 0, WARL); U wfi is illegal anyway (#657)
    csrs mstatus, t0
    la t0, trap_entry
    ori t0, t0, 3
    csrw mtvec, t0
    csrr t0, mhartid
    li t1, 1
    bne t0, t1, park
    # As _start (review M2): U-visible state starts at zero on this hart too: HWLP and PIE state OFF, no U access
    # to the cycle counters. These CSRs are per hart; core 0's zeroing does not reach them.
    csrw 0x7f1, zero
    csrw 0x7f2, zero
    csrw 0x306, zero
    la sp, _stack1_top
    la t0, _trap_stack1_top
    csrw mscratch, t0
    call kmain1
    j park

.section .text.trap, "ax"
# M-mode trap vector (#612). CLIC mode: exceptions and non-vectored interrupts land at the mtvec base (64-byte aligned
# at least). Invariant: outside a trap, mscratch holds this hart's trap stack top; inside one, it is 0. So a trap taken
# while a trap is being handled swaps in 0, and goes to the nested-trap path on its own stack instead of overwriting
# the frame. The window between the swap and the `csrrw t0, mscratch, zero` is one addi and one store to the trap
# stack (kernel RAM, M-mode, unlocked PMP): neither can fault, and interrupts cannot be taken (MIE is cleared on entry).
# Only caller-saved registers are saved: m_trap is a normal C-ABI function and keeps the rest.
# mcause is never written (CLIC: it aliases mpp/mpie and carries mpil, which mret restores).
.balign 256
.global trap_entry
trap_entry:
    csrrw sp, mscratch, sp
    beqz sp, nested_trap
    addi sp, sp, -80
    sw t0, 4(sp)
    csrrw t0, mscratch, zero    # t0 = interrupted sp, mscratch = 0 in one instruction
    sw t0, 64(sp)
    sw ra, 0(sp)
    sw t1, 8(sp)
    sw t2, 12(sp)
    sw a0, 16(sp)
    sw a1, 20(sp)
    sw a2, 24(sp)
    sw a3, 28(sp)
    sw a4, 32(sp)
    sw a5, 36(sp)
    sw a6, 40(sp)
    sw a7, 44(sp)
    sw t3, 48(sp)
    sw t4, 52(sp)
    sw t5, 56(sp)
    sw t6, 60(sp)
    mv a0, sp
    call m_trap
    bnez a0, to_kernel
    lw t0, 64(sp)
    csrw mscratch, t0
    lw ra, 0(sp)
    lw t0, 4(sp)
    lw t1, 8(sp)
    lw t2, 12(sp)
    lw a0, 16(sp)
    lw a1, 20(sp)
    lw a2, 24(sp)
    lw a3, 28(sp)
    lw a4, 32(sp)
    lw a5, 36(sp)
    lw a6, 40(sp)
    lw a7, 44(sp)
    lw t3, 48(sp)
    lw t4, 52(sp)
    lw t5, 56(sp)
    lw t6, 60(sp)
    addi sp, sp, 80
    csrrw sp, mscratch, sp
    mret

# m_trap returned nonzero: the U run is over. Drop the U frame, re-arm mscratch with the trap stack top, and return
# from run_user into the kernel with its saved callee-saved registers.
to_kernel:
    addi t0, sp, 80
    csrw mscratch, t0
    la t0, k_ctx
    csrr t1, mhartid            # this hart's 64-byte k_ctx slot
    slli t1, t1, 6
    add t0, t0, t1
    lw ra, 0(t0)
    lw sp, 4(t0)
    lw s0, 8(t0)
    lw s1, 12(t0)
    lw s2, 16(t0)
    lw s3, 20(t0)
    lw s4, 24(t0)
    lw s5, 28(t0)
    lw s6, 32(t0)
    lw s7, 36(t0)
    lw s8, 40(t0)
    lw s9, 44(t0)
    lw s10, 48(t0)
    lw s11, 52(t0)
    lw gp, 56(t0)
    lw tp, 60(t0)
    # Back into the kernel through mret, not ret (#617): mret puts the CLIC interrupt level back (mil from mcause.mpil,
    # 0 for a trap from U). An exit or fault never raised it, but a run ended by its deadline ends inside a tick.
    # MPP = M and MPIE = 0: this lands in run_user's caller in M-mode with MIE clear, as `ret` did.
    # Safe only while no CLIC line uses hardware vectoring (shv; every line is ATTR_M_LEVEL = 0xC0 today): with
    # mcause.minhv set, an mret fetches its target from a vector table instead of mepc.
    csrw mepc, ra
    li t0, 0x1800
    csrs mstatus, t0
    li t0, 0x80
    csrc mstatus, t0
    mret

# Each hart has its own fault stack, so a nested trap on one core cannot run over the other's dump.
nested_trap:
    csrw mscratch, zero
    csrr sp, mhartid
    bnez sp, 1f
    la sp, _fault_stack_top
    j 2f
1:  la sp, _fault_stack1_top
2:  call nested_fault
    j park

.section .bss
.balign 4
# One 64-byte callee-saved context per hart (0 and 1), indexed by mhartid: run_user (boot_check_esp32p4.S) fills it.
.global k_ctx
k_ctx: .space 128
