"""Every PERF line the kernel prints must parse (#689: a free-text tail made `disp.underruns` unreadable to
`perf_report.py` and `lichen-bench perf`, so its count was never recorded).

Reads each `"PERF ...` format literal in kernel/src, fills every `{...}` placeholder with a number and checks the
result with perf_report's own parser: a PERF line, no warning, every key a number.
"""
import re
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import perf_report as pr  # noqa: E402

KERNEL = Path(__file__).resolve().parent.parent / "kernel" / "src"
# A Rust string literal starting with PERF; `\` + newline + indentation is a continuation inside it.
LIT = re.compile(r'"(PERF (?:[^"\\]|\\.)*)"', re.S)
CONT = re.compile(r"\\\n\s*")
HOLE = re.compile(r"\{[^{}]*\}")


def perf_formats():
    out = []
    for f in sorted(KERNEL.rglob("*.rs")):
        for m in LIT.finditer(f.read_text()):
            fmt = CONT.sub("", m.group(1))
            if "=" in fmt:  # a PERF line's format; "PERF lines above" is a CHECK row's detail text
                out.append((f.relative_to(KERNEL.parent), fmt))
    return out


def rendered(fmt):
    # a metric placeholder becomes a name, a value placeholder a number
    return HOLE.sub("1", fmt)


class PerfLines(unittest.TestCase):
    def test_found_the_bench_lines(self):
        fmts = [f for _, f in perf_formats()]
        self.assertTrue(any(f.startswith("PERF disp.underruns ") for f in fmts), fmts)
        self.assertGreater(len(fmts), 10)

    def test_every_kernel_perf_line_parses(self):
        # Every line is a PERF line (key=value pairs only). Check-image lines may carry a text value (proc.account's
        # name=), which the parser skips with a warning; the #689 bench's lines carry numbers only.
        for path, fmt in perf_formats():
            got, warn = pr.parse_log(rendered(fmt))
            self.assertFalse([w for w in warn if "not a PERF line" in w], f"{path}: {fmt}")
            self.assertEqual(len(got), 1, f"{path}: {fmt}")
            if path.name == "gfxbench.rs":
                self.assertEqual(warn, [], f"{path}: {fmt}")

    def test_the_underrun_line(self):
        got, warn = pr.parse_log("PERF disp.underruns count=0 bench=0 sample_ms=500")
        self.assertEqual((got, warn), ({"disp.underruns": {"count": 0.0, "bench": 0.0, "sample_ms": 500.0}}, []))
        # the shape the badge printed (baefc4ec) is refused: this test pins why it had to change
        _, warn = pr.parse_log("PERF disp.underruns count=0 bench=0 sample_ms=500 (counts are watch sample periods)")
        self.assertEqual(len(warn), 1)


if __name__ == "__main__":
    unittest.main()
