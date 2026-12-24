#!/usr/bin/env python3
"""The pictures of the characters that are not ASCII (#884): makes the tables of gfx/src/font.

    tools/gen_font.py emoji                     gfx/font/emoji.txt -> gfx/src/font/emoji.rs
    tools/gen_font.py letters <dir>             <dir>/10x20.bdf, <dir>/8x13.bdf and gfx/font/letters.txt
                                                -> gfx/src/font/letters.rs

The letters are X.Org's "misc-fixed", which is in the public domain ("Public domain font.  Share and enjoy."): the
files `10x20.bdf` and `8x13.bdf` of its repository `font/misc-misc`. They are not kept here; this script takes only the
two whose SHA-256 it knows. gfx/font/letters.txt holds the few letters that font lacks, drawn by us, and
gfx/font/emoji.txt our own emoji. Both are plain text, one character a dot: change a drawing there and run `emoji`
(a test in gfx fails while the table is not the text's).

The packing, bits from the lowest up, each picture starting at a byte: 5 bits first row, 5 bits number of rows, then per
row `1` (the same as the row above), `0 1` and 5 bits (one of the 32 commonest rows of its set) or `0 0` and the row
itself, its left dot first. In the set of the emoji one more bit follows the first ten: 1 for a drawing whose right half
is its left half in a mirror, and such a drawing has only the left half of a row where a row stands itself.
"""
import hashlib
import sys
import zlib
from collections import Counter
from pathlib import Path

GFX = Path(__file__).resolve().parent.parent / "gfx"
SHA256 = {
    "10x20.bdf": "3480bcb4a20b67fe7fb88e01f179caf781954e642c3a7a77f325de1a435c1208",
    "8x13.bdf": "57cf39e2f24007c5e6bd0d4b9c03ebe5ae0003277a005f819c3aab4cc5ecb623",
}
# The wanted letters, hexadecimal. What neither font nor letters.txt has shows as the empty box.
WANTED = """
    A1-AC AE-17F
    18F 192 1A0-1A1 1AF-1B0 1CD-1DC 1E2-1E3 1E6-1E7 1EA-1EB 1F4-1F5 1FA-1FF 218-21B 232-233 259
    2BB-2BC 2C6-2C7 2D8-2DD 1E80-1E85 1E9E 1EF2-1EF3
    300-304 306-308 30A-30C 31B 323 326-328 338
    37E 384-38A 38C 38E-3A1 3A3-3CE
    400-45F 490-493 49A-49B 4A2-4A3 4AE-4B1 4BA-4BB 4D8-4D9 4E8-4E9
    2010-2015 2018-201E 2020-2022 2026 2030 2032-2033 2039-203A 203C 2044 2070 2074-2079 2080-2089
    20A3-20A4 20A9-20AC 20AE 20B1 20B4 20B9-20BA 20BD 20BF
    2103 2109 2113 2116 2122 2126 212B 2153-215E
    2190-2195 21B5 21D0-21D5
    2200 2202-2203 2205-2208 220F 2211-2212 2215 221A 221E 2229-222B 2248 2260-2261 2264-2265
    2500-259F
    25A0-25A1 25AA-25AB 25B2-25B3 25B6-25B7 25BA 25BC-25BD 25C0-25C1 25C4 25C6-25C7 25C9-25CB 25CE-25CF
    2605-2606 2610-2612 263C 2640 2642 2660-2667 2669-266F 2713 2717
"""
EVERY = 8  # pictures between two entries of the index


def die(msg: str):
    sys.exit(f"gen_font: {msg}")


def wanted() -> list[int]:
    out = []
    for part in WANTED.split():
        a, _, b = part.partition("-")
        out += range(int(a, 16), int(b or a, 16) + 1)
    if len(set(out)) != len(out):
        die("a letter is wanted twice")
    return sorted(out)


def read_bdf(path: Path, w: int, h: int) -> dict[int, list[int]]:
    """{character: rows}, a row as a number whose bit 0 is the left dot."""
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != SHA256[path.name]:
        die(f"{path.name} is not the file this script knows (SHA-256)")
    font = {}
    for block in data.decode("latin-1").split("\nSTARTCHAR ")[1:]:
        lines = block.splitlines()
        field = {k: v for k, _, v in (line.partition(" ") for line in lines)}
        if field["BBX"].split()[:2] != [str(w), str(h)]:
            die(f"{path.name}: {lines[0]} has another box")
        at = lines.index("BITMAP") + 1
        skip = -w % 8
        rows = [int(x, 16) >> skip for x in lines[at:at + h]]
        font[int(field["ENCODING"])] = [int(f"{r:0{w}b}"[::-1], 2) for r in rows]
    return font


def read_drawings(path: Path) -> list[tuple]:
    """[(name, characters, (width, height), rows)] of a drawing file."""
    out = []
    for n, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if line.startswith("= "):
            name, sep, chars = line[2:].partition(": ")
            if not sep or not chars:
                die(f"{path.name}:{n}: '= name: characters'")
            out.append((name, chars, []))
        elif line and not line.startswith("//"):
            if not out or set(line) - set("#."):
                die(f"{path.name}:{n}: a drawing has only '#' and '.'")
            out[-1][2].append(line)
    for name, _, rows in out:
        if not rows or len({len(r) for r in rows}) != 1:
            die(f"{path.name}: '{name}' has rows of different lengths")
    return [(n, c, (len(r[0]), len(r)), [int(x[::-1].replace("#", "1").replace(".", "0"), 2) for x in r])
            for n, c, r in out]


def trim(rows: list[int]) -> tuple[int, list[int]]:
    """(first row, rows) without the empty ones above and below."""
    full = [i for i, r in enumerate(rows) if r]
    return (full[0], rows[full[0]:full[-1] + 1]) if full else (0, [])


def mirrored(rows: list[int], width: int) -> bool:
    return all(r == int(f"{r:0{width}b}"[::-1], 2) for r in rows)


def pack(pictures: list[list[int]], width: int) -> tuple[list[int], list[int], bytes]:
    """(index, common rows, bytes) of a list of pictures."""
    seen = Counter()
    for rows in pictures:
        last = None
        for r in trim(rows)[1]:
            seen[r] += r != last
            last = r
    common = [r for r, _ in sorted(seen.items(), key=lambda e: (-e[1], e[0]))[:32]]
    common += [0] * (32 - len(common))
    code = {r: i for i, r in reversed(list(enumerate(common)))}
    index, out = [], bytearray()
    for i, rows in enumerate(pictures):
        if i % EVERY == 0:
            index.append(len(out))
        top, rows = trim(rows)
        bits, n = top | len(rows) << 5, 10
        plain = width
        if width == 20:
            half = mirrored(rows, width)
            bits, n, plain = bits | half << n, n + 1, width // 2 if half else width
        last = None
        for r in rows:
            if r == last:
                bits, n = bits | 1 << n, n + 1
            elif r in code:
                bits, n = bits | 2 << n | code[r] << n + 2, n + 7
            else:
                bits, n = bits | (r & (1 << plain) - 1) << n + 2, n + 2 + plain
            last = r
        out += bits.to_bytes((n + 7) // 8, "little")
    if index and index[-1] > 0xFFFF:
        die("a set is over 64 KiB")
    return index, common, bytes(out)


def check(pictures: list[list[int]]) -> int:
    """CRC-32 of every row of every picture (32 rows of 32 bits each): the test's proof that Rust reads what we packed."""
    crc = 0
    for rows in pictures:
        rows = rows + [0] * (32 - len(rows))
        crc = zlib.crc32(b"".join(r.to_bytes(4, "little") for r in rows), crc)
    return crc


def numbers(values: list, per: int) -> str:
    lines = [", ".join(str(v) for v in values[i:i + per]) for i in range(0, len(values), per)]
    return "".join(f"    {line},\n" for line in lines)


def rust_set(name: str, doc: str, pictures: list[list[int]], width: int) -> tuple[int, str]:
    index, common, data = pack(pictures, width)
    return len(data) + 2 * len(index) + 4 * 32, f"""
/// {doc}
pub static {name}: Set = Set {{
    width: {width},
    count: {len(pictures)},
    index: &{name}_INDEX,
    common: &{name}_COMMON,
    bits: &{name}_BITS,
}};
#[cfg(test)]
pub const {name}_CHECK: u32 = {check(pictures):#010x};
static {name}_INDEX: [u16; {len(index)}] = [
{numbers(index, 20)}];
static {name}_COMMON: [u32; 32] = [
{numbers(common, 16)}];
static {name}_BITS: [u8; {len(data)}] = [
{numbers(data, 28)}];
"""


HEAD = """//! Made by tools/gen_font.py: do not edit. {}
#![cfg_attr(rustfmt, rustfmt_skip)]
use super::Set;
"""


def letters(folder: str) -> None:
    chars = wanted()
    own = read_drawings(GFX / "font/letters.txt")
    ranges = []
    for c in chars:
        if ranges and ranges[-1][0] + ranges[-1][1] == c:
            ranges[-1][1] += 1
        else:
            ranges.append([c, 1])
    text = HEAD.format('The letters are X.Org\'s "misc-fixed"\n'
                       '//! (`10x20.bdf` and `8x13.bdf` of its `font/misc-misc`), "Public domain font.  Share and enjoy.", and a few of\n'
                       "//! our own (gfx/font/letters.txt).")
    text += f"""
/// The letters of both sets in their order: runs of `(first, how many)`.
pub static RUNS: [(u16, u16); {len(ranges)}] = [
{numbers([f"({a:#x}, {n})" for a, n in ranges], 10)}];
"""
    total = 4 * len(ranges)
    for name, w, h in (("LARGE", 10, 20), ("SMALL", 8, 13)):
        font = read_bdf(Path(folder) / f"{w}x{h}.bdf", w, h)
        for title, cs, size, rows in own:
            if size == (w, h):
                for c in cs:
                    if ord(c) in font:
                        die(f"letters.txt: '{title}' is in {w}x{h} already")
                    font[ord(c)] = rows
        missing = [f"{c:x}" for c in chars if c not in font]
        size, part = rust_set(name, f"{w}x{h}, one cell each.", [font.get(c, []) for c in chars], w)
        total += size
        text += part
        print(f"{w}x{h}: {len(chars)} letters, {size} bytes" + (f", without {' '.join(missing)}" if missing else ""))
    (GFX / "src/font/letters.rs").write_text(text, encoding="utf-8")
    print(f"letters: {total} bytes")


def key(c: str) -> int:
    """A character as the 16 bits the table has: those from U+1F000 on lie below the ones of the first plane we use."""
    n = ord(c)
    if 0x1F000 <= n < 0x20000:
        return n - 0x1F000
    if 0x2000 <= n < 0x10000:
        return n
    die(f"U+{n:04X} is no emoji this table can hold")


def emoji() -> None:
    drawings = read_drawings(GFX / "font/emoji.txt")
    table = {}
    for i, (name, chars, size, _) in enumerate(drawings):
        if size != (20, 20):
            die(f"'{name}' is {size[0]}x{size[1]}, not 20x20")
        for c in chars:
            if key(c) in table:
                die(f"U+{ord(c):04X} is drawn twice, the second time as '{name}'")
            table[key(c)] = i
    if len(drawings) > 255:
        die("over 255 drawings")
    steps, at = [], 0
    for k in sorted(table):
        while k - at > 255:
            steps.append((255, 255))
            at += 255
        steps.append((k - at, table[k]))
        at = k
    size, part = rust_set("EMOJI", "The drawings, 20x20, two cells each.", [r for *_, r in drawings], 20)
    text = HEAD.format("The drawings are ours, from gfx/font/emoji.txt.") + f"""
/// The characters that have a drawing, in their order, those from U+1F000 on less 0x1F000: how far each lies after the one
/// before, and its drawing (255: none, only a step).
pub static KEYS: [(u8, u8); {len(steps)}] = [
{numbers([f"({a}, {b})" for a, b in steps], 14)}];
""" + part
    (GFX / "src/font/emoji.rs").write_text(text, encoding="utf-8")
    print(f"emoji: {len(drawings)} drawings for {len(table)} characters, {size + 2 * len(steps)} bytes")


if __name__ == "__main__":
    if sys.argv[1:] == ["emoji"]:
        emoji()
    elif len(sys.argv) == 3 and sys.argv[1] == "letters":
        letters(sys.argv[2])
    else:
        sys.exit(__doc__)
