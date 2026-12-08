"""Every PERF line the kernel prints is named like its entry in perf/targets.toml (#663).

A bare `syscall.local` next to a `kernel.syscall.local` target made the report skip the metric silently. Only names
written as a literal in a `PERF <name>` format string are checked; `{name}` placeholders are skipped.
"""
import pathlib
import re
import tomllib
import unittest

V3 = pathlib.Path(__file__).resolve().parent.parent
TARGETS = set(tomllib.loads((V3 / "perf" / "targets.toml").read_text()))
NAME = re.compile(r'PERF ([a-z][a-z0-9_.]*) ')
# bringup_pmp::print_perf and bringup_fwd::perf_line take the metric as an argument
ARG = re.compile(r'(?:print_perf|perf_line)\(\s*"([a-z][a-z0-9_.]*)"')


def emitted():
    for f in sorted((V3 / "kernel" / "src").rglob("*.rs")):
        text = f.read_text()
        for n, line in enumerate(text.splitlines(), 1):
            if line.lstrip().startswith("//"):
                continue
            for m in NAME.finditer(line):
                yield f.relative_to(V3), n, m.group(1)
        for m in ARG.finditer(text):
            yield f.relative_to(V3), text.count("\n", 0, m.start()) + 1, m.group(1)


class PerfNames(unittest.TestCase):
    def test_no_bare_name_with_a_kernel_target(self):
        bad = [
            f"{f}:{n}: PERF {name} (targets.toml has kernel.{name})"
            for f, n, name in emitted()
            if name not in TARGETS and f"kernel.{name}" in TARGETS
        ]
        self.assertEqual(bad, [])

    def test_the_c663_run4_metrics_are_emitted(self):
        names = {name for _, _, name in emitted()}
        for want in ("kernel.fault_containment", "boot.kernel_ready", "kernel.syscall.local"):
            self.assertIn(want, names)
            self.assertIn(want, TARGETS)


if __name__ == "__main__":
    unittest.main()
