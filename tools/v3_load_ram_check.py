#!/usr/bin/env python3
"""Refuse a RAM image that could touch flash or leave the v3 kernel's RAM window (#614, limits from #611).

    v3_load_ram_check.py <image.elf|image.bin> [--min-headroom BYTES]

Accepts an ELF32 (program headers) or an esptool image (what `elf2image` writes). Exit 0 when every segment fits,
1 with one reason per line on stderr otherwise.

  L2MEM      0x4FF00000-0x4FFC0000   every segment, bss included
  loaded     0x4FF00000-INTACT        every byte the image writes, up to `__map_ram_intact` of kernel/link-esp32p4.ld (0x4FF38FC0:
                             the ROM's RAM download corrupts what it loads past it, #792, #800; the ROM stack is at 0x4FF3AFC0);
                             an image above it must be flashed (slot-booted) instead, which does not go through the download
  --min-headroom N   also require the loaded end to sit N bytes below the intact limit (#827: the c6 bench images keep 1 KiB)
  flash      0x40000000-0x4BFFFFFF and 0x80000000 up  named in the message; both are outside L2MEM anyway
"""
import pathlib
import re
import struct
import sys

L2_LO, L2_HI = 0x4FF00000, 0x4FFC0000


def ld_const(name: str) -> int:
    """An absolute symbol of kernel/link-esp32p4.ld, the one place the bound is written (#800; main's checkout)."""
    ld = pathlib.Path(__file__).resolve().parent.parent / "kernel" / "link-esp32p4.ld"
    m = re.search(rf"^{name}\s*=\s*(0x[0-9A-Fa-f]+);", ld.read_text(), re.M)
    if not m:
        raise SystemExit(f"v3_load_ram_check: {name} not found in {ld}")
    return int(m.group(1), 16)


LOAD_LO, LOAD_HI = 0x4FF00000, ld_const("__map_ram_intact")  # LOAD_HI = bench LR_LOAD_HI (#740, #800)
MAX_SEGMENTS = 16


def flash_mapped(a: int) -> bool:
    return 0x40000000 <= a <= 0x4BFFFFFF or a >= 0x80000000


def check_range(what: str, lo: int, size: int, win_lo: int, win_hi: int, win_name: str, errs: list) -> None:
    hi = lo + size
    if size == 0:
        return
    if flash_mapped(lo) or flash_mapped(hi - 1):
        errs.append(f"{what}: 0x{lo:08x}+0x{size:x} is in the flash-mapped range")
    elif lo < win_lo or hi > win_hi:
        errs.append(f"{what}: 0x{lo:08x}-0x{hi:08x} is outside {win_name} 0x{win_lo:08x}-0x{win_hi:08x}")


def check_elf(d: bytes, errs: list) -> None:
    if d[4] != 1 or d[5] != 1:
        errs.append("ELF is not 32-bit little-endian")
        return
    (phoff,) = struct.unpack_from("<I", d, 28)
    phentsize, phnum = struct.unpack_from("<HH", d, 42)
    if phentsize < 32 or phnum > 64 or phoff + phentsize * phnum > len(d):
        errs.append("ELF program header table is malformed")
        return
    loads = 0
    for i in range(phnum):
        ptype, off, vaddr, paddr, filesz, memsz = struct.unpack_from("<IIIIII", d, phoff + i * phentsize)
        if ptype != 1:
            continue
        loads += 1
        if off + filesz > len(d):
            errs.append(f"segment {i}: file data runs past the end of the file")
        for name, addr in (("vaddr", vaddr), ("paddr", paddr)):
            check_range(f"segment {i} {name}", addr, memsz, L2_LO, L2_HI, "L2MEM", errs)
            check_range(f"segment {i} loaded {name}", addr, filesz, LOAD_LO, LOAD_HI, "the loaded window (an image past it is corrupted by the ROM download: flash it instead, #800)", errs)
    if loads == 0:
        errs.append("ELF has no loadable segment")


def check_bin(d: bytes, errs: list) -> None:
    if len(d) < 24:
        errs.append("image is shorter than its header")
        return
    nseg = d[1]
    (entry,) = struct.unpack_from("<I", d, 4)
    if nseg == 0 or nseg > MAX_SEGMENTS:
        errs.append(f"image claims {nseg} segments")
        return
    check_range("entry", entry, 1, LOAD_LO, LOAD_HI, "the loaded window (an image past it is corrupted by the ROM download: flash it instead, #800)", errs)
    pos = 24
    for i in range(nseg):
        if pos + 8 > len(d):
            errs.append(f"segment {i}: header is cut off")
            return
        addr, size = struct.unpack_from("<II", d, pos)
        if pos + 8 + size > len(d):
            errs.append(f"segment {i}: data runs past the end of the file")
            return
        check_range(f"segment {i}", addr, size, LOAD_LO, LOAD_HI, "the loaded window (an image past it is corrupted by the ROM download: flash it instead, #800)", errs)
        pos += 8 + size


def loaded_end(d: bytes) -> int:
    """Highest loaded byte + 1 of an ELF or esptool image (0 for anything else)."""
    if d[:1] == b"\xe9" and len(d) >= 24:
        end, pos = 0, 24
        for _ in range(d[1]):
            addr, size = struct.unpack_from("<II", d, pos)
            end = max(end, addr + size)
            pos += 8 + size
        return end
    if d[:4] != b"\x7fELF" or len(d) < 52:
        return 0
    (phoff,) = struct.unpack_from("<I", d, 28)
    phentsize, phnum = struct.unpack_from("<HH", d, 42)
    end = 0
    for i in range(min(phnum, 64)):
        ptype, _off, vaddr, _paddr, filesz, _memsz = struct.unpack_from("<IIIIII", d, phoff + i * phentsize)
        if ptype == 1 and filesz:
            end = max(end, vaddr + filesz)
    return end


def main() -> int:
    args = sys.argv[1:]
    min_headroom = 0
    if len(args) == 3 and args[1] == "--min-headroom" and args[2].isdigit():
        min_headroom = int(args[2])
        args = args[:1]
    if len(args) != 1:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        with open(args[0], "rb") as f:
            d = f.read()
    except OSError as e:
        print(f"cannot read image: {e}", file=sys.stderr)
        return 1
    errs: list = []
    if d[:4] == b"\x7fELF" and len(d) >= 52:
        check_elf(d, errs)
    elif d[:1] == b"\xe9":
        check_bin(d, errs)
    else:
        errs.append("not an ELF and not an esptool image")
    if min_headroom:
        end = loaded_end(d)
        if end == 0:
            errs.append("--min-headroom needs an ELF or esptool image")
        elif end + min_headroom > LOAD_HI:
            errs.append(f"loaded end 0x{end:08x} leaves {max(LOAD_HI - end, 0)} B below 0x{LOAD_HI:08x}, want >= {min_headroom} B")
    for e in errs:
        print(f"refused: {e}", file=sys.stderr)
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main())
