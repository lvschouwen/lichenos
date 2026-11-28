"""Host tests for the flash-host helper capture.py (#661): its own argument check and the log mirror."""
import io
import os
import sys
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


if __name__ == "__main__":
    unittest.main()
