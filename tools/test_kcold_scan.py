"""Host tests for kcold_scan.py and check_image's call check (#793): hand-assembled RV32IMAC, the failing fixtures first."""
import struct
import unittest

import check_image as ci
import kcold_scan as ks
from test_kcold_pack import mini_elf

LO, HI = ci.KCOLD_BASE, ci.KCOLD_BASE + ci.KCOLD_LEN
PC = 0x4FF01000


def w(x):
    return struct.pack("<I", x)


def h(x):
    return struct.pack("<H", x)


def jal(rd, off):
    o = off & 0x1FFFFF
    return w(((o >> 20) & 1) << 31 | ((o >> 1) & 0x3FF) << 21 | ((o >> 11) & 1) << 20 | ((o >> 12) & 0xFF) << 12 | rd << 7 | 0x6F)


def jalr(rd, rs1, imm):
    return w((imm & 0xFFF) << 20 | rs1 << 15 | rd << 7 | 0x67)


def lui(rd, hi20):
    return w((hi20 & 0xFFFFF) << 12 | rd << 7 | 0x37)


def auipc(rd, hi20):
    return w((hi20 & 0xFFFFF) << 12 | rd << 7 | 0x17)


def addi(rd, rs1, imm):
    return w((imm & 0xFFF) << 20 | rs1 << 15 | rd << 7 | 0x13)


def c_jr(rs1):
    return h(0x8002 | rs1 << 7)


def c_jalr(rs1):
    return h(0x9002 | rs1 << 7)


def c_j(off):
    o = off & 0xFFF
    b = lambda i: (o >> i) & 1
    return h(0xA001 | b(11) << 12 | b(4) << 11 | ((o >> 8) & 3) << 9 | b(10) << 8 | b(6) << 7 | b(7) << 6 | ((o >> 1) & 7) << 3 | b(5) << 2)


def c_jal(off):
    return h((struct.unpack("<H", c_j(off))[0] & ~0xE000) | 0x2000)


def run(code, base=PC):
    return ks.scan(code, base, LO, HI)


class ScanTests(unittest.TestCase):
    def test_a_direct_jal_into_kcold_is_found_and_one_outside_is_not(self):
        near = LO - 0x1000  # jal reaches 1 MiB: only code linked next to KCOLD can name it that way
        self.assertEqual([a for a, _ in run(jal(1, 0x1040), near)], [near])
        self.assertEqual(run(jal(1, 0x100)), [])
        # the last byte before and the first after the region
        self.assertEqual(run(jal(1, 0x1000 - 2), near), [])
        self.assertEqual(run(jal(1, HI - near), near), [])

    def test_lui_addi_jalr_and_lui_jalr_into_kcold_are_found(self):
        self.assertEqual(len(run(lui(5, LO >> 12) + addi(5, 5, 0x40) + jalr(1, 5, 0))), 1)
        self.assertEqual(len(run(lui(5, LO >> 12) + jalr(1, 5, 0x80))), 1)
        self.assertEqual(len(run(lui(5, LO >> 12) + h(0x9282))), 1, "c.jalr t0 (x5)")
        self.assertEqual(len(run(lui(5, LO >> 12) + c_jr(5))), 1)

    def test_auipc_pairs_are_found_at_their_own_pc(self):
        pc = LO - 0x1000
        self.assertEqual(len(run(auipc(5, 1) + jalr(1, 5, 0x10), pc)), 1)

    def test_compressed_jumps_into_kcold_are_found(self):
        self.assertEqual(len(run(c_j(0x100), LO - 0x100)), 1)
        self.assertEqual(len(run(c_jal(0x100), LO - 0x100)), 1)
        self.assertEqual(run(c_j(0x100), PC), [])

    def test_building_a_cold_address_as_data_is_not_a_call(self):
        # the install: lui, addi, then the address goes to a store or a call argument, not a jump
        self.assertEqual(run(lui(10, LO >> 12) + addi(10, 10, 0) + w(0x00052583) + jalr(1, 6, 0)), [])
        # and a jalr through a register loaded from memory (the table's trampoline)
        self.assertEqual(run(w(0x00042503) + jalr(1, 10, 0)), [])

    def test_building_a_cold_function_address_is_found(self):
        # #852: resident code that builds a cold function's start (a fmt formatter for fmt::Arguments) will call it
        # through a register: found, unlike the region's other addresses (the install's data)
        f = LO + 0x40
        code = lui(10, LO >> 12) + addi(10, 10, 0x40) + w(0x00052583)
        self.assertEqual(run(code), [], "without the function set: data, as before")
        self.assertEqual(len(ks.scan(code, PC, LO, HI, frozenset({f}))), 1)
        self.assertEqual(ks.scan(code, PC, LO, HI, frozenset({f + 2})), [], "another address is still data")
        pc = LO - 0x1000
        self.assertEqual(len(ks.scan(auipc(11, 1) + addi(11, 11, 0x40), pc, LO, HI, frozenset({f}))), 1)

    def test_a_block_boundary_or_an_overwritten_register_drops_the_value(self):
        self.assertEqual(run(lui(5, LO >> 12) + jal(0, 8) + c_jr(5)), [])
        self.assertEqual(run(lui(5, LO >> 12) + w(0x00042283) + jalr(1, 5, 0)), [], "lw t0 overwrote it")
        self.assertEqual(run(lui(5, LO >> 12) + addi(5, 5, 0x40) + addi(6, 0, 1) + c_jr(5)) != [], True)


STT_FUNC = 2


class ImageTests(unittest.TestCase):
    # the cold side's functions: an entry at the base (left out of the address check) and one more
    FUNCS = [(b"__kcold_entry_0", LO, STT_FUNC), (b"cold_fmt", LO + 0x40, STT_FUNC)]

    def elf(self, text, cold=b"", symbols=None):
        syms = self.FUNCS if symbols is None else symbols
        return mini_elf({b".text": (PC, text, 6), b".text.kcold": (LO, cold, 6)}, syms)

    def test_a_resident_call_into_kcold_fails_the_image_check(self):
        errs = ci.check_kcold_calls(self.elf(lui(5, LO >> 12) + jalr(1, 5, 8)))
        self.assertEqual(len(errs), 1)
        self.assertIn("direct call into cold code", errs[0])

    def test_resident_code_building_a_cold_function_address_fails_the_image_check(self):
        # review-852 M1: the symbol table half, end to end: lui + addi of `cold_fmt`'s start (a formatter pointer)
        errs = ci.check_kcold_calls(self.elf(lui(10, LO >> 12) + addi(10, 10, 0x40), jal(1, 8)))
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("builds the address", errs[0])
        # the region's base is the install's data, not a finding
        self.assertEqual(ci.check_kcold_calls(self.elf(lui(10, LO >> 12) + addi(10, 10, 0), jal(1, 8))), [])
        # a non-function symbol there is not a function start
        notype = [(b"cold_fmt", LO + 0x40, 0), self.FUNCS[0]]
        self.assertEqual(ci.check_kcold_calls(self.elf(lui(10, LO >> 12) + addi(10, 10, 0x40), jal(1, 8), notype)), [])

    def test_cold_code_with_no_function_symbol_fails_closed(self):
        errs = ci.check_kcold_calls(self.elf(jal(1, 0x100), jal(1, 8), []))
        self.assertEqual(len(errs), 1)
        self.assertIn("names no function", errs[0])
        self.assertEqual(ci.check_kcold_calls(self.elf(jal(1, 0x100), b"", [])), [], "no cold code: nothing to name")

    def test_clean_resident_code_and_cold_code_calling_itself_pass(self):
        self.assertEqual(ci.check_kcold_calls(self.elf(jal(1, 0x100), jal(1, 8))), [])
        self.assertEqual(ci.check_kcold_calls(self.elf(jal(1, 0x100), jal(1, PC - LO))), [], "cold code may call resident code")


if __name__ == "__main__":
    unittest.main()


class DataTests(unittest.TestCase):
    """#829: resident data holding a KCOLD address (hand-built ELFs; the failing fixtures first)."""

    RO = 0x4FF30000

    def elf(self, rodata, symbols=(), cold=bytes(0x100)):
        return mini_elf({b".text": (PC, jal(1, 8), 6), b".rodata": (self.RO, rodata, 2), b".text.kcold": (LO, cold, 6)}, symbols)

    def test_a_function_pointer_into_kcold_in_rodata_fails_the_image_check(self):
        errs = ci.check_kcold_data(self.elf(w(1) + w(LO + 0x40)))
        self.assertEqual(len(errs), 1)
        self.assertIn(f"{self.RO + 4:#x}", errs[0])
        self.assertIn("resident data", errs[0])

    def test_scan_words_finds_aligned_words_only_inside_the_region(self):
        self.assertEqual(ks.scan_words(w(LO - 4) + w(LO) + w(HI - 4) + w(HI), self.RO, LO, HI), [(self.RO + 4, LO), (self.RO + 8, HI - 4)])

    def test_data_without_a_kcold_address_passes(self):
        self.assertEqual(ci.check_kcold_data(self.elf(w(PC) + w(0x1234))), [])

    def test_a_cold_functions_jump_table_passes_but_a_word_after_it_does_not(self):
        syms = [(b".LJTI1_0", self.RO), (b"after", self.RO + 8)]
        self.assertEqual(ci.check_kcold_data(self.elf(w(LO + 4) + w(LO + 8) + w(5), syms)), [])
        self.assertEqual(len(ci.check_kcold_data(self.elf(w(LO + 4) + w(LO + 8) + w(LO + 12), syms))), 1)

    def test_one_keep_alive_pointer_per_entry_passes_a_second_reference_does_not(self):
        syms = [(b"__kcold_entry_0", LO)]
        self.assertEqual(ci.check_kcold_data(self.elf(w(LO), syms)), [])
        errs = ci.check_kcold_data(self.elf(w(LO) + w(LO), syms))
        self.assertEqual(len(errs), 1)
        self.assertIn("__kcold_entry_0", errs[0])

    def test_the_cold_section_itself_is_not_scanned(self):
        self.assertEqual(ci.check_kcold_data(self.elf(w(0), cold=w(LO + 4))), [])

    def test_an_odd_word_or_one_past_the_cold_code_is_a_constant(self):
        cold = bytes(16)  # .text.kcold is LO..LO+16
        self.assertEqual(ci.check_kcold_data(self.elf(w(LO + 5) + w(LO + 0x100), cold=cold)), [])
        self.assertEqual(len(ci.check_kcold_data(self.elf(w(LO + 8), cold=cold))), 1)

    def test_an_image_without_cold_code_may_hold_the_region_constant(self):
        # the memory map's tables name KCOLD's base as a number (palloc, pma); with no cold code there is nothing to reach
        self.assertEqual(ci.check_kcold_data(self.elf(w(LO) + w(LO + 0x40), cold=b"")), [])
