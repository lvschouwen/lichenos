"""stack_depth.py on synthetic objdump text (rev-624d H1)."""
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
        d, path, rec, ind = sd.depth(self.f, "kmain")
        self.assertEqual(d, 0x80 + 0x100 + 0x2000 - 0x2C0 + 0x10)
        self.assertEqual(path, ["kmain", "init", "new"])
        self.assertEqual((rec, ind), (1, 1))


if __name__ == "__main__":
    unittest.main()
