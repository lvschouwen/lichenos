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


ROM = (0x1000, 0x2000)


def run(funcs, ann="", limit=1000, root="main", trap=None, taken=(), tables=()):
    return sc.analyze(dump(*funcs), ann, set(taken), set(tables), limit, ROM, root, trap)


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
        f = [("main", ("addi sp, sp, -0x10", "lui a5, 0x1", "addi a5, a5, 0x18", "jalr a5"))]
        ok, total, _r, errors, _f = run(f, "indirect-rom | ^main$ | 512")
        self.assertEqual((ok, total, errors), (True, 0x10 + 512, []))
        ok, _t, _r, errors, _f = run(f, "indirect-rom | ^main$ | 512\nindirect-rom | nothing | 64")
        self.assertFalse(ok)
        self.assertIn("stale", errors[0])

    def test_a_rom_annotation_does_not_bless_a_target_outside_the_rom(self):
        # L1: the annotated function also calls through a register that is not a ROM constant (a pointer from memory)
        f = [("main", ("addi sp, sp, -0x10", "lui a5, 0x1", "jalr a5", "lw a4, 0x8(sp)", "jalr a4"))]
        ok, _t, _r, errors, _f = run(f, "indirect-rom | ^main$ | 512")
        self.assertFalse(ok)
        self.assertIn("not ROM constants", errors[0])
        # a constant outside the ROM range is not a ROM call either
        g = [("main", ("lui a5, 0x4", "jalr a5"))]
        self.assertFalse(run(g, "indirect-rom | ^main$ | 512")[0])
        # the rom annotation on a function with no ROM call fails (stale target)
        h = [("main", ("lw a4, 0x8(sp)", "jalr a4"))]
        self.assertFalse(run(h, "indirect-rom | ^main$ | 512")[0])

    def test_a_callee_saved_rom_pointer_survives_a_call_but_a_temporary_does_not(self):
        keep = [("main", ("lui s1, 0x1", "jal ra, 0x1 <leaf>", "jalr s1")), ("leaf", LEAF)]
        self.assertTrue(run(keep, "indirect-rom | ^main$ | 8")[0])
        lose = [("main", ("lui a5, 0x1", "jal ra, 0x1 <leaf>", "jalr a5")), ("leaf", LEAF)]
        self.assertFalse(run(lose, "indirect-rom | ^main$ | 8")[0])

    def test_the_handoff_and_caller_annotations_cover_non_constant_targets(self):
        f = [("main", ("lw a4, 0x8(sp)", "jalr a4"))]
        self.assertTrue(run(f, "indirect-handoff | ^main$ | 1")[0])
        two = [("main", ("lw a4, 0x8(sp)", "jalr a4", "jalr a4"))]
        self.assertFalse(run(two, "indirect-handoff | ^main$ | 1")[0])
        frag = [("main", ("jal ra, 0x1 <OUTLINED_FUNCTION_0>",)), ("OUTLINED_FUNCTION_0", ("jalr s1",))]
        self.assertTrue(run(frag, "indirect-caller | ^OUTLINED_FUNCTION_0$ | 64")[0])
        self.assertFalse(run(frag)[0])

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

    def test_direct_self_recursion_fails_unless_annotated(self):
        # M1: stack_depth.py drops a function's call to itself and every `<sym+off>` target; this gate keeps both
        f = [("main", ("addi sp, sp, -0x10", "jal ra, 0x1 <main>"))]
        ok, _t, _r, errors, _f = run(f)
        self.assertFalse(ok)
        self.assertIn("unannotated recursion: main -> main", errors[0])
        self.assertTrue(run(f, "recursion | ^main$ | 64")[0])
        g = [("main", ("addi sp, sp, -0x10", "jal ra, 0x1 <main+0x4>"))]
        self.assertFalse(run(g)[0])

    def test_a_loop_jump_inside_a_function_is_not_recursion_but_a_call_with_an_offset_is_an_edge(self):
        loop = [("main", ("addi sp, sp, -0x10", "j 0x1 <main>", "bnez a0, 0x1 <main+0x8>"))]
        self.assertTrue(run(loop)[0])
        f = [("main", ("addi sp, sp, -0x10", "jal ra, 0x1 <other+0x8>")), ("other", ("addi sp, sp, -0x40",))]
        ok, total, _r, _e, _f = run(f)
        self.assertEqual((ok, total), (True, 0x50))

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
