# Stage entry (ROM hands over in M-mode, hart 0, interrupts off). a1 reaches stage_main unchanged (kept in s1 across
# stage_core1_hold, which returns what it found in a0/a1 for a2/a3); a0 is re-read from mhartid. Hart 1, should it
# ever arrive, parks. A trap reports and parks.
.option norvc

.section .text.boot, "ax"
.global _start
_start:
    csrci mstatus, 8
    la t0, trap_entry
    ori t0, t0, 3
    csrw mtvec, t0
    csrr t0, mhartid
    bnez t0, park
    la sp, _stack_top
    mv s1, a1                    # stage_core1_hold is C ABI: a1 survives in s1 (callee-saved)
    call stage_core1_hold        # #695: core 1 held, its boot word cleared, before the bss clear and the copy
    mv a2, a0                    # RST_EN0 as found
    mv a3, a1                    # core 1's boot word as found
    mv a1, s1
    la t0, _sbss
    la t1, _ebss
1:  bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:  csrr a0, mhartid             # a0 = the hart id for stage_main (review M1), not what the caller left
    call stage_main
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

# ---- the trampoline (#615 after #658) ----
# Copied to the handoff page (below the kernel's load window) and run from there, because the kernel's window covers
# this stage. Position-independent: pc-relative branches and lla only (norelax keeps lla an auipc pair), absolute
# addresses only for MMIO and the ROM. check.sh compares its bytes between two link addresses.
# In: a0 = hart id, a1 = BootInfo (in the handoff page, 16-aligned), a2 = dst (window), a3 = src (staging),
# a4 = len (bytes, a multiple of 4), a5 = entry (the image header's), a6/a7 = sync address/size (128-aligned).
# Order: own trap vector and stack (sp = a1, growing down, away from the BootInfo), copy, fence, DCache write-back
# over the window, both ICaches invalidated over it (ROM Cache_Invalidate_Addr, as the kernel's cache.rs), fence.i,
# then jump with a0 and a1 as received. The stage's stack, bss and trap vector are kernel bytes from the first store.
.section .lboot_tramp, "ax"
.option push
.option norelax
.balign 256
.global lboot_tramp
lboot_tramp:
    lla t0, tramp_trap
    ori t0, t0, 3
    csrw mtvec, t0
    andi sp, a1, -16
    mv s0, a0
    mv s1, a1
    mv s2, a5
    mv s3, a6
    mv s4, a7
1:  beqz a4, 2f
    lw t0, 0(a3)
    sw t0, 0(a2)
    addi a2, a2, 4
    addi a3, a3, 4
    addi a4, a4, -4
    j 1b
2:  fence iorw, iorw
    mv a0, s3
    mv a1, s4
    jal ra, lboot_dcache_writeback
    bnez a0, tramp_sync_fail
    li a0, 3                    # CACHE_MAP_L1_ICACHE_0 | _1
    mv a1, s3
    mv a2, s4
    li t0, 0x4FC003E4           # ROM Cache_Invalidate_Addr(map, addr, size) (esp32p4.rom.ld)
    jalr ra, 0(t0)
    bnez a0, tramp_sync_fail
    fence
    fence.i
    mv a0, s0
    mv a1, s1
    jr s2

# u32 lboot_dcache_writeback(u32 addr, u32 size): IDF's patched Cache_WriteBack_Addr for L2MEM (map L1 DCache only),
# issued twice "to avoid sync loss", each wait bounded. 0 = done, 1 = timeout. Clobbers t0-t3. C ABI: the stage calls
# this copy for the handoff page before it jumps; the trampoline calls its own copy.
.global lboot_dcache_writeback
lboot_dcache_writeback:
    li t0, 0x3FF10000           # DR_REG_CACHE_BASE
    li t1, 0x10                 # CACHE_MAP_L1_DCACHE
    sw t1, 0x9C(t0)             # SYNC_MAP
    sw a0, 0xA0(t0)             # SYNC_ADDR
    sw a1, 0xA4(t0)             # SYNC_SIZE
    li t3, 2
3:  li t1, 4                    # WRITEBACK_ENA
    sw t1, 0x98(t0)             # SYNC_CTRL
    li t2, 50000000
4:  lw t1, 0x98(t0)
    andi t1, t1, 0x10           # SYNC_DONE
    bnez t1, 5f
    addi t2, t2, -1
    bnez t2, 4b
    li a0, 1
    ret
5:  addi t3, t3, -1
    bnez t3, 3b
    li a0, 0
    ret

tramp_sync_fail:
    lla a0, tramp_msg_sync
    j tramp_report
.balign 256
tramp_trap:
    lla a0, tramp_msg_trap
tramp_report:
    li t0, 0x50116000           # LP_WDT: RWDT off first, so the park is seen instead of a reset loop (review-615 M2)
    li t1, 0x50D83AA1
    sw t1, 0x18(t0)             # WPROTECT key
    lw t1, 0(t0)                # CONFIG0
    li t2, 0x80001000           # EN | FLASHBOOT_MOD_EN
    not t2, t2
    and t1, t1, t2
    sw t1, 0(t0)
    sw zero, 0x18(t0)           # lock
    li t0, 0x500CA000           # UART0
6:  lbu t1, 0(a0)
    beqz t1, 8f
7:  lw t2, 0x1C(t0)             # STATUS, TXFIFO_CNT in [23:16]
    srli t2, t2, 16
    andi t2, t2, 0xFF
    li t3, 120
    bgeu t2, t3, 7b
    sw t1, 0(t0)
    addi a0, a0, 1
    j 6b
8:  wfi
    j 8b
tramp_msg_sync:
    .asciz "\nLBOOT tramp: cache sync failed, parked\n"
tramp_msg_trap:
    .asciz "\nLBOOT tramp: trap, parked\n"
.balign 4
.option pop
