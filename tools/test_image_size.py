import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import image_size as im  # noqa: E402
import check_image as ci  # noqa: E402


class Names(unittest.TestCase):
    def test_legacy(self):
        self.assertEqual(im.demangle("_ZN4core3fmt5write17h0123456789abcdefE"), "core::fmt::write")

    def test_v0(self):
        self.assertEqual(im.demangle("_RNvNtCsjqhBazWg8_13lichen_kernel5sched7KERNELS"), "lichen_kernel::sched::KERNELS")

    def test_plain(self):
        self.assertEqual(im.demangle("trap_handler"), "trap_handler")


class Regions(unittest.TestCase):
    def test_l2mem_is_not_psram(self):
        self.assertEqual(im.region_of(ci.MAP["load"], False, ".text"), "load")
        self.assertEqual(im.region_of(ci.MAP["noload"], True, ".bss"), "noload")
        self.assertEqual(im.region_of(0x48300000, False, ".text"), "psram")
        self.assertEqual(im.region_of(ci.KCOLD_BASE, False, ".text.kcold"), "kcold")

    def test_noload_headroom_depends_on_the_kind_of_image(self):
        def headroom(extra):
            elf = {"sections": [(".bss", ci.SHT_NOBITS, 3, ci.MAP["noload"], 0x20000)] + extra, "symbols": []}
            return im.summarise(elf)["limits"]["noload_headroom"]

        self.assertEqual(headroom([]), 0x20000, "prod: up to the L2 cache carve")
        self.assertEqual(headroom([(".udata", ci.SHT_NOBITS, 3, 0x4FF70000, 0x1000)]), 0, "check: up to the slots")

    def test_summary_of_a_synthetic_elf(self):
        elf = {"sections": [(".text", 1, 6, ci.MAP["load"], 100), (".bss", ci.SHT_NOBITS, 3, ci.MAP["noload"], 50)],
               "symbols": [("f", ci.MAP["load"], 60, 2, 1)]}
        s = im.summarise(elf)
        self.assertEqual((s["regions"]["load"], s["regions"]["noload"]), (100, 50))
        self.assertEqual(s["sections"][0]["unattributed"], 40)
        self.assertEqual(s["limits"]["headroom_flash_boot"], ci.LOAD_LIMIT - (ci.MAP["load"] + 100))


if __name__ == "__main__":
    unittest.main()
