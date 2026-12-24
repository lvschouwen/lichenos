"""Host tests for tools/v3_bench_report.py against a log fixture."""
import os
import subprocess
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.normpath(os.path.join(HERE, "v3_bench_report.py"))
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

    def test_the_clock_reply_has_the_temperatures_860(self):
        head = "clk cpu_hz=360000000 psram_hz=120000000\n"
        heat = "heat sensor=die mc=37400 peak_mc=52100 rise_mc=0\nheat sensor=board mc=0 peak_mc=0 rise_mc=0\n"
        (_, records, verdict), = rep.parse_console(head + heat + "ok\n", ["clk"])
        self.assertEqual((verdict, [tag for tag, _ in records]), ("ok", ["clk", "heat", "heat"]))
        self.assertEqual(records[1][1]["peak_mc"], "52100")
        # an image from before them
        (_, records, verdict), = rep.parse_console(head + "ok\n", ["clk"])
        self.assertEqual((verdict, len(records)), ("ok", 1))

    def test_the_boot_reply_has_apps_and_degraded_931(self):
        line = "boot slot=1 reset=poweron count=3 apps=none degraded=safe"
        r = rep.parse_console(line + "\nok\n", ["boot"])
        self.assertEqual((r[0][2], r[0][1][0][1]["degraded"]), ("ok", "safe"))
        short = rep.parse_console("boot slot=1 reset=poweron count=3\nok\n", ["boot"])
        self.assertEqual(short[0][2], "missing")

    def test_missing_terminator_and_missing_command(self):
        r = rep.parse_console("ipc sent=1 recv=1 dropped=0 syscalls=1\n", ["ipc", "up"])
        self.assertEqual([c[2] for c in r], ["missing", "missing"])

    def test_wrong_keys_or_order_are_not_records(self):
        for bad in ("up ms", "up ms=1 x=2", "up msec=1", "clk psram_hz=1 cpu_hz=2"):
            r = rep.parse_console(bad + "\nok\n", ["up"])
            self.assertEqual(r, [("up", [], "missing")], bad)

    def test_ipc_carries_an_idle_line_per_core(self):
        text = (
            "ipc sent=1 recv=1 dropped=0 syscalls=1\n"
            "idle core=0 kcycles=0 tick=0 bell=70 other=0 held=0 masked=0\n"
            "idle core=1 kcycles=2050 tick=6 bell=64 other=0 held=0 masked=0\nok\n"
        )
        r = rep.parse_console(text, ["ipc"])
        self.assertEqual((r[0][2], [t for t, _ in r[0][1]]), ("ok", ["ipc", "idle", "idle"]))
        self.assertEqual(r[0][1][2][1]["bell"], "64")

    def test_mem_carries_its_ecc_record_917(self):
        text = "mem pools=1 procs=0\necc errors=3 addr=0x00a80b4c bit=9\npool name=psram total=10 used=4 peak=5\nok\n"
        r = rep.parse_console(text, ["mem"])
        self.assertEqual(r[0][2], "ok")
        self.assertEqual([t for t, _ in r[0][1]], ["mem", "ecc", "pool"])
        self.assertEqual(r[0][1][1][1], {"errors": "3", "addr": "0x00a80b4c", "bit": "9"})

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


class StampedTwinTests(unittest.TestCase):
    """#779: every device line of a `*-stamped.log` twin opens with `[<s>.<us>] <cpu> `; the results must not change."""

    def twin(self, name):
        with open(os.path.join(HERE, "fixtures", name), encoding="utf-8") as f:
            return f.read()

    def test_the_check_log_twin_parses_identically(self):
        twin = self.twin("run-ok-stamped.log")
        self.assertIn("] p4.0 CHECK boot.hart PASS", twin)
        self.assertEqual(rep.parse(twin), rep.parse(load()))
        self.assertEqual(rep.verdict(rep.parse(twin), []), rep.verdict(rep.parse(load()), []))

    def test_the_prod_twins_parse_identically(self):
        for name, plain in (("prod-9apps-stamped.log", PROD), ("prod-0apps-stamped.log", PROD0)):
            with open(plain, encoding="utf-8") as f:
                self.assertEqual(rep.parse_prod(self.twin(name)), rep.parse_prod(f.read()), name)

    def test_only_a_prefix_at_the_line_start_counts(self):
        text = "lichen-v3 abc platform esp32p4\nnote [     0.000001] p4.0 END ok\n[ 1.5] p4.0 END ok\n"
        self.assertIsNone(rep.parse(text).end)
        self.assertEqual(rep.parse(text + "[     0.000009] p4.0 END ok\n").end, "ok")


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

    def test_check_b_without_the_hostile_summary_fails(self):
        # #623: check-b runs the hostile-app suite; a log that never reached hostile.summary is not a pass.
        rows = "CHECK proc.run PASS ok\nCHECK iso.summary PASS ok\n"
        problems = rep.verdict(rep.parse(self.half("check-b", rows)), rep.DEFAULT_REQUIRED)
        self.assertEqual(problems, ["missing hostile.summary"])



# The 2026-11-28 prod run of #659 W2 A with the serve.rs reaper hook (db36835f, 60 s, trimmed): 9 apps from PSRAM, the
# rogue's exit and its reap (`without_reap` drops that line).
PROD = os.path.join(HERE, "fixtures", "prod-9apps.log")
REAP = "kernel: app rogue reaped, PSRAM in use 1024 KB in 16 blocks\n"


def load_prod() -> str:
    with open(PROD, encoding="utf-8") as f:
        return f.read()


def without_reap(text: str) -> str:
    assert REAP in text
    return text.replace(REAP, "", 1)


class ProdTests(unittest.TestCase):
    """#659 review M4, W2 A: the persistent kernel's bench run: 8 resident workers and the rogue, from PSRAM."""

    def problems(self, text):
        return rep.verdict_prod(rep.parse_prod(text))

    def test_the_bench_run_is_clean(self):
        r = rep.parse_prod(load_prod())
        self.assertEqual((r.build_id, r.ready), ("db36835f", 9))
        self.assertEqual([(a, h) for a, h, _ in r.ends], [("rogue", "exit 0")])
        self.assertEqual(self.problems(load_prod()), [])

    def test_without_the_reap_it_fails(self):
        self.assertEqual(self.problems(without_reap(load_prod())), ["rogue never reaped"])

    def test_a_reap_must_give_back_one_apps_psram(self):
        # review-659-2c-hook L1: 9 apps in 1152 KB / 18 blocks, so the rogue's reap leaves 1024 KB in 16.
        for bad in ["1152 KB in 18 blocks", "1024 KB in 17 blocks", "896 KB in 14 blocks"]:
            text = load_prod().replace("reaped, PSRAM in use 1024 KB in 16 blocks", "reaped, PSRAM in use " + bad)
            self.assertTrue(any(p.startswith("rogue reap left") for p in self.problems(text)), bad)
        bare = load_prod().replace(", PSRAM in use 1024 KB in 16 blocks", "")
        self.assertIn("rogue reap without PSRAM figures", self.problems(bare))

    def test_a_reap_before_the_end_does_not_count(self):
        text = without_reap(load_prod()).replace("kernel ready", REAP + "kernel ready")
        self.assertIn("rogue never reaped", self.problems(text))

    def test_fewer_apps_fail(self):
        text = load_prod().replace("kernel ready: 9 apps", "kernel ready: 2 apps")
        self.assertIn("kernel ready with 2 apps (want 9)", self.problems(text))

    def test_a_check_banner_is_not_prod(self):
        text = load_prod().replace("abi 1 prod", "abi 1 check")
        self.assertIn("no prod banner", self.problems(text))

    def test_no_kernel_ready(self):
        text = load_prod().replace("kernel ready", "kernel not ready")
        self.assertIn("no 'kernel ready'", self.problems(text))

    def test_rogue_must_end_with_exit_0(self):
        text = load_prod().replace("ended: exit 0", "ended: fault cause 7 pc 0x4ff60010 tval 0x00000010")
        self.assertTrue(any(p.startswith("rogue ended: fault") for p in self.problems(text)))
        self.assertIn("rogue never ended", self.problems(without_reap(load_prod()).replace("kernel: app rogue ended", "x")))

    def test_every_resident_must_go_on_after_the_rogue(self):
        text = load_prod().replace("[c1 worker6] w\n", "", 2)
        self.assertTrue(any("7 workers printed 2 lines" in p for p in self.problems(text)))

    def test_a_worker_end_fails(self):
        text = load_prod().replace(
            "load-ram: followed", "kernel: app worker3 ended: exit 7 at tick 9000\nload-ram: followed"
        )
        self.assertIn("worker3 ended: exit 7", self.problems(text))

    def test_stop_fault_and_panic_lines_fail(self):
        for line in [
            "KERNEL STOP code 0: core 0 parked",
            "KERNEL FAULT core 1 mcause=0x7 mepc=0x4ff10000 mtval=0x0",
            "KERNEL PANIC: oops",
            "core1: exit code 5; core 0 ends the run",
            "kernel: core 1 stopped with code 5",
            "kernel: app worker2 refused by core 1 (slot busy)",
        ]:
            text = load_prod().replace("load-ram: followed", line + "\nload-ram: followed")
            self.assertTrue(any(p.startswith("stop line") for p in self.problems(text)), line)

    def test_cli(self):
        ok = subprocess.run([sys.executable, "-I", TOOL, "--prod-apps", PROD], capture_output=True, text=True)
        self.assertEqual(ok.returncode, 0, ok.stdout)
        self.assertIn("RESULT: PASS", ok.stdout)
        # a prod log judged as a check run fails: no END, no CHECK rows
        self.assertEqual(subprocess.run([sys.executable, "-I", TOOL, PROD], capture_output=True).returncode, 1)


# #711: the prod image embeds no test app; its run is the boot to `kernel ready: 0 apps` and an idle core 1.
PROD0 = os.path.join(HERE, "fixtures", "prod-0apps.log")


class ProdIdleTests(unittest.TestCase):
    """The fixture prod-0apps.log is a real capture: a load-ram of prod de735c3a on the badge (#711, the combined
    P4+C6 session of 2026-12-07)."""

    def text(self):
        with open(PROD0, encoding="utf-8") as f:
            return f.read()

    def problems(self, text):
        return rep.verdict_prod_idle(rep.parse_prod(text))

    def test_a_prod_boot_with_no_apps_is_clean(self):
        self.assertEqual(self.problems(self.text()), [])

    def test_the_old_9_app_run_is_not_a_prod_run_now(self):
        self.assertIn("kernel ready with 9 apps (want 0)", self.problems(load_prod()))
        self.assertIn("app output from rogue, worker0, worker1, worker2, worker3, worker4, worker5, worker6, worker7 "
                      "(prod embeds no test app)", self.problems(load_prod()))

    def test_a_degraded_boot_is_not_a_prod_run(self):
        t = self.text().replace("kernel: 0 apps in PSRAM", "apps: none (SAFE)\nkernel: 0 apps in PSRAM")
        self.assertIn("degraded boot: apps: none (SAFE)", self.problems(t))
        t = self.text().replace("healthy for 10 s: no confirm", "healthy for 10 s: confirm ok (degraded: SAFE)")
        self.assertTrue(any(p.startswith("degraded confirm") for p in self.problems(t)))

    def test_a_log_cut_short_before_the_health_window_fails(self):
        t = "\n".join(l for l in self.text().split("\n") if "healthy for" not in l)
        self.assertTrue(any("healthy for N s" in p for p in self.problems(t)))

    def test_the_test_app_verdict_still_wants_nine(self):
        self.assertIn("kernel ready with 0 apps (want 9)", rep.verdict_prod(rep.parse_prod(self.text())))

    def test_a_stop_line_or_a_missing_ready_fails(self):
        t = self.text().replace("kernel: healthy for", "KERNEL STOP x\nkernel: healthy for")
        self.assertTrue(any(p.startswith("stop line") for p in self.problems(t)))
        self.assertIn("no 'kernel ready'", self.problems(self.text().replace("kernel ready", "kernel not ready")))

    def test_a_failed_check_row_fails(self):
        self.assertIn("CHECK c6.en PASS gpio12 level=1", self.text())
        t = self.text().replace("CHECK c6.en PASS gpio12 level=1", "CHECK c6.en FAIL gpio12 level=0")
        self.assertIn("check failed: CHECK c6.en FAIL gpio12 level=0", self.problems(t))

    def test_the_fixture_names_no_host_path(self):
        self.assertNotIn("/home/", self.text())

    def test_cli(self):
        ok = subprocess.run([sys.executable, "-I", TOOL, "--prod", PROD0], capture_output=True, text=True)
        self.assertEqual(ok.returncode, 0, ok.stdout)
        self.assertIn("RESULT: PASS", ok.stdout)
        bad = subprocess.run([sys.executable, "-I", TOOL, "--prod", PROD], capture_output=True, text=True)
        self.assertEqual(bad.returncode, 1)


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
