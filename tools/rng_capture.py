#!/usr/bin/env python3
"""The noise source captures of the `rng-dump` image (#845), from a console log to the files NIST's SP 800-90B tool reads.

    rng_capture.py capture  <log>... -o <file>    the 1,000,000 consecutive codes (`rng capture`), for ea_non_iid
    rng_capture.py restarts <log>... -o <file>    1000 starts of 1000 codes, start after start (`rng restarts`), for ea_restart

The lines are those of kcore/src/rngcap.rs; anything else in the log is skipped, whatever stands before a line too (a
logger's time stamp). A line with a wrong checksum is damaged and counts for nothing. The badge prints a capture twice, so
its second copy, or one asked for again with `rng lines`, takes its place.

Nothing is filled in: a line of the capture without a good copy, or fewer than 1000 whole starts, is refused (exit 1) and
no file is written. Whole starts beyond the first 1000 are left out; the starts that are missing before that are named.

The file has one byte per sample. The codes are 13 bits wide, so a byte is the code's place in the table of the codes that
occur, lowest first; that table is printed, and the bits per symbol that the tool wants on its command line.
Exit: 0 written, 1 refused, 2 usage.
"""
import argparse
import re
import sys
import zlib
from collections.abc import Iterable, Iterator

PER_LINE = 100
CAPTURE_LINES = 10_000
STARTS = 1_000
PARTS = 10
FIRST = 0xF4  # the code of digit 0
MARK = re.compile(r"rngdump (n \d+|s \d+ \d+) ([0-9a-f]+) ([0-9a-f]{8})(?![0-9a-f])")
DEAD = re.compile(r"rngdump (dead [ -~]*)")
TOOK = re.compile(r"rngdump (capture codes=[ -~]*)")
NAMED = 20  # the most line or start numbers a message lists


Rows = dict[tuple, list[int]]  # by ("n", line) or ("s", start, part)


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


def read_log(lines: Iterable[str]) -> tuple[Rows, int, list[str]]:
    """({key: codes}, damaged lines, notes) with key = ("n", line) or ("s", start, part)."""
    rows, damaged, notes = {}, 0, []
    for line in lines:
        m = MARK.search(line)
        if not m:
            # a row that lost its shape; the image's other lines name no row
            damaged += re.search(r"rngdump [ns] ", line) is not None
            notes += [n.group(1).rstrip() for n in (DEAD.search(line), TOOK.search(line)) if n]
            continue
        head, digits, crc = m.groups()
        codes = codes_of(digits)
        if zlib.crc32(f"{head} {digits}".encode()) != int(crc, 16) or codes is None or len(codes) != PER_LINE:
            damaged += 1
            continue
        kind, *numbers = head.split()
        key = (kind, *map(int, numbers))
        if rows.setdefault(key, codes) != codes:
            raise Refused(f"two good copies of '{head}' differ: the log holds more than one run, cut it to one")
    return rows, damaged, notes


def some(numbers: list[int]) -> str:
    text = ", ".join(map(str, numbers[:NAMED]))
    return f"{text}, ... ({len(numbers)} in all)" if len(numbers) > NAMED else text


def capture(rows: Rows) -> list[int]:
    missing = [n for n in range(CAPTURE_LINES) if ("n", n) not in rows]
    if missing:
        raise Refused(f"no good copy of line {some(missing)}: ask with `rng lines <first> <last>`, or capture again")
    return [c for n in range(CAPTURE_LINES) for c in rows["n", n]]


def restarts(rows: Rows) -> tuple[list[int], list[int]]:
    """The codes of the first `STARTS` whole starts, and the numbers of the starts left out before the last of them."""
    seen = sorted({k[1] for k in rows if k[0] == "s"})
    whole = [s for s in seen if all(("s", s, p) in rows for p in range(PARTS))][:STARTS]
    if len(whole) < STARTS:
        raise Refused(f"{len(whole)} whole starts, {STARTS} are needed")
    skipped = sorted(set(range(1, whole[-1] + 1)) - set(whole))
    return [c for s in whole for p in range(PARTS) for c in rows["s", s, p]], skipped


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
        rows, damaged, notes = read_log(lines_of(a.log))
        for n in notes:
            print(f"badge: {n}")
        print(f"{len(rows)} good lines, {damaged} damaged")
        if a.what == "capture":
            codes = capture(rows)
        else:
            codes, skipped = restarts(rows)
            print(f"starts left out: {some(skipped) or 'none'}")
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
