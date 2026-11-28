"""Host tests for the flash-host helper capture.py (#661): its own argument check and the log mirror."""
import io
import os
import signal
import sys
import tempfile
import types
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402

P = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0"


class ArgTests(unittest.TestCase):
    def test_reset_and_load_ram_parse(self):
        self.assertEqual(capture.parse_args(["reset", P, "30", "10", "460800", "115200", "0", "0"]),
                         ("reset", P, 30, 10, 460800, 115200, False, 0, None))
        got = capture.parse_args(["load-ram", P, "20", "20", "460800", "115200", "1", "0", capture.IMAGE])
        self.assertEqual(got[6:], (True, 0, capture.IMAGE))
        self.assertEqual(capture.parse_args(["reset", P, "60", "10", "460800", "115200", "0", "10"])[7], 10)

    def test_anything_else_is_refused(self):
        bad = [
            ["erase", P, "30", "10", "460800", "115200", "0", "0"],
            ["reset", "/dev/ttyUSB0", "30", "10", "460800", "115200", "0", "0"],
            ["reset", P + ";reboot", "30", "10", "460800", "115200", "0", "0"],
            ["reset", P, "30", "40", "460800", "115200", "0", "0"],
            ["reset", P, "30", "0", "460800", "115200", "0", "0"],
            ["reset", P, "-1", "10", "460800", "115200", "0", "0"],
            ["reset", P, "30", "10", "460800", "115200", "2", "0"],
            ["reset", P, "30", "10", "460800", "115200", "0", "0", "extra"],
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0", "/tmp/other.bin"],
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0"],
        ]
        for argv in bad:
            self.assertIsNone(capture.parse_args(argv), argv)


class FakeSerial:
    def __init__(self, chunks, clock):
        self.chunks, self.clock, self.in_waiting = list(chunks), clock, 0

    def read(self, n):
        self.clock.t += 0.1
        return self.chunks.pop(0) if self.chunks else b""


class Clock:
    def __init__(self):
        self.t = 0.0

    def __call__(self):
        return self.t


class ReadTests(unittest.TestCase):
    def run_read(self, chunks, secs=5, boot=2, follow=False, ready=0, caller=None):
        clock = Clock()
        orig = capture.time.monotonic
        capture.time.monotonic = clock
        out = io.BytesIO()
        old = sys.stdout
        sys.stdout = io.TextIOWrapper(out)
        try:
            times = capture.Times(clock)
            rc = capture.read_until(FakeSerial(chunks, clock), secs, boot, follow, ready, None, times, caller)
        finally:
            sys.stdout.flush()
            sys.stdout = old
            capture.time.monotonic = orig
        return rc, times

    def test_end_and_timing(self):
        rc, t = self.run_read([b"rst:0x1\n", b"lichen-v3 x platform esp32p4\n", b"END ok\n"])
        self.assertEqual(rc, 0)
        self.assertEqual(t.line(), "--- capture banner_ms=200 ready_ms=-")

    def test_endless_is_not_end(self):
        rc, _ = self.run_read([b"lichen-v3 x platform p\n", b"ENDLESS\n"], secs=1)
        self.assertEqual(rc, 3)

    def test_no_banner(self):
        rc, _ = self.run_read([b"noise\n"] * 40, secs=10, boot=2)
        self.assertEqual(rc, 5)

    def test_prod_settles_after_kernel_ready(self):
        rc, t = self.run_read([b"lichen-v3 x platform p\n", b"kernel ready\n"] + [b"tick\n"] * 100, secs=60, ready=1)
        self.assertEqual(rc, 0)
        self.assertEqual(t.ready, 200)
        rc, _ = self.run_read([b"lichen-v3 x platform p\n"] + [b"tick\n"] * 100, secs=3, ready=1)
        self.assertEqual(rc, 3)

    def test_a_late_ready_still_gets_its_whole_settle(self):
        chunks = [b"lichen-v3 x platform p\n"] + [b"tick\n"] * 25 + [b"kernel ready\n"] + [b"tick\n"] * 200
        clock_end = []
        rc, t = self.run_read(chunks, secs=3, ready=5)
        self.assertEqual(rc, 0)
        self.assertGreater(t.clock() * 1000, t.ready + 4900, "settled 5 s past a ready at 2.7 s, beyond the 3 s timeout")

    def test_the_run_ends_when_the_caller_goes_away(self):
        r, w = os.pipe()
        try:
            watch = capture.CallerWatch(r)
            self.assertFalse(watch.gone(), "an open pipe with nothing in it: the caller is still there")
            os.close(w)
            w = None
            rc, _ = self.run_read([b"lichen-v3 x platform p\n"] + [b"x\n"] * 100, secs=60, follow=True, caller=watch)
            self.assertEqual(rc, 6)
        finally:
            os.close(r)
            if w is not None:
                os.close(w)

    def test_ready_must_start_a_line(self):
        rc, t = self.run_read([b"lichen-v3 x platform p\n", b"app: not kernel ready yet\n"] + [b"x\n"] * 50, secs=2, ready=1)
        self.assertEqual((rc, t.ready), (3, None))


class MirrorTests(unittest.TestCase):
    def test_whole_lines_with_markers_and_the_partial_tail(self):
        f = io.StringIO()
        f.close = lambda: None
        m = capture.LogMirror(f, clock=lambda: "T ")
        m.marker("reset: start")
        m.feed(b"a\r\nb")
        m.feed(b"c\nd")
        m.close("reset: end (rc 0)")
        self.assertEqual(f.getvalue(), "T --- v3 reset: start\nT a\nT bc\nT d\nT --- v3 reset: end (rc 0)\n")


class FakeEsp:
    def __init__(self, chip, chunks):
        self.CHIP_NAME = chip
        self._port = MainSerial(chunks)
        self.resets = 0

    def hard_reset(self):
        self.resets += 1


class MainSerial:
    def __init__(self, chunks):
        self.chunks, self.in_waiting, self.closed, self.baudrate, self.timeout = list(chunks), 0, False, 0, None

    def read(self, n):
        return self.chunks.pop(0) if self.chunks else b""

    def close(self):
        self.closed = True


class StillThere:
    def __init__(self, fd):
        pass

    def gone(self):
        return False


class MainTests(unittest.TestCase):
    """main() end to end with esptool faked (review-661 L5): the chip check, the reset and load-ram paths, the log
    mirror and the exit codes lichen-bench's judge maps."""

    def run_main(self, argv, chip="ESP32-P4", chunks=(b"lichen-v3 abc platform esp32p4\n", b"END ok\n")):
        esp = FakeEsp(chip, chunks)
        calls = []
        cmds = types.ModuleType("esptool.cmds")
        cmds.detect_chip = lambda port, baud, before: calls.append(("detect", port, baud, before)) or esp
        cmds.load_ram = lambda e, image: calls.append(("load_ram", image))
        saved = {k: sys.modules.get(k) for k in ("esptool", "esptool.cmds")}
        sys.modules["esptool"], sys.modules["esptool.cmds"] = types.ModuleType("esptool"), cmds
        handlers = {s: signal.getsignal(s) for s in (signal.SIGHUP, signal.SIGTERM)}
        old = (sys.argv, sys.stdout, capture.CallerWatch, os.environ.get("HOME"))
        home = tempfile.mkdtemp()
        os.makedirs(os.path.join(home, "badge-logs"))
        out = io.BytesIO()
        try:
            os.environ["HOME"] = home
            sys.argv = ["capture.py"] + argv
            wrapper = io.TextIOWrapper(out)  # kept referenced: a collected wrapper closes `out`
            sys.stdout = wrapper
            capture.CallerWatch = StillThere
            rc = capture.main()
            sys.stdout.flush()
        finally:
            sys.argv, sys.stdout, capture.CallerWatch = old[0], old[1], old[2]
            if old[3] is None:
                del os.environ["HOME"]
            else:
                os.environ["HOME"] = old[3]
            for s, h in handlers.items():
                signal.signal(s, h)
            for k, v in saved.items():
                if v is None:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = v
        log_path = os.path.join(home, "badge-logs", "badge-serial.log")
        log = open(log_path).read() if os.path.exists(log_path) else ""
        wrapper.flush()
        return rc, esp, calls, out.getvalue().decode(), log

    def test_reset_reads_the_boot_and_mirrors_it(self):
        rc, esp, calls, out, log = self.run_main(["reset", P, "30", "10", "460800", "115200", "0", "0"])
        self.assertEqual(rc, 0)
        self.assertEqual(calls, [("detect", P, 460800, "default-reset")])
        self.assertEqual((esp.resets, esp._port.baudrate, esp._port.closed), (1, 115200, True))
        self.assertIn("END ok", out)
        self.assertIn("--- capture banner_ms=", out)
        self.assertIn("--- v3 reset: start", log)
        self.assertIn("--- v3 reset: end (rc 0)", log)

    def test_another_chip_is_refused_with_4(self):
        rc, esp, calls, out, log = self.run_main(["reset", P, "30", "10", "460800", "115200", "0", "0"], chip="ESP32-C6")
        self.assertEqual((rc, esp.resets, esp._port.closed), (4, 0, True))

    def test_load_ram_loads_the_fixed_image_and_resets_at_the_end(self):
        rc, esp, calls, out, log = self.run_main(
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0", capture.IMAGE])
        self.assertEqual(rc, 0)
        self.assertEqual(calls[1], ("load_ram", capture.IMAGE))
        self.assertEqual(esp.resets, 1, "the reset back into the flashed slot")

    def test_a_hang_is_3_and_bad_arguments_are_2(self):
        rc, *_ = self.run_main(["reset", P, "1", "1", "460800", "115200", "0", "0"],
                               chunks=[b"lichen-v3 abc platform p\n"])
        self.assertEqual(rc, 3)
        rc, *_ = self.run_main(["reset", "/dev/ttyUSB0", "30", "10", "460800", "115200", "0", "0"])
        self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
