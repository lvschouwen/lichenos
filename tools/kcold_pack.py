#!/usr/bin/env python3
"""Build the KCOLD blob from a linked kernel ELF (#793, kcore/src/kcold.rs is the format's other side).

    kcold_pack.py blob  <kernel.elf> <blob.bin> [<desc.bin>]   dump .text.kcold into a blob (+ the 48-byte descriptor)
    kcold_pack.py patch <kernel.elf> <desc.bin> <out.elf>      write the descriptor into the ELF's .lichen.kcold section
    kcold_pack.py slot  <kernel.bin> <blob.bin> <out.bin>      the flashable slot image: the kernel image, 0xFF up to SLOT_OFFSET, the blob
    kcold_pack.py verify-slot <slot.bin> <kernel.elf>          the blob in the slot image is the one the image's own descriptor names
    kcold_pack.py check <blob.bin>                             parse and verify a blob

The blob is a 256-byte header (magic LKCD, version, entry count, body length, SHA-256 of the header with its hash field
zeroed followed by the body, a table of entry offsets) and the body, the bytes of `.text.kcold`. Entries are the symbols
`__kcold_entry_<n>` (n = the call table id): their offsets into the section. Which ids exist depends on the image's
features, so an id without a symbol is `ABSENT` in the table and the kernel never calls it. An ELF whose section is empty
has no cold code: `blob` prints that and writes nothing, and the descriptor stays all zero.

The descriptor (48 bytes, section `.lichen.kcold` of the kernel image): magic LKCH, the blob length, the blob's SHA-256. It
is patched in after the link, because the hash is of code linked against that very image.
"""
import hashlib
import re
import struct
import sys

MAGIC = b"LKCD"
VERSION = 1
HEADER_LEN = 256
MAX_ENTRIES = 32
ABSENT = 0xFFFFFFFF
ENTRY_SYMBOL = re.compile(rb"__kcold_entry_(\d+)$")
BODY_MAX = 256 * 1024
OFF_SHA = 16
OFF_TABLE = 48
DESC_MAGIC = b"LKCH"
DESC_LEN = 48
SECTION = b".text.kcold"
DESC_SECTION = b".lichen.kcold"


class PackError(Exception):
    pass


def _digest(header: bytes, body: bytes) -> bytes:
    h = hashlib.sha256()
    h.update(header[:OFF_SHA] + bytes(32) + header[OFF_SHA + 32:HEADER_LEN])
    h.update(body)
    return h.digest()


def build_blob(body: bytes, entries: list) -> bytes:
    if not body or len(body) > BODY_MAX:
        raise PackError(f"the cold body is {len(body)} bytes, want 1..{BODY_MAX}")
    if not entries or len(entries) > MAX_ENTRIES:
        raise PackError(f"{len(entries)} entries, want 1..{MAX_ENTRIES}")
    for e in entries:
        if e != ABSENT and (e % 2 or not 0 <= e < len(body)):
            raise PackError(f"entry offset {e:#x} is odd or outside the body")
    h = bytearray(HEADER_LEN)
    h[:4] = MAGIC
    struct.pack_into("<HHI", h, 4, VERSION, len(entries), len(body))
    for i, e in enumerate(entries):
        struct.pack_into("<I", h, OFF_TABLE + 4 * i, e)
    h[OFF_SHA:OFF_SHA + 32] = _digest(bytes(h), body)
    return bytes(h) + body


def descriptor(blob: bytes) -> bytes:
    return DESC_MAGIC + struct.pack("<I", len(blob)) + bytes(8) + hashlib.sha256(blob).digest()


def parse_blob(blob: bytes) -> list:
    """The entry offsets of a verified blob; PackError on any bad shape (the same rules as kcore::kcold::parse)."""
    if len(blob) < HEADER_LEN or blob[:4] != MAGIC:
        raise PackError("not a kcold blob")
    ver, n, length = struct.unpack_from("<HHI", blob, 4)
    if ver != VERSION or not 1 <= n <= MAX_ENTRIES:
        raise PackError("bad version or entry count")
    if any(blob[12:OFF_SHA]) or any(blob[OFF_TABLE + 4 * n:HEADER_LEN]):
        raise PackError("reserved header bytes are not zero")
    if not 1 <= length <= BODY_MAX or len(blob) != HEADER_LEN + length:
        raise PackError("bad body length")
    entries = list(struct.unpack_from(f"<{n}I", blob, OFF_TABLE))
    if any(e != ABSENT and (e % 2 or e >= length) for e in entries):
        raise PackError("bad entry offset")
    if _digest(blob[:HEADER_LEN], blob[HEADER_LEN:]) != blob[OFF_SHA:OFF_SHA + 32]:
        raise PackError("hash mismatch")
    return entries


def elf_parts(d: bytes):
    """(sections {name: (offset, size, addr)}, symbols {name: value}) of an ELF32 LE."""
    if d[:4] != b"\x7fELF" or d[4] != 1 or d[5] != 1:
        raise PackError("not a little-endian ELF32")
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    raw = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]
    names = raw[shstrndx][4]

    def cstr(base, off):
        return d[base + off:d.index(b"\0", base + off)]

    secs, syms = {}, {}
    for sh_name, typ, _fl, addr, off, size, link, *_ in raw:
        secs[cstr(names, sh_name)] = (off, size, addr, typ)
        if typ == 2:
            stroff = raw[link][4]
            for i in range(size // 16):
                st_name, st_value, *_ = struct.unpack_from("<IIIBBH", d, off + 16 * i)
                syms[cstr(stroff, st_name)] = st_value
    return secs, syms


def entry_table(syms: dict, addr: int) -> list:
    """The call table of an ELF's symbols: every `__kcold_entry_<n>` at index n, ABSENT where the image has none."""
    found = {int(m.group(1)): v - addr for n, v in syms.items() if (m := ENTRY_SYMBOL.match(n))}
    if not found:
        return []
    if max(found) >= MAX_ENTRIES:
        raise PackError(f"entry id {max(found)} is past the table's {MAX_ENTRIES}")
    return [found.get(i, ABSENT) for i in range(max(found) + 1)]


def blob_from_elf(d: bytes):
    """(blob, descriptor) of the ELF's cold code, or None when `.text.kcold` is empty or absent."""
    secs, syms = elf_parts(d)
    sec = secs.get(SECTION)
    if not sec or not sec[1]:
        return None
    off, size, addr, _typ = sec
    blob = build_blob(d[off:off + size], entry_table(syms, addr))
    return blob, descriptor(blob)


def patch_descriptor(d: bytes, desc: bytes) -> bytes:
    secs, _ = elf_parts(d)
    sec = secs.get(DESC_SECTION)
    if not sec or sec[1] != DESC_LEN:
        raise PackError(f"the ELF has no {DESC_SECTION.decode()} section of {DESC_LEN} bytes")
    out = bytearray(d)
    out[sec[0]:sec[0] + DESC_LEN] = desc
    return bytes(out)


SLOT_OFFSET = 0x40000
SLOT_SIZE = 0x600000
BUNDLE_OFFSET = 0x90000  # the blob ends before the bundle (kcore sysimg::BUNDLE_OFFSET)


def slot_image(kernel: bytes, blob: bytes) -> bytes:
    """The kernel image, then the blob at SLOT_OFFSET (0xFF between): what is written at the kernel slot."""
    if len(kernel) > SLOT_OFFSET:
        raise PackError(f"the kernel image is {len(kernel):#x} bytes, past the blob's offset {SLOT_OFFSET:#x}")
    if SLOT_OFFSET + len(blob) > BUNDLE_OFFSET:
        raise PackError("the blob runs into the bundle's offset")
    return kernel.ljust(SLOT_OFFSET, b"\xff") + blob


def image_bytes_at(slot: bytes, addr: int, n: int) -> bytes:
    """`n` bytes of the ESP image at the link address `addr` (walks its segment table)."""
    if slot[0] != 0xE9:
        raise PackError("not an esptool image")
    off = 24
    for _ in range(slot[1]):
        seg_addr, size = struct.unpack_from("<II", slot, off)
        if seg_addr <= addr and addr + n <= seg_addr + size:
            return slot[off + 8 + addr - seg_addr:off + 8 + addr - seg_addr + n]
        off += 8 + size
    raise PackError(f"no image segment holds {addr:#x}")


def verify_slot(slot: bytes, elf: bytes) -> int:
    """The descriptor as the booted image carries it must name exactly the blob at SLOT_OFFSET of the slot image."""
    secs, syms = elf_parts(elf)
    sec = secs.get(DESC_SECTION)
    if not sec:
        raise PackError("the ELF has no descriptor section")
    desc = image_bytes_at(slot, sec[2], DESC_LEN)
    if desc[:4] != DESC_MAGIC:
        raise PackError("the image's descriptor is not patched")
    length = struct.unpack_from("<I", desc, 4)[0]
    blob = slot[SLOT_OFFSET:SLOT_OFFSET + length]
    if len(blob) != length or hashlib.sha256(blob).digest() != desc[16:48]:
        raise PackError("the blob in the slot image is not the one the image's descriptor names")
    entries = parse_blob(blob)
    # every cold function the ELF has must be callable from this blob: a missing one is silent on the badge (NotReady)
    cold = secs.get(SECTION)
    if cold and entries != entry_table(syms, cold[2]):
        raise PackError("the blob's entry table is not the ELF's __kcold_entry_* symbols")
    return length


def main(argv):
    try:
        if argv[1:2] == ["blob"] and len(argv) in (4, 5):
            r = blob_from_elf(open(argv[2], "rb").read())
            if r is None:
                print("kcold_pack: .text.kcold is empty: no cold code, no blob")
                return 0
            open(argv[3], "wb").write(r[0])
            if len(argv) == 5:
                open(argv[4], "wb").write(r[1])
            print(f"kcold_pack: blob {len(r[0])} bytes, sha256 {hashlib.sha256(r[0]).hexdigest()}")
        elif argv[1:2] == ["patch"] and len(argv) == 5:
            open(argv[4], "wb").write(patch_descriptor(open(argv[2], "rb").read(), open(argv[3], "rb").read()))
        elif argv[1:2] == ["slot"] and len(argv) == 5:
            open(argv[4], "wb").write(slot_image(open(argv[2], "rb").read(), open(argv[3], "rb").read()))
        elif argv[1:2] == ["verify-slot"] and len(argv) == 4:
            n = verify_slot(open(argv[2], "rb").read(), open(argv[3], "rb").read())
            print(f"kcold_pack: slot image carries the {n}-byte blob its descriptor names")
        elif argv[1:2] == ["check"] and len(argv) == 3:
            print(f"kcold_pack: ok, {len(parse_blob(open(argv[2], 'rb').read()))} entries")
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (PackError, OSError, struct.error, ValueError) as e:
        print(f"kcold_pack: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
