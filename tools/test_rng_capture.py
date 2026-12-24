"""tools/rng_capture.py (#845) on made-up logs: what comes out is what went in, and nothing is guessed."""
import contextlib
import io
import os
import random
import sys
import tempfile
import unittest
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rng_capture as rc  # noqa: E402

# the lines the test in kcore/src/rngcap.rs prints
PINNED = ["rngdump n 12 078ef0103f00f3f1fff 18a5d2e6", "rngdump s 1000 9 078 bdf24882"]


def row(head, codes):
    digits = "".join(f"{c - rc.FIRST:x}" if 0 <= c - rc.FIRST < 15 else f"f{c:04x}" for c in codes)
    text = f"{head} {digits}"
    return f"rngdump {text} {zlib.crc32(text.encode()):08x}\n"


def made_up(n, seed=1):
    r = random.Random(seed)
    return r.choices([0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0x1ABC], [2, 15, 45, 30, 7, 1], k=n)


def cut(codes):
    return [codes[i : i + rc.PER_LINE] for i in range(0, len(codes), rc.PER_LINE)]


def capture_log(codes):
    return [row(f"n {i}", c) for i, c in enumerate(cut(codes))]


def start_log(start, codes):
    return [row(f"s {start} {p}", c) for p, c in enumerate(cut(codes))]


class Tool(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.out = os.path.join(self.dir.name, "out.bin")

    def run_tool(self, what, lines):
        """(exit code, stdout, stderr, the bytes written or None)."""
        log = os.path.join(self.dir.name, "log")
        with open(log, "w") as f:
            f.writelines(lines)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = rc.main([what, log, "-o", self.out])
        data = None
        if os.path.exists(self.out):
            with open(self.out, "rb") as f:
                data = f.read()
        return code, out.getvalue(), err.getvalue(), data

    def refused(self, what, lines, why):
        code, _, err, data = self.run_tool(what, lines)
        self.assertEqual((code, data), (1, None))
        self.assertIn(why, err)

    def test_the_badges_own_lines(self):
        for line, codes in zip(PINNED, ([0xF4, 0xFB, 0xFC, 0x102, 0x103, 0xF3, 0x1FFF], [0xF4, 0xFB, 0xFC])):
            head, digits, crc = rc.MARK.search(line).groups()
            self.assertEqual(rc.codes_of(digits), codes)
            self.assertEqual(zlib.crc32(f"{head} {digits}".encode()), int(crc, 16))

    def test_a_capture_with_noise_around_it(self):
        codes = made_up(1_000_000)
        lines = capture_log(codes)
        good = lines[77]
        lines[77] = good[:40] + ("4" if good[40] != "4" else "5") + good[41:]  # one digit changed
        lines[500] = lines[500][:60] + "\n"  # cut short
        lines[9_000] = "12:00:01 " + lines[9_000]
        lines.insert(3, "[    12.000001] p4.0 kernel: something else\n")
        lines.insert(0, "rngdump capture codes=1000000 us=24000000 longest_us=300\n")
        again = [good, capture_log(codes)[500]]
        code, out, _, data = self.run_tool("capture", lines + again)
        self.assertEqual(code, 0, out)
        table = sorted(set(codes))
        self.assertEqual(data, bytes(table.index(c) for c in codes))
        self.assertIn("10000 good rows, 2 damaged", out)
        self.assertIn("bits per symbol 3", out)
        self.assertIn("longest_us=300", out)
        self.assertRegex(out, rf"0x1abc +{codes.count(0x1ABC)} ")

    def test_a_gap_is_refused_and_named(self):
        lines = capture_log(made_up(1_000_000))
        damaged = lines[4321].replace(" n ", " n 9", 1)
        self.refused("capture", lines[:4321] + [damaged] + lines[4322:], "line 4321:")

    def test_two_captures_in_one_log_are_refused(self):
        self.refused("capture", capture_log(made_up(500)) + capture_log(made_up(500, seed=2)), "differ")

    def test_restarts_skip_a_broken_start_and_stop_at_a_thousand(self):
        starts = {s: made_up(1_000, seed=s) for s in range(1, 1_005)}
        lines = []
        for s, codes in starts.items():
            rows = start_log(s, codes)
            lines += ["lichen-v3 pinned00 platform\n"] + (rows[:4] + rows[5:] if s == 17 else rows)
        lines.append("rngdump dead start 1004 after 3 codes\n")
        code, out, _, data = self.run_tool("restarts", lines)
        self.assertEqual(code, 0, out)
        self.assertIn("  incomplete: 17\n", out)
        self.assertIn("complete starts: 1003, needed: the first 1000\n", out)
        self.assertIn("badge: dead start 1004", out)
        used = [s for s in starts if s != 17][:1_000]
        table = sorted({c for s in used for c in starts[s]})
        self.assertEqual(data, bytes(table.index(c) for s in used for c in starts[s]))

    def test_too_few_starts_are_refused(self):
        lines = [line for s in range(1, 1_000) for line in start_log(s, made_up(1_000, seed=s))]
        self.refused("restarts", lines, "999 complete starts")

    def test_a_power_cut_adds_the_starts_of_both_runs_up(self):
        first = {s: made_up(1_000, seed=s) for s in range(1, 601)}
        second = {s: made_up(1_000, seed=5_000 + s) for s in range(1, 501)}
        for marker in (["rngdump capture begins\n"], []):  # the marker may be lost
            lines = [line for s, c in first.items() for line in start_log(s, c)][:-5]  # cut inside start 600
            lines += marker + [line for s, c in second.items() for line in start_log(s, c)]
            code, out, _, data = self.run_tool("restarts", lines)
            self.assertEqual(code, 0, out)
            self.assertIn("run 1: starts up to 600, complete 599\n", out)
            self.assertIn("run 2: starts up to 500, complete 500\n", out)
            self.assertIn("complete starts: 1099,", out)
            used = [first[s] for s in range(1, 600)] + [second[s] for s in range(1, 402)]
            table = sorted({c for codes in used for c in codes})
            self.assertEqual(data, bytes(table.index(c) for codes in used for c in codes))

    def test_missing_and_doubled_starts_are_named_and_not_used(self):
        lines = []
        for s in range(1, 1_004):
            rows = start_log(s, made_up(1_000, seed=s))
            lines += [] if s == 5 else rows * 2 if s == 9 else rows
        code, out, _, data = self.run_tool("restarts", lines)
        self.assertEqual(code, 0, out)
        self.assertIn("  missing: 5\n", out)
        self.assertIn("  there twice: 9\n", out)
        self.assertIn("complete starts: 1001,", out)
        self.assertEqual(len(data), 1_000_000)

    def test_the_same_log_twice_is_refused(self):
        lines = [line for s in range(1, 601) for line in start_log(s, made_up(1_000, seed=s))]
        self.refused("restarts", lines * 2, "the same log twice")

    def test_the_first_complete_capture_is_taken(self):
        begins = ["rngdump capture begins\n"]
        codes = made_up(1_000_000)
        lines = begins + capture_log(made_up(3_000, seed=2)) + begins + capture_log(codes)
        code, out, _, data = self.run_tool("capture", lines)
        self.assertEqual(code, 0, out)
        self.assertIn("captures: 2, complete: 1\n", out)
        table = sorted(set(codes))
        self.assertEqual(data, bytes(table.index(c) for c in codes))

    def test_two_rows_run_into_one_line(self):
        a, b = capture_log(made_up(200))
        log = rc.read_log([a[:50] + b])
        self.assertEqual((log.good, log.damaged, list(log.captures[0])), (1, 1, [1]))

    def test_a_line_of_the_wrong_length_counts_for_nothing(self):
        log = rc.read_log([row("n 0", made_up(99)), row("n 1", made_up(101))])
        self.assertEqual((log.captures, log.good, log.damaged), ([], 0, 2))

    def test_the_bits_per_symbol(self):
        for n, bits in [(1, 1), (2, 1), (3, 2), (8, 3), (9, 4), (256, 8)]:
            self.assertEqual(rc.pack(list(range(n)))[2], bits)
        with self.assertRaises(rc.Refused):
            rc.pack(list(range(257)))


if __name__ == "__main__":
    unittest.main()
