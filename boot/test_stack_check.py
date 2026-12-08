"""Host tests of the stage stack gate (#784): stack_check.analyze on synthetic objdump text. Run by boot/check.sh."""
import unittest

import stack_check as sc


def dump(*funcs):
    out = ["", "x:\tfile format elf32-littleriscv", ""]
    for name, body in funcs:
        out.append(f"4ff00000 <{name}>:")
        out += [f"4ff00000:      \t{i}" for i in body]
        out.append("")
    return out


LEAF = ("addi sp, sp, -0x20", "addi sp, sp, 0x20", "ret")


def run(funcs, ann="", limit=1000, root="main", trap=None, taken=(), tables=()):
    return sc.analyze(dump(*funcs), ann, set(taken), set(tables), limit, root, trap)


class StackCheck(unittest.TestCase):
    def test_nested_frames_are_summed_along_the_deepest_chain(self):
        f = [("main", ("addi sp, sp, -0x10", "jal ra, 0x1 <a>", "jal ra, 0x1 <b>")), ("a", ("addi sp, sp, -0x20", "jal ra, 0x1 <c>")),
             ("b", ("addi sp, sp, -0x8",)), ("c", ("addi sp, sp, -0x40",))]
        ok, total, _r, errors, _f = run(f)
        self.assertEqual((ok, total, errors), (True, 0x10 + 0x20 + 0x40, []))

    def test_over_the_limit_fails(self):
        f = [("main", ("addi sp, sp, -0x400",))]
        self.assertFalse(run(f, limit=0x3FF)[0])
        self.assertTrue(run(f, limit=0x400)[0])

    def test_the_trap_path_adds_on_top(self):
        f = [("main", ("addi sp, sp, -0x100",)), ("trap", ("addi sp, sp, -0x80",))]
        ok, total, _r, _e, _f = run(f, limit=0x17F, trap="trap")
        self.assertEqual((ok, total), (False, 0x180))

    def test_an_unannotated_indirect_call_fails(self):
        f = [("main", ("addi sp, sp, -0x10", "jalr a5"))]
        ok, _t, _r, errors, _f = run(f)
        self.assertFalse(ok)
        self.assertIn("indirect call", errors[0])

    def test_a_rom_annotation_adds_its_allowance_and_a_stale_one_fails(self):
        f = [("main", ("addi sp, sp, -0x10", "jalr a5"))]
        ok, total, _r, errors, _f = run(f, "indirect-rom | ^main$ | 512")
        self.assertEqual((ok, total, errors), (True, 0x10 + 512, []))
        ok, _t, _r, errors, _f = run(f, "indirect-rom | ^main$ | 512\nindirect-rom | nothing | 64")
        self.assertFalse(ok)
        self.assertIn("stale", errors[0])

    def test_a_dyn_annotation_follows_its_callee_and_must_match_something(self):
        f = [("main", ("addi sp, sp, -0x10", "jalr a2")), ("tick_shim", ("addi sp, sp, -0x30",))]
        ok, total, _r, _e, _f = run(f, "indirect-dyn | ^main$ | tick")
        self.assertEqual((ok, total), (True, 0x40))
        ok, _t, _r, errors, _f = run(f, "indirect-dyn | ^main$ | nomatch")
        self.assertFalse(ok)
        self.assertIn("matches nothing", errors[0])

    def test_a_jump_table_jr_is_not_a_call_but_a_plain_jr_is(self):
        f = [("main", ("addi sp, sp, -0x10", "jr a3"))]
        self.assertTrue(run(f, tables=["main"])[0])
        self.assertFalse(run(f)[0])

    def test_recursion_needs_an_annotation(self):
        f = [("main", ("jal ra, 0x1 <a>",)), ("a", ("addi sp, sp, -0x10", "jal ra, 0x1 <main>"))]
        ok, _t, _r, errors, _f = run(f)
        self.assertFalse(ok)
        self.assertIn("unannotated recursion", errors[0])
        ok, total, _r, _e, _f = run(f, "recursion | ^main$ | 64")
        self.assertEqual((ok, total), (True, 0x10 + 64))

    def test_a_missing_callee_or_root_fails(self):
        self.assertFalse(run([("main", ("jal ra, 0x1 <ghost>",))])[0])
        self.assertFalse(run([("other", LEAF)])[0])

    def test_interrupt_enables_fail_but_the_clear_does_not(self):
        self.assertTrue(run([("main", ("csrci mstatus, 0x8",))])[0])
        self.assertFalse(run([("main", ("csrsi mstatus, 0x8",))])[0])
        self.assertFalse(run([("main", ("csrw mie, a0",))])[0])

    def test_la_sp_is_not_a_frame(self):
        f = [("main", ("auipc sp, 0x6", "addi sp, sp, -0x580", "ret"))]
        self.assertEqual(run(f)[1], 0)


if __name__ == "__main__":
    unittest.main()
