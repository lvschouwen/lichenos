# Check builds only (#659): the bring-up's M-mode fault target, its U entry (run_user, which returns through
# boot_esp32p4.S's to_kernel), and the U stubs on their own page. A prod image has none of it, and no .utext.
.option norvc

# planted_fault(): one illegal instruction (the all-zero word is defined illegal), then return. The bring-up arms
# mtrap::expect_fault with this address first, so the handler dumps it and skips the 4-byte word.
.section .text, "ax"
.global planted_fault
.balign 4
planted_fault:
    .word 0
    ret

# run_user(entry, user_sp, a0, a1): mret into U at entry with sp/a0/a1 and MPIE = 1 (the tick preempts U). Returns
# when m_trap ends the run (an exit ecall or a fault). mcause is not written (#612): mret restores mil from its mpil,
# which is 0 here because every earlier trap was taken at level 0.
.section .text, "ax"
.global run_user
run_user:
    la t0, k_ctx
    csrr t1, mhartid            # this hart's 64-byte k_ctx slot (see to_kernel)
    slli t1, t1, 6
    add t0, t0, t1
    sw ra, 0(t0)
    sw sp, 4(t0)
    sw s0, 8(t0)
    sw s1, 12(t0)
    sw s2, 16(t0)
    sw s3, 20(t0)
    sw s4, 24(t0)
    sw s5, 28(t0)
    sw s6, 32(t0)
    sw s7, 36(t0)
    sw s8, 40(t0)
    sw s9, 44(t0)
    sw s10, 48(t0)
    sw s11, 52(t0)
    sw gp, 56(t0)
    sw tp, 60(t0)
    li t1, 0x1800               # MPP = U
    csrc mstatus, t1
    li t1, 0x80                 # MPIE = 1
    csrs mstatus, t1
    csrw mepc, a0
    mv sp, a1
    mv a0, a2
    mv a1, a3
    # U sees only sp, a0 and a1: every other register is zeroed (the callee-saved ones are in k_ctx already).
    mv ra, zero
    mv gp, zero
    mv tp, zero
    mv t0, zero
    mv t1, zero
    mv t2, zero
    mv t3, zero
    mv t4, zero
    mv t5, zero
    mv t6, zero
    mv a2, zero
    mv a3, zero
    mv a4, zero
    mv a5, zero
    mv a6, zero
    mv a7, zero
    mv s0, zero
    mv s1, zero
    mv s2, zero
    mv s3, zero
    mv s4, zero
    mv s5, zero
    mv s6, zero
    mv s7, zero
    mv s8, zero
    mv s9, zero
    mv s10, zero
    mv s11, zero
    mret

# U-mode stubs, on their own 4 KB page (.utext, granted R+X to U). a7 = 0: echo (the kernel returns a0 + 1);
# a7 = 1: exit with a0.
.section .utext, "ax"
.balign 4
.global u_echo
u_echo:
    li a7, 0
    ecall
    li a7, 1
    ecall
.global u_load
u_load:
    lw a0, 0(a0)
    li a7, 1
    ecall
.global u_store
u_store:
    sw a1, 0(a0)
    li a7, 1
    ecall
# Spin a0 times (long enough for several ticks), then an illegal word: the fault must still arrive after preemption.
.global u_spin_illegal
u_spin_illegal:
    addi a0, a0, -1
    bnez a0, u_spin_illegal
.global u_illegal_at
u_illegal_at:
    .word 0
