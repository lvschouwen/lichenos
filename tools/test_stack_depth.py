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

    def test_a_trampolined_entry_is_charged_only_where_its_trampoline_is_called(self) -> None:
        # #852: entry 1 (0x7d0) has trampoline 1, called from `rare` only; kmain's worst path is `hot` (0x100).
        dis = DIS_COLD.replace("80000004:      \tjalr\ta5", "80000004:      \tjal\t0x80000300 <hot>\n"
                               "80000008:      \tjal\t0x80000400 <rare>") + """
80000300 <hot>:
80000300:      \taddi\tsp, sp, -0x100
80000304:      \tret

80000400 <rare>:
80000400:      \taddi\tsp, sp, -0x10
80000404:      \tjal\t0x80000500 <__kcold_tramp_1>

80000500 <__kcold_tramp_1>:
80000500:      \taddi\tsp, sp, -0x10
80000504:      \tjalr\ta5
"""
        funcs = sd.parse(dis.splitlines())
        # entry 2 has no trampoline: still charged globally (fail closed), 0x40
        self.assertEqual(sd.link_trampolines(funcs), {"__kcold_entry_2"})
        # kmain 0x80 + max(hot 0x100, rare 0x10 + tramp 0x10 + entry 0x7d0) + the tramp's indirect jalr + entry 2
        want = 0x80 + 0x10 + 0x10 + 0x7D0 + sd.INDIRECT_ALLOWANCE + 0x40
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want}"]), 0, out.getvalue())
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want - 1}"]), 1, out.getvalue())
        self.assertIn("__kcold_entry_2", out.getvalue())

    def test_a_trampoline_whose_address_is_taken_is_charged_globally(self) -> None:
        # #852, fail closed: `hot` builds trampoline 1's address (auipc + addi) and calls through it; the tool follows
        # no indirect call, so entry 1 is added to kmain as before trampolines (the old bound), not only under `rare`.
        dis = DIS_COLD.replace("80000004:      \tjalr\ta5", "80000004:      \tjal\t0x80000300 <hot>") + """
80000300 <hot>:
80000300:      \taddi\tsp, sp, -0x100
80000304:      \tauipc\ta5, 0x0
80000308:      \taddi\ta5, a5, 0x1fc
8000030c:      \tjalr\ta5

80000500 <__kcold_tramp_1>:
80000500:      \taddi\tsp, sp, -0x10
80000504:      \tjalr\ta5
"""
        lines = dis.splitlines()
        self.assertEqual(sd.taken_trampolines(lines), {"__kcold_tramp_1"})
        funcs = sd.parse(lines)
        want = 0x80 + 0x100 + sd.INDIRECT_ALLOWANCE + 0x7D0
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want}"], sd.taken_trampolines(lines)), 0)
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want - 1}"], sd.taken_trampolines(lines)), 1)
        # the same trampoline named by a data word (a function pointer in .data) is taken too
        self.assertEqual(sd.taken_trampolines(DIS_COLD.splitlines() + lines[-3:], {0x80000500}), {"__kcold_tramp_1"})
        # and with neither, nothing is taken
        self.assertEqual(sd.taken_trampolines(DIS_COLD.splitlines() + lines[-3:]), set())

    def test_a_trampoline_nothing_calls_directly_is_charged_globally(self):
        # review-852 L1: a trampoline with no direct caller is reached some other way: entry 1 charged on kmain
        dis = DIS_COLD + "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n80000504:      \tjalr\ta5\n"
        funcs = sd.parse(dis.splitlines())
        self.assertEqual(sd.link_trampolines(funcs), {"__kcold_entry_1", "__kcold_entry_2"})

    def test_data_words_reads_the_allocated_data_sections_of_an_elf(self):
        # review-852 L1: a vtable word naming a trampoline, in .rodata of a real ELF32 (not in .text, not unallocated)
        import struct
        import tempfile
        from test_kcold_pack import mini_elf
        elf = mini_elf({b".text": (0x80000000, struct.pack("<I", 0x80000500), 6),
                        b".rodata": (0x80001000, struct.pack("<II", 1, 0x80000500), 2),
                        b".comment": (0, struct.pack("<I", 0x80000600), 0)})
        with tempfile.NamedTemporaryFile(suffix=".elf") as f:
            f.write(elf)
            f.flush()
            words = sd.data_words(f.name)
        self.assertIn(0x80000500, words)
        self.assertNotIn(0x80000600, words, "an unallocated section is not data the kernel reads")
        self.assertEqual(words, {1, 0x80000500}, "the code word is not data")

    def test_only_a_far_call_or_a_tail_call_drops_the_address(self):
        def taken(first, jump):
            dis = (f"7ffff500 <far>:\n7ffff500:      \t{first}\n7ffff504:      \t{jump} <__kcold_tramp_1>\n"
                   "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n")
            return sd.taken_trampolines(dis.splitlines())

        # review-852 L6: s0 keeps the trampoline's address after the call, so another path may call through it
        self.assertEqual(taken("auipc\ts0, 0x1", "jalr\tra, 0x0(s0)"), {"__kcold_tramp_1"})
        self.assertEqual(taken("auipc\ts0, 0x1", "jalr\t0x0(s0)"), {"__kcold_tramp_1"})
        self.assertEqual(taken("auipc\tt0, 0x1", "jalr\tt0, 0x0(t0)"), {"__kcold_tramp_1"})
        # far call and tail calls
        self.assertEqual(taken("auipc\tra, 0x1", "jalr\tra, 0x0(ra)"), set())
        self.assertEqual(taken("auipc\tt1, 0x1", "jr\t0x0(t1)"), set())
        self.assertEqual(taken("auipc\tt1, 0x1", "jalr\tzero, 0x0(t1)"), set())

    def test_a_far_direct_call_is_not_a_taken_address(self):
        # `auipc ra, 0x0` + `jalr 0x100(ra)` or `jalr 0(ra)` to trampoline 1 is a call (parse follows it), not a pointer
        dis = DIS_COLD.replace("80000004:      \tjalr\ta5", "80000004:      \tauipc\tra, 0x0\n"
                               "80000008:      \tjalr\t0x4fc(ra) <__kcold_tramp_1>")
        dis += "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n80000504:      \tjalr\ta5\n"
        lines = dis.splitlines()
        self.assertEqual(sd.taken_trampolines(lines), set())
        # the bare auipc alone equal to the trampoline (`jalr 0(ra)`): the case seen in sys-dev-prod's reaper::ctl
        exact = ("7ffff500 <far>:\n7ffff500:      \tauipc\tra, 0x1\n7ffff504:      \tjalr\t0x0(ra) <__kcold_tramp_1>\n"
                 "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n")
        self.assertEqual(sd.taken_trampolines(exact.splitlines()), set())
        self.assertEqual(sd.taken_trampolines(exact.replace("jalr\t0x0(ra)", "sw\tra, 0x0(sp)").splitlines()),
                         {"__kcold_tramp_1"}, "kept, not jumped through: a pointer")
        # the same auipc kept in a register that is not jumped through right away is a pointer
        kept = DIS_COLD.replace("80000004:      \tjalr\ta5", "80000004:      \tauipc\ta0, 0x0\n"
                                "80000008:      \taddi\ta0, a0, 0x4fc")
        kept += "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n"
        self.assertEqual(sd.taken_trampolines(kept.splitlines()), {"__kcold_tramp_1"})

    def test_a_page_base_overwritten_by_its_addi_is_not_a_taken_address(self):
        # #917: trampoline 1 on a 4 KiB boundary, and an unrelated `lui a0, <its page>; addi a0, a0, -0x694` building
        # a lower address: the bare page value never lives in a register, so it is no pointer to the trampoline
        def taken(*insns):
            body = "".join(f"7ffff{0x500 + 4 * i:03x}:      \t{x}\n" for i, x in enumerate(insns))
            dis = f"7ffff500 <far>:\n{body}\n80001000 <__kcold_tramp_1>:\n80001000:      \taddi\tsp, sp, -0x10\n"
            return sd.taken_trampolines(dis.splitlines())

        self.assertEqual(taken("lui\ta0, 0x80001", "addi\ta0, a0, -0x694"), set())
        self.assertEqual(taken("lui\ta0, 0x80001", "c.addi\ta0, 0x10"), set())
        # still a pointer: the page value itself (addi 0), kept in another register, or used before the addi
        self.assertEqual(taken("lui\ta0, 0x80001", "addi\ta0, a0, 0x0"), {"__kcold_tramp_1"})
        self.assertEqual(taken("lui\ta0, 0x80001", "addi\ta1, a0, -0x694"), {"__kcold_tramp_1"})
        self.assertEqual(taken("lui\ta0, 0x80001", "sw\ta0, 0x0(sp)"), {"__kcold_tramp_1"})

    def test_a_trampoline_at_the_sum_of_a_page_base_and_its_addi_is_taken(self):
        # gate review of #917: skipping the overwritten page value must not lose the sum, in every form that builds it
        def taken(*insns):
            body = "".join(f"7ffff{0x500 + 4 * i:03x}:      \t{x}\n" for i, x in enumerate(insns))
            dis = f"7ffff500 <far>:\n{body}\n80000f80 <__kcold_tramp_1>:\n80000f80:      \taddi\tsp, sp, -0x10\n"
            return sd.taken_trampolines(dis.splitlines())

        self.assertEqual(taken("lui\ta0, 0x80001", "addi\ta0, a0, -0x80"), {"__kcold_tramp_1"})
        self.assertEqual(taken("lui\ta0, 0x80001", "c.addi\ta0, -0x80"), {"__kcold_tramp_1"})
        # auipc at 0x7ffff500 + 0x2000 = 0x80001500, then -0x580 = 0x80000f80
        self.assertEqual(taken("auipc\ta0, 0x2", "addi\ta0, a0, -0x580"), {"__kcold_tramp_1"})
        self.assertEqual(taken("auipc\ta0, 0x2", "c.addi\ta0, -0x580"), {"__kcold_tramp_1"})
        # and a sum that misses it is not
        self.assertEqual(taken("lui\ta0, 0x80001", "c.addi\ta0, -0x7c"), set())

    def test_an_entry_charged_once_not_twice_when_its_trampoline_is_on_the_worst_path(self) -> None:
        # entry 1's only trampoline is called directly by kmain: it is on the path, not added again globally
        dis = DIS_COLD.replace("80000004:      \tjalr\ta5", "80000004:      \tjal\t0x80000500 <__kcold_tramp_1>")
        dis = dis.replace("80000200 <__kcold_entry_2>:\n80000200:      \taddi\tsp, sp, -0x40\n80000204:      \tret\n", "")
        dis += "\n80000500 <__kcold_tramp_1>:\n80000500:      \taddi\tsp, sp, -0x10\n80000504:      \tjalr\ta5\n"
        funcs = sd.parse(dis.splitlines())
        want = 0x80 + 0x10 + 0x7D0 + sd.INDIRECT_ALLOWANCE
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want}"]), 0, out.getvalue())
            self.assertEqual(sd.check(funcs, "k.elf", [f"kmain={want - 1}"]), 1, out.getvalue())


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
