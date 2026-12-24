#!/usr/bin/env python3
"""tools/par.py: a wrong runner would turn the gate green without running it."""
import io
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import par  # noqa: E402


def go(text, places=4):
    out = io.StringIO()
    return par.run(par.parse(text), places, out), out.getvalue()


class FakeFifo:
    """A jobserver fifo holding n bytes; `left` reads what is in it."""

    def __enter__(self):
        self.dir = tempfile.mkdtemp()
        self.path = os.path.join(self.dir, "tokens")
        os.mkfifo(self.path)
        self.js = par.Jobserver(self.path)
        return self

    def put(self, data):
        os.write(self.js.fd, data)

    def left(self):
        got = b""
        while True:
            b = self.js.take()
            if b is None:
                return got
            got += b

    def __exit__(self, *a):
        self.js.close()
        os.unlink(self.path)
        os.rmdir(self.dir)


class Jobserver(unittest.TestCase):
    def run_with(self, text, tokens, places=99):
        out = io.StringIO()
        with FakeFifo() as f:
            f.put(tokens)
            t = time.monotonic()
            rc = par.run(par.parse(text), places, out, jobs=f.js)
            return rc, out.getvalue(), time.monotonic() - t, f.left()

    def test_tokens_set_the_width_and_come_back_exact(self):
        text = "".join("s%d\t-\tsleep 0.4\n" % i for i in range(4))
        rc, _, took, left = self.run_with(text, b"AB")  # implicit + 2 = 3 at once: two rounds
        self.assertEqual(rc, 0)
        self.assertGreater(took, 0.75)
        self.assertEqual(sorted(left), [ord("A"), ord("B")])

    def test_no_tokens_means_one_step_at_a_time(self):
        text = "".join("s%d\t-\tsleep 0.3\n" % i for i in range(3))
        rc, _, took, left = self.run_with(text, b"")
        self.assertEqual(rc, 0)
        self.assertGreater(took, 0.85)
        self.assertEqual(left, b"")

    def test_a_token_that_turns_up_later_widens_the_run(self):
        text = "a\t-\tsleep 0.8\nb\t-\tsleep 0.8\n"
        out = io.StringIO()
        with FakeFifo() as f:
            threading.Timer(0.2, f.put, (b"X",)).start()
            t = time.monotonic()
            rc = par.run(par.parse(text), 99, out, jobs=f.js)
            took = time.monotonic() - t
            self.assertEqual(f.left(), b"X")
        self.assertEqual(rc, 0)
        self.assertLess(took, 1.4)

    def test_tokens_come_back_after_a_failure(self):
        text = "a\t-\tsleep 5\nb\t-\tsleep 5\nc\t-\tsleep 0.2; false\n"
        rc, _, took, left = self.run_with(text, b"PQ")
        self.assertEqual(rc, 1)
        self.assertLess(took, 3)
        self.assertEqual(sorted(left), [ord("P"), ord("Q")])

    def test_the_implicit_token_is_reused_not_a_byte(self):
        # a long first step and short ones after it: with one byte the short ones run one after another on that byte
        text = "a\t-\tsleep 0.8\nb\t-\tsleep 0.2\nc\t-\tsleep 0.2\nd\t-\tsleep 0.2\n"
        rc, _, took, left = self.run_with(text, b"Z")
        self.assertEqual(rc, 0)
        self.assertLess(took, 1.2)
        self.assertEqual(left, b"Z")

    def test_the_jobserver_is_read_from_the_environment(self):
        with FakeFifo() as f:
            env = {"MAKEFLAGS": " -j --jobserver-auth=fifo:%s" % f.path}
            js = par.Jobserver.from_env(env)
            self.assertIsNotNone(js)
            js.close()
        self.assertIsNone(par.Jobserver.from_env({"MAKEFLAGS": "-j4"}))
        self.assertIsNone(par.Jobserver.from_env({}))

    def test_every_step_line_carries_its_duration(self):
        rc, out = go("a\t-\tsleep 0.2\n")
        self.assertRegex(out, r"== a \(0\.[2-9] s\)")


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

    def test_the_compiler_cache_starts_first_on_a_folder_that_stays(self):
        with tempfile.TemporaryDirectory() as d:
            calls = os.path.join(d, "calls")
            with open(os.path.join(d, "sccache"), "w") as f:
                f.write('#!/bin/sh\necho "$1 $TMPDIR" >> %s\nexit 1\n' % calls)  # 1: it is running already
            os.chmod(os.path.join(d, "sccache"), 0o755)
            for path in (d + ":/usr/bin:/bin", "/usr/bin:/bin"):  # with an sccache, then without one
                p = subprocess.run([sys.executable, "-I", par.__file__], input="a\t-\techo step >> %s\n" % calls, text=True,
                                   env={"HOME": d, "PATH": path, "XDG_CACHE_HOME": d + "/cache"}, stdout=subprocess.DEVNULL)
                self.assertEqual(p.returncode, 0)
            with open(calls) as f:
                self.assertEqual(f.read().splitlines(), ["--start-server %s/cache/sccache-tmp" % d, "step", "step"])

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
