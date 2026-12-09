import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import decode_crash as dc  # noqa: E402

LOG = ("lichen-v3 abc12345 platform esp32p4 abi 12 prod\n"
       "KERNEL FAULT (U trap) mcause=0x00000002 (illegal instruction code 2 mpp 0 mpil 0) mepc=0x4ff01234 mtval=0x0 ra=0x4ff01300\n")


class Decode(unittest.TestCase):
    def archive(self, ident, body=b"x"):
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, True)
        os.makedirs(os.path.join(d, ident))
        with open(os.path.join(d, ident, "kernel.elf"), "wb") as f:
            f.write(b"junk" + body)
        return d

    def test_no_crash_is_fine(self):
        self.assertEqual(dc.decode("boot ok\n", None, None, None, "/nonexistent")[0], 0)

    def test_banner_names_the_build(self):
        b = dc.last_banner(LOG)
        self.assertEqual((b.group(1), b.group(4)), ("abc12345", "prod"))

    def test_other_build_is_refused(self):
        code, rep = dc.decode(LOG, None, None, None, self.archive("zzzzzzzz", b"zzzzzzzz"))
        self.assertEqual(code, 1)
        self.assertIn("no ELF for build id abc12345", rep["error"])

    def test_an_elf_without_the_id_is_refused(self):
        a = self.archive("abc12345", b"nothing here")
        code, rep = dc.decode(LOG, None, None, os.path.join(a, "abc12345", "kernel.elf"), a)
        self.assertEqual(code, 1)
        self.assertIn("does not carry", rep["error"])

    def test_missing_banner_refuses(self):
        code, rep = dc.decode("KERNEL FAULT mepc=0x4ff00000\n", None, None, None, "/nonexistent")
        self.assertEqual(code, 1)
        self.assertIn("no boot banner", rep["error"])

    def test_matching_elf_is_found(self):
        a = self.archive("abc12345", b"..abc12345..")
        self.assertEqual(len(dc.candidates("abc12345", a, repo="/nonexistent")), 1)

    def test_addresses_and_exception_are_parsed(self):
        line = dc.crash_lines(LOG)[0]
        self.assertEqual([m.group(2) for m in dc.ADDR.finditer(line)], ["0x4ff01234", "0x4ff01300"])
        self.assertEqual(dc.EXC.search(line).group(2), "illegal instruction code 2 mpp 0 mpil 0")


if __name__ == "__main__":
    unittest.main()
