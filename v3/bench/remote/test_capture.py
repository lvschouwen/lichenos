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
        self.assertEqual(capture.parse_args(["reset", P, "30", "10", "460800", "115200", "0"]),
                         ("reset", P, 30, 10, 460800, 115200, False, None))
        got = capture.parse_args(["load-ram", P, "20", "20", "460800", "115200", "1", capture.IMAGE])
        self.assertEqual(got[6:], (True, capture.IMAGE))

    def test_anything_else_is_refused(self):
        bad = [
            ["erase", P, "30", "10", "460800", "115200", "0"],
            ["reset", "/dev/ttyUSB0", "30", "10", "460800", "115200", "0"],
            ["reset", P + ";reboot", "30", "10", "460800", "115200", "0"],
            ["reset", P, "30", "40", "460800", "115200", "0"],
            ["reset", P, "30", "0", "460800", "115200", "0"],
            ["reset", P, "-1", "10", "460800", "115200", "0"],
            ["reset", P, "30", "10", "460800", "115200", "2"],
            ["reset", P, "30", "10", "460800", "115200", "0", "extra"],
            ["load-ram", P, "20", "10", "460800", "115200", "0", "/tmp/other.bin"],
            ["load-ram", P, "20", "10", "460800", "115200", "0"],
        ]
        for argv in bad:
            self.assertIsNone(capture.parse_args(argv), argv)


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
