import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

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


SOURCE = """int beta(int x)
{
    return x * 3;
}
int main(void)
{
    return beta(1);
}
"""

# The real tool with the defect measured on the kernel ELF (#946), which no small ELF shows: the first answer for an
# address has no line. One real call per address, so that -a or its absence passes through.
FORGETFUL = """#!{python}
import re, subprocess, sys
i = sys.argv.index("-e") + 2
seen = set()
for a in sys.argv[i:]:
    o = subprocess.run([{tool!r}] + sys.argv[1:i] + [a], capture_output=True, text=True).stdout
    sys.stdout.write(o if a in seen else re.sub(r":[0-9]+", ":?", o))
    seen.add(a)
"""


class Symbols(unittest.TestCase):
    """Known .text addresses of a small ELF the host compiler builds, through the real addr2line."""

    @classmethod
    def setUpClass(cls):
        cls.tool = dc.find_addr2line()
        missing = [n for n, t in (("cc", shutil.which("cc")), ("nm", shutil.which("nm")), ("addr2line", cls.tool)) if not t]
        if missing:
            raise unittest.SkipTest(f"decode_crash symbol tests NOT run, missing: {', '.join(missing)}")
        cls.dir = tempfile.mkdtemp()
        cls.addClassCleanup(shutil.rmtree, cls.dir, True)
        src, cls.elf = os.path.join(cls.dir, "small.c"), os.path.join(cls.dir, "kernel.elf")
        with open(src, "w") as f:
            f.write(SOURCE + 'const char id[] = "abc12345";\n')
        subprocess.run(["cc", "-g", "-O0", "-o", cls.elf, src], check=True)
        nm = subprocess.run(["nm", cls.elf], capture_output=True, text=True, check=True).stdout
        cls.at = {n: "0x" + a for a, n in re.findall(r"^([0-9a-f]+) T (beta|main)$", nm, re.M)}

    def check(self, tool):
        log = f"KERNEL FAULT mepc={self.at['beta']} ra={self.at['main']}\n"
        with mock.patch.object(dc, "find_addr2line", return_value=tool):
            code, rep = dc.decode(log, "abc12345", None, self.elf, "/nonexistent")
        self.assertEqual((code, rep["note"]), (0, None))
        addrs = rep["frames"][0]["addrs"]
        self.assertRegex(addrs["mepc"]["at"][0], r"^beta at .*small\.c:[12]\b")
        self.assertRegex(addrs["ra"]["at"][0], r"^main at .*small\.c:[56]\b")

    def test_text_addresses_resolve_to_file_and_line(self):
        self.check(self.tool)

    def test_an_address_whose_first_answer_has_no_line_still_resolves(self):
        shim = os.path.join(self.dir, "forgetful")
        with open(shim, "w") as f:
            f.write(FORGETFUL.format(python=sys.executable, tool=self.tool))
        os.chmod(shim, 0o755)
        self.check(shim)


class Tool(unittest.TestCase):
    def test_a_missing_tool_is_said(self):
        with mock.patch.object(dc, "find_addr2line", return_value=None):
            sym, note = dc.symbolise("kernel.elf", ["0x4ff01234"])
        self.assertEqual(sym, {})
        rep = {"crash": True, "build_id": "x", "elf": "kernel.elf", "dirty": False, "note": note, "frames": []}
        self.assertIn("no addr2line found", dc.render(rep))

    def test_the_newest_installed_esp_tool_is_found(self):
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, True)
        for v in ("esp-9.1.0_20200101", "esp-15.2.0_20251204", "esp-14.2.0_20260121"):
            b = os.path.join(d, "tools", "riscv32-esp-elf", v, "riscv32-esp-elf", "bin")
            os.makedirs(b)
            open(os.path.join(b, "riscv32-esp-elf-addr2line"), "w").close()
        with mock.patch.dict(os.environ, {"IDF_TOOLS_PATH": d}), mock.patch.object(dc.shutil, "which", return_value=None):
            self.assertIn("esp-15.2.0_20251204", dc.find_addr2line())


if __name__ == "__main__":
    unittest.main()
