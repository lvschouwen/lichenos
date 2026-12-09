"""stack_depth.py on synthetic objdump text (rev-624d H1, #731)."""
import contextlib
import io
import os
import stat
import tempfile
import unittest

import stack_depth as sd

DIS = """
80000000 <kmain>:
80000000:      	addi	sp, sp, -0x80
80000004:      	auipc	ra, 0x0
80000008:      	jalr	0x10(ra) <init>
8000000c:      	jal	0x80000040 <kmain+0x40>
80000010:      	jalr	a5

80000020 <init>:
80000020:      	addi	sp, sp, -0x100
80000022:      	lui	a0, 0x2
80000024:      	addi	a0, a0, -0x2c0
80000026:      	sub	sp, sp, a0
80000028:      	j	0x80000060 <new>
8000002c:      	addi	sp, sp, 0x100

80000060 <new>:
80000060:      	addi	sp, sp, -0x10
80000062:      	jal	0x80000000 <kmain>
80000064:      	ret
"""


class StackDepth(unittest.TestCase):
    def setUp(self) -> None:
        self.f = sd.parse(DIS.splitlines())

    def test_frames(self) -> None:
        self.assertEqual(self.f["kmain"][0], 0x80)
        self.assertEqual(self.f["init"][0], 0x100 + 0x2000 - 0x2C0, "lui/addi/sub form, increments ignored")
        self.assertEqual(self.f["new"][0], 0x10)

    def test_calls(self) -> None:
        self.assertEqual(self.f["kmain"][1], {"init"}, "a jump inside itself is no call")
        self.assertEqual(self.f["kmain"][2], 1, "jalr a5 is indirect")
        self.assertEqual(self.f["init"][1], {"new"}, "a tail call counts")

    def test_depth_follows_the_deepest_path_and_skips_recursion(self) -> None:
        d, path, rec, ind, untracked = sd.depth(self.f, "kmain")
        self.assertEqual(d, 0x80 + 0x100 + 0x2000 - 0x2C0 + 0x10)
        self.assertEqual(path, ["kmain", "init", "new"])
        self.assertEqual((rec, ind, untracked), (1, 1, []))


# #731: a trap entry with a large frame by a register the tool cannot follow, and a path through a function pointer.
DIS731 = """
80000000 <kmain>:
80000000:      	addi	sp, sp, -0x100
80000004:      	jal	0x80000020 <work>

80000020 <work>:
80000020:      	addi	sp, sp, -0x40
80000024:      	jalr	a5
80000028:      	ret

80000040 <trap_entry>:
80000040:      	addi	sp, sp, -0x50
80000044:      	sub	sp, sp, a2
80000048:      	ret
"""


DIS_COLD = """
80000000 <kmain>:
80000000:      	addi	sp, sp, -0x80
80000004:      	jalr	a5

80000100 <__kcold_entry_1>:
80000100:      	addi	sp, sp, -0x7d0
80000104:      	ret

80000200 <__kcold_entry_2>:
80000200:      	addi	sp, sp, -0x40
80000204:      	ret
"""


class ColdEntries(unittest.TestCase):
    """#793: the trampoline's indirect jalr hides the cold entry, so the deepest one is added to the kmain root."""

    def test_the_deepest_cold_entry_is_added_to_a_kmain_root(self) -> None:
        funcs = sd.parse(DIS_COLD.splitlines())
        self.assertEqual(sd.cold_depth(funcs), (0x7D0, "__kcold_entry_1"))
        # kmain 0x80 + the indirect allowance + the cold entry
        want = 0x80 + sd.INDIRECT_ALLOWANCE + 0x7D0
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want}"]), 0, out.getvalue())
            # one byte less fails: before the fix the cold part was not counted at all and this passed
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want - 1}"]), 1, out.getvalue())
        self.assertIn("__kcold_entry_1", out.getvalue())

    def test_no_cold_entry_changes_nothing(self) -> None:
        funcs = sd.parse(DIS_COLD.splitlines()[:5])
        self.assertEqual(sd.cold_depth(funcs), (0, None))


class Gate(unittest.TestCase):
    """main() end to end, with a fake objdump that prints the synthetic disassembly (the ELF argument is its file)."""

    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.objdump = os.path.join(self.dir.name, "objdump")
        with open(self.objdump, "w") as f:
            f.write('#!/bin/sh\nfor a; do last=$a; done\ncat "$last"\n')
        os.chmod(self.objdump, stat.S_IRWXU)
        self.elf = os.path.join(self.dir.name, "kernel.elf")
        with open(self.elf, "w") as f:
            f.write(DIS731)

    def run_main(self, *specs: str) -> tuple:
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            rc = sd.main(["stack_depth.py", self.objdump, self.elf, *specs])
        return rc, out.getvalue()

    def test_a_missing_first_root_is_an_error_unless_optional(self) -> None:
        rc, out = self.run_main("kmain=0x10000", "kmain1=0x10000")
        self.assertEqual(rc, 2, out)
        self.assertIn("kmain1", out)
        rc, out = self.run_main("kmain=0x10000", "?kmain1=0x10000")
        self.assertEqual(rc, 0, out)
        self.assertIn("kmain1", out, "a skipped optional spec is still named")

    def test_an_untracked_sub_sp_fails(self) -> None:
        rc, out = self.run_main("kmain+trap_entry=0x10000")
        self.assertEqual(rc, 1, out)
        self.assertIn("trap_entry", out)
        rc, out = self.run_main("kmain=0x10000")
        self.assertEqual(rc, 0, "a root that cannot reach the untracked frame is unaffected\n" + out)

    def test_indirect_calls_add_a_fixed_allowance(self) -> None:
        # kmain 0x100 + work 0x40 = 0x140, plus the allowance for work's `jalr a5`.
        d = 0x140 + sd.INDIRECT_ALLOWANCE
        self.assertEqual(sd.INDIRECT_ALLOWANCE, 1024)
        self.assertEqual(self.run_main(f"kmain={d}")[0], 0)
        rc, out = self.run_main(f"kmain={d - 1}")
        self.assertEqual(rc, 1, out)

    def test_a_tracked_register_overwritten_is_untracked_again(self) -> None:
        # rev-628 L1: `li a2, 16` then `mv a2, a0` leaves a2 unknown; the sub must not count 16.
        dis = """
80000000 <f>:
80000000:      	addi	sp, sp, -0x10
80000004:      	li	a2, 0x10
80000008:      	mv	a2, a0
8000000c:      	sub	sp, sp, a2
"""
        self.assertEqual(sd.parse(dis.splitlines())["f"][3], ["a2"])
        dis2 = dis.replace("mv\ta2, a0", "sw\ta2, 0x0(sp)")
        self.assertEqual(sd.parse(dis2.splitlines())["f"][0], 0x20, "a store reads a2, it does not write it")

    def test_a_missing_root_wins_over_an_overrun(self) -> None:
        self.assertEqual(self.run_main("kmain=0x10", "nothere=0x10")[0], 2)


if __name__ == "__main__":
    unittest.main()
