"""Host tests for tools/v3_bench_report.py against a log fixture."""
import os
import subprocess
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.normpath(os.path.join(HERE, "..", "..", "tools", "v3_bench_report.py"))
sys.path.insert(0, os.path.dirname(TOOL))
import v3_bench_report as rep  # noqa: E402

FIXTURE = os.path.join(HERE, "fixtures", "run-ok.log")


def load() -> str:
    with open(FIXTURE, encoding="utf-8") as f:
        return f.read()


class ConsoleTests(unittest.TestCase):
    LOG = (
        "noise\r\nup ms=1234\r\nok\r\n"
        "[c1 worker] up ms=1\nver kernel=lichen-v3 stage=- build=abc12345-dirty\n"
        "kernel: app worker ended\nok\n"
        "ps count=1\n"  # a record of another command: ignored while waiting for wdt
        "wdt enabled=0 timeout_ms=0 feeds=0 since_feed_ms=0\nok\n"
        "err reason=unknown_command\n"
    )

    def test_replies_with_noise_between_lines(self):
        r = rep.parse_console(self.LOG, ["up", "ver", "wdt", "clk"])
        self.assertEqual([c[2] for c in r], ["ok", "ok", "ok", "err:unknown_command"])
        self.assertEqual(r[0][1], [("up", {"ms": "1234"})])
        self.assertEqual(r[1][1][0][1]["build"], "abc12345-dirty")
        self.assertEqual(r[2][1][0][1]["enabled"], "0")

    def test_missing_terminator_and_missing_command(self):
        r = rep.parse_console("ipc sent=1 recv=1 dropped=0 syscalls=1\n", ["ipc", "up"])
        self.assertEqual([c[2] for c in r], ["missing", "missing"])

    def test_wrong_keys_or_order_are_not_records(self):
        for bad in ("up ms", "up ms=1 x=2", "up msec=1", "clk psram_hz=1 cpu_hz=2"):
            r = rep.parse_console(bad + "\nok\n", ["up"])
            self.assertEqual(r, [("up", [], "missing")], bad)

    def test_ok_alone_is_not_a_reply_and_lists_repeat(self):
        text = "ok\nps count=2\nproc pid=1 name=a state=run cycles=5\nproc pid=2 name=b state=ready cycles=0\nok\n"
        r = rep.parse_console(text, ["ps"])
        self.assertEqual((r[0][2], [t for t, _ in r[0][1]]), ("ok", ["ps", "proc", "proc"]))


class ParseTests(unittest.TestCase):
    def test_fixture_is_clean(self):
        r = rep.parse(load())
        self.assertEqual((r.build_id, r.platform, r.end), ("151b0540", "esp32p4", "ok"))
        self.assertEqual(len(r.checks), 8)
        self.assertEqual(rep.verdict(r, rep.DEFAULT_REQUIRED), [])

    def test_first_end_wins_over_later_noise(self):
        self.assertEqual(rep.parse(load()).end, "ok")

    def test_crlf_and_ansi_are_tolerated(self):
        text = load().replace("\n", "\r\n").replace("CHECK c6.en", "\x1b[0;32mCHECK c6.en")
        r = rep.parse(text)
        self.assertIn("c6.en", [c[0] for c in r.checks])

    def test_missing_end_is_a_failure_naming_the_last_begin(self):
        text = load().split("CHECK l2.cache")[0]
        problems = rep.verdict(rep.parse(text), rep.DEFAULT_REQUIRED)
        self.assertTrue(any("no END" in p and "l2" in p for p in problems), problems)

    def test_a_fail_line_fails_the_run(self):
        text = load().replace("CHECK c6.en PASS", "CHECK c6.en FAIL")
        problems = rep.verdict(rep.parse(text), rep.DEFAULT_REQUIRED)
        self.assertTrue(any(p.startswith("FAIL c6.en") for p in problems))

    def test_missing_required_id(self):
        text = load().replace("CHECK l2.fit", "CHECK l2.other")
        self.assertIn("missing l2.fit", rep.verdict(rep.parse(text), rep.DEFAULT_REQUIRED))

    def test_end_fatal_and_no_banner(self):
        problems = rep.verdict(rep.parse("FATAL trap mcause=0x2\nEND fatal\n"), [])
        self.assertEqual(problems, ["no banner", "END fatal"])


class HalfTests(unittest.TestCase):
    """review-659-2a L1: a check half named in the banner must show its own rows, not only the shared preamble."""

    def half(self, name, extra=""):
        text = load().replace("platform esp32p4 abi 1", f"platform esp32p4 abi 1 {name}", 1)
        return text.replace("\nEND ok", f"\n{extra}END ok", 1)

    def test_the_banner_names_the_half(self):
        self.assertEqual(rep.parse(self.half("check-a")).half, "check-a")
        self.assertEqual(rep.parse(load()).half, "")

    def test_a_half_with_only_preamble_rows_fails(self):
        for name, ids in rep.HALF_REQUIRED.items():
            problems = rep.verdict(rep.parse(self.half(name)), rep.DEFAULT_REQUIRED)
            self.assertEqual(problems, [f"missing {i}" for i in ids], name)

    def test_a_half_with_its_own_rows_passes(self):
        for name, ids in rep.HALF_REQUIRED.items():
            rows = "".join(f"CHECK {i} PASS ok\n" for i in ids)
            self.assertEqual(rep.verdict(rep.parse(self.half(name, rows)), rep.DEFAULT_REQUIRED), [], name)


PROD = os.path.join(HERE, "fixtures", "prod-ok.log")


def load_prod() -> str:
    with open(PROD, encoding="utf-8") as f:
        return f.read()


class ProdTests(unittest.TestCase):
    """#659 review M4: the persistent kernel's bench run (fixture from the 2026-11-28 prod run, trimmed)."""

    def problems(self, text):
        return rep.verdict_prod(rep.parse_prod(text))

    def test_fixture_is_clean(self):
        r = rep.parse_prod(load_prod())
        self.assertEqual((r.build_id, r.ready), ("c668a736-dirty", 2))
        self.assertEqual([(a, h) for a, h, _ in r.ends], [("rogue", "exit 0")])
        self.assertEqual(self.problems(load_prod()), [])

    def test_a_check_banner_is_not_prod(self):
        text = load_prod().replace("abi 1 prod", "abi 1 check")
        self.assertIn("no prod banner", self.problems(text))

    def test_no_kernel_ready(self):
        self.assertIn("no 'kernel ready'", self.problems(load_prod().replace("kernel ready", "kernel not ready")))

    def test_rogue_must_end_with_exit_0(self):
        text = load_prod().replace("ended: exit 0", "ended: fault cause 7 pc 0x4ff60010 tval 0x00000010")
        self.assertTrue(any(p.startswith("rogue ended: fault") for p in self.problems(text)))
        self.assertIn("rogue never ended", self.problems(load_prod().replace("kernel: app rogue ended", "x")))

    def test_the_worker_must_go_on_after_the_rogue(self):
        text = load_prod().replace("[c1 worker] w\n", "", 4)
        self.assertTrue(any("worker printed 1 lines" in p for p in self.problems(text)))

    def test_a_worker_end_fails(self):
        text = load_prod().replace("load-ram: followed", "kernel: app worker ended: exit 7 at tick 9000\nload-ram: followed")
        self.assertIn("worker ended: exit 7", self.problems(text))

    def test_stop_fault_and_panic_lines_fail(self):
        for line in [
            "KERNEL STOP code 0: core 0 parked",
            "KERNEL FAULT core 1 mcause=0x7 mepc=0x4ff10000 mtval=0x0",
            "KERNEL PANIC: oops",
            "core1: exit code 5; core 0 ends the run",
            "kernel: core 1 stopped with code 5",
        ]:
            text = load_prod().replace("load-ram: followed", line + "\nload-ram: followed")
            self.assertTrue(any(p.startswith("stop line") for p in self.problems(text)), line)

    def test_cli(self):
        ok = subprocess.run([sys.executable, "-I", TOOL, "--prod", PROD], capture_output=True, text=True)
        self.assertEqual(ok.returncode, 0, ok.stdout)
        self.assertIn("RESULT: PASS", ok.stdout)
        # a prod log judged as a check run fails: no END, no CHECK rows
        self.assertEqual(subprocess.run([sys.executable, "-I", TOOL, PROD], capture_output=True).returncode, 1)


class CliTests(unittest.TestCase):
    def run_cli(self, *args):
        return subprocess.run([sys.executable, "-I", TOOL, *args], capture_output=True, text=True)

    def test_exit_codes(self):
        ok = self.run_cli(FIXTURE)
        self.assertEqual(ok.returncode, 0, ok.stdout)
        self.assertIn("RESULT: PASS", ok.stdout)
        self.assertEqual(self.run_cli(FIXTURE, "--require", "nope").returncode, 1)
        self.assertEqual(self.run_cli("/nonexistent/log").returncode, 2)
        self.assertEqual(self.run_cli().returncode, 2)


if __name__ == "__main__":
    unittest.main()
