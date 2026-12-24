#!/usr/bin/env python3
"""The noise source captures of the `rng-dump` image (#845), from a console log to the files NIST's SP 800-90B tool reads.

    rng_capture.py capture  <log>... -o <file>    the 1,000,000 consecutive codes (`rng capture`), for ea_non_iid
    rng_capture.py restarts <log>... -o <file>    1000 starts of 1000 codes, start after start (`rng restarts`), for ea_restart

The lines are those of kcore/src/rngcap.rs; anything else in the log is skipped, whatever stands before a line too (a
logger's time stamp). A line with a wrong checksum is damaged and counts for nothing. The badge prints a capture twice, so
its second copy, or one asked for again with `rng lines`, takes its place.

After a power cut the badge begins again, with a capture and with start 1, so a log can hold several runs (give a rotated
log's older file first). The first complete capture is taken. The complete starts of all runs count, in the log's order;
per run the starts that are missing, incomplete or there twice are named, and none of those is used.

Nothing is filled in or repaired: without a complete capture, or with fewer than 1000 complete starts, the answer is a
refusal (exit 1) and no file. Complete starts beyond the first 1000 are left out.

The file has one byte per sample. The codes are 13 bits wide, so a byte is the code's place in the table of the codes that
occur, lowest first; that table is printed, and the bits per symbol that the tool wants on its command line.
Exit: 0 written, 1 refused, 2 usage.
"""
import argparse
import re
import sys
import zlib
from collections.abc import Iterable, Iterator
from dataclasses import dataclass, field

PER_LINE = 100
CAPTURE_LINES = 10_000
STARTS = 1_000
PARTS = 10
FIRST = 0xF4  # the code of digit 0
MARK = re.compile(r"rngdump (n \d+|s \d+ \d+) ([0-9a-f]+) ([0-9a-f]{8})(?![0-9a-f])")
ROW = re.compile(r"rngdump [ns] ")  # a row, good or not
NOTE = re.compile(r"rngdump ((?:dead|refused|no memory|capture codes=|restarts)[ -~]*)")
NAMED = 20  # the most line or start numbers a message lists


class Refused(Exception):
    pass


def codes_of(text: str) -> list[int] | None:
    """The codes in a line's digits, or None when they end inside an escape."""
    out, i = [], 0
    while i < len(text):
        if text[i] != "f":
            out.append(FIRST + int(text[i], 16))
            i += 1
        elif i + 5 <= len(text):
            out.append(int(text[i + 1 : i + 5], 16))
            i += 5
        else:
            return None
    return out


@dataclass
class Run:
    """The starts of one restart run: {start: {part: codes}}, and those with a part that came twice."""

    starts: dict[int, dict[int, list[int]]] = field(default_factory=dict)
    twice: set[int] = field(default_factory=set)

    def complete(self) -> list[int]:
        return [s for s, parts in self.starts.items() if len(parts) == PARTS and s not in self.twice]


@dataclass
class Log:
    captures: list[dict[int, list[int]]] = field(default_factory=lambda: [{}])  # each {line: codes}
    runs: list[Run] = field(default_factory=lambda: [Run()])
    good: int = 0
    damaged: int = 0
    notes: list[str] = field(default_factory=list)

    def add(self, kind: str, numbers: list[int], codes: list[int]) -> None:
        self.good += 1
        if kind == "n":
            if self.captures[-1].setdefault(numbers[0], codes) != codes:
                raise Refused(f"two good copies of line {numbers[0]} differ: two captures with no 'capture begins' between them")
            return
        start, part = numbers
        # a run only counts up: a lower number is a new run, also when the line that says so was lost
        if self.runs[-1].starts and start < max(self.runs[-1].starts):
            self.runs.append(Run())
        run = self.runs[-1]
        if part in run.starts.setdefault(start, {}):
            run.twice.add(start)
        run.starts[start][part] = codes


def read_log(lines: Iterable[str]) -> Log:
    log = Log()
    for line in lines:
        rows = len(ROW.findall(line))
        for m in MARK.finditer(line):
            head, digits, crc = m.groups()
            codes = codes_of(digits)
            if zlib.crc32(f"{head} {digits}".encode()) == int(crc, 16) and codes is not None and len(codes) == PER_LINE:
                rows -= 1
                kind, *numbers = head.split()
                log.add(kind, list(map(int, numbers)), codes)
        log.damaged += rows
        if m := NOTE.search(line):
            log.notes.append(m.group(1).rstrip())
        if "rngdump capture begins" in line:
            log.captures.append({})
        if "rngdump capture begins" in line or "rngdump restarts begin" in line:
            log.runs.append(Run())
    log.captures = [c for c in log.captures if c]
    log.runs = [r for r in log.runs if r.starts]
    return log


def some(numbers: list[int]) -> str:
    text = ", ".join(map(str, numbers[:NAMED]))
    return f"{text}, ... ({len(numbers)} in all)" if len(numbers) > NAMED else text


def capture(log: Log) -> list[int]:
    """The codes of the first complete capture."""
    gaps = [[n for n in range(CAPTURE_LINES) if n not in c] for c in log.captures]
    print(f"captures: {len(gaps)}, complete: {gaps.count([])}")
    if not gaps:
        raise Refused("no line of a capture")
    if [] not in gaps:
        raise Refused(f"no good copy of line {some(min(gaps, key=len))}: ask with `rng lines <first> <last>`, or capture again")
    lines = log.captures[gaps.index([])]
    return [c for n in range(CAPTURE_LINES) for c in lines[n]]


def restarts(log: Log) -> list[int]:
    """The codes of the first `STARTS` complete starts. Prints what every run lacks."""
    whole, seen = [], {}
    for i, run in enumerate(log.runs, 1):
        complete = run.complete()
        missing = [s for s in range(1, max(run.starts) + 1) if s not in run.starts]
        torn = [s for s, parts in run.starts.items() if len(parts) < PARTS and s not in run.twice]
        print(f"run {i}: starts up to {max(run.starts)}, complete {len(complete)}")
        for what, starts in [("missing", missing), ("incomplete", torn), ("there twice", sorted(run.twice))]:
            print(f"  {what}: {some(starts) or 'none'}")
        for s in complete:
            codes = [c for p in range(PARTS) for c in run.starts[s][p]]
            if codes in seen.setdefault(s, []):
                raise Refused(f"start {s} of run {i} has the codes of an earlier run: the same log twice, or a source that repeats")
            seen[s].append(codes)
            whole.append(codes)
    print(f"complete starts: {len(whole)}, needed: the first {STARTS}")
    if len(whole) < STARTS:
        raise Refused(f"{len(whole)} complete starts, {STARTS} are needed")
    return [c for codes in whole[:STARTS] for c in codes]


def pack(codes: list[int]) -> tuple[bytes, list[tuple[int, int]], int]:
    """(bytes, table of (code, count), bits per symbol)."""
    counts = {}
    for c in codes:
        counts[c] = counts.get(c, 0) + 1
    if len(counts) > 256:
        raise Refused(f"{len(counts)} different codes do not fit in a byte")
    table = sorted(counts.items())
    place = {c: i for i, (c, _) in enumerate(table)}
    return bytes(place[c] for c in codes), table, max(1, (len(table) - 1).bit_length())


def lines_of(paths: list[str]) -> Iterator[str]:
    for p in paths:
        with open(p, encoding="ascii", errors="replace") as f:
            yield from f


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("what", choices=["capture", "restarts"])
    ap.add_argument("log", nargs="+")
    ap.add_argument("-o", "--out", required=True)
    a = ap.parse_args(argv)
    try:
        log = read_log(lines_of(a.log))
        for n in log.notes:
            print(f"badge: {n}")
        print(f"{log.good} good rows, {log.damaged} damaged")
        codes = capture(log) if a.what == "capture" else restarts(log)
        data, table, bits = pack(codes)
    except Refused as e:
        print(f"refused: {e}", file=sys.stderr)
        return 1
    with open(a.out, "wb") as f:
        f.write(data)
    print("byte  code   count      share")
    for i, (code, n) in enumerate(table):
        print(f"{i:4}  0x{code:03x}  {n:8}  {n / len(codes):8.4%}")
    print(f"{len(data)} samples in {a.out}, bits per symbol {bits}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
