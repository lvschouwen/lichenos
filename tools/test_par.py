#!/usr/bin/env python3
"""tools/par.py: a wrong runner would turn the gate green without running it."""
import io
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import par  # noqa: E402


def go(text, places=4):
    out = io.StringIO()
    return par.run(par.parse(text), places, out), out.getvalue()


class Par(unittest.TestCase):
    def test_every_step_runs_and_its_output_is_whole(self):
        rc, out = go("a\t-\tprintf '1\\n'; sleep 0.2; printf '2\\n'\nb\t-\techo 3\n")
        self.assertEqual(rc, 0)
        self.assertIn("1\n2", out)
        self.assertIn("== b", out)

    def test_steps_overlap_up_to_the_places(self):
        text = "".join("s%d\t-\tsleep 0.4\n" % i for i in range(4))
        t = time.monotonic()
        go(text, 4)
        self.assertLess(time.monotonic() - t, 1.2)
        t = time.monotonic()
        go(text, 1)
        self.assertGreater(time.monotonic() - t, 1.5)

    def test_a_step_waits_for_what_it_needs(self):
        with tempfile.TemporaryDirectory() as d:
            rc, _ = go("a\t-\tsleep 0.3; touch %s/x\nb\ta\ttest -e %s/x\n" % (d, d))
        self.assertEqual(rc, 0)

    def test_any_failure_fails_and_ends_the_rest(self):
        with tempfile.TemporaryDirectory() as d:
            text = "long\t-\t(sleep 5; touch %s/late) & wait\nbad\t-\techo why; false; echo unreached\nnever\tbad\ttouch %s/never\n" % (d, d)
            t = time.monotonic()
            rc, out = go(text)
            self.assertLess(time.monotonic() - t, 3)
            self.assertEqual(os.listdir(d), [])
        self.assertEqual(rc, 1)
        self.assertIn("bad (", out.split("FAILED")[0].splitlines()[-1])
        self.assertIn("why", out)
        self.assertNotIn("unreached", out)

    def test_a_failure_inside_a_pipe_counts(self):
        self.assertEqual(go("a\t-\tfalse | cat\n")[0], 1)

    def test_a_leaked_temp_file_fails(self):
        rc, out = go('a\t-\ttouch "$TMPDIR/left"\n')
        self.assertEqual(rc, 1)
        self.assertIn("left", out)

    def test_a_bad_plan_is_refused(self):
        for text in ("", "a\t-\n", "a\tb\ttrue\nb\t-\ttrue\n", "a\t-\ttrue\na\t-\ttrue\n"):
            with self.assertRaises(ValueError):
                par.parse(text)

    def test_nothing_a_step_started_outlives_it(self):
        for end in ("true", "false"):
            with tempfile.TemporaryDirectory() as d:
                go("a\t-\t(sleep 0.6; touch %s/late) & sleep 0.1; %s\n" % (d, end))
                time.sleep(0.8)
                self.assertEqual(os.listdir(d), [], end)

    def test_a_signal_ends_the_steps_too(self):
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
            with tempfile.TemporaryDirectory() as d:
                p = subprocess.Popen([sys.executable, par.__file__], stdin=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, text=True)
                p.stdin.write("a\t-\ttouch %s/up; sleep 1; touch %s/late\n" % (d, d))
                p.stdin.close()
                while not os.path.exists(d + "/up"):
                    time.sleep(0.02)
                p.send_signal(sig)
                self.assertNotEqual(p.wait(), 0)
                time.sleep(1.1)
                self.assertEqual(os.listdir(d), ["up"], sig)

    def test_the_command_line(self):
        def cli(text, *args):
            return subprocess.run([sys.executable, par.__file__, *args], input=text, capture_output=True, text=True).returncode
        self.assertEqual([cli("a\t-\ttrue\n"), cli("a\t-\tfalse\n"), cli(""), cli("a\t-\ttrue\n", "-x")], [0, 1, 2, 2])
        self.assertEqual([cli("a\t-\ttrue\n", "-j", n) for n in ("2", "0", "-1", "x")], [0, 2, 2, 2])


if __name__ == "__main__":
    unittest.main()
