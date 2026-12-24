#!/usr/bin/env python3
"""Check the v3 ESP32-P4 bring-up image is RAM-only and inside the limits (#611).

    check_image.py [--prod] [--ram-run] [--flash-only] [--kcold] <kernel.elf> <kernel.bin>
    check_image.py --ram-text <image.elf>
    check_image.py --core-apps-only <kernel.elf>...

--prod (#662b): the image is a prod kernel, whose apps run in PSRAM: no app slot is linked into the L2MEM
0x4FF60000..0x4FF80000 (`_udata` == `_eudata`, no loaded section there). The kernel's own bss and stacks may run into
it (#852). The check images
keep the slots for their fixed-slot rows and are not given the flag: without it the 4 KB U data page must be there.

--kcold (#793): the image is a slot-boot profile that may carry cold code (`.text.kcold`, linked at KCOLD in PSRAM, dumped by
build.sh into a blob the kernel copies from the booted slot's flash). Without the flag a non-empty `.text.kcold` is a finding:
a load-ram image has no slot to read the blob from, so it keeps its cold code resident. With it the section must lie inside KCOLD.

--flash-only (#630): the image is booted from a slot (or flashed), never loaded by the ROM's RAM download: the boot stage copies it, so
the whole #740 window [LOAD_BASE, LOAD_LIMIT) holds and #777's load-ram bound does not apply. Without the flag (a load-ram image, or
one not yet classified) the stricter LOAD_RAM_END is the limit.

--ram-text: the `.text.ram*` input sections (cache maintenance, platform psram/map.rs), bounded by the link-script symbols
_ram_text_start/_ram_text_end, must be a non-empty range in L2MEM.

--core-apps-only (#711): the flash holds the OS and the core apps only. Each given prod kernel ELF is scanned for embedded
app images (the "LAPP" header word of any ABI version, an entry 24 bytes past the text base, 20 for an ABI older than
lichen-abi's PLACE_LEN_ABI, an end past the entry); one whose sha256 is not in CORE_APPS is a finding. CORE_APPS is empty until home, settings, status and the
updater exist; the bench images (check, health-bench, gfx-bench) keep their test apps and are not given the flag.

ELF: every PT_LOAD with file content lies in the load window [LOAD_BASE, LOAD_LIMIT); every PT_LOAD without file
content (NOLOAD: bss, stacks) lies in [NOLOAD_BASE, NOLOAD_LIMIT); nothing is mapped anywhere else (no flash, no
cache window). BIN (the esptool image the ROM loads): same window for every segment, and the entry is inside it.
MAP (#662, same mode): the link script's __map_* symbols equal MAP below (and test_check_image.py holds MAP against
platform/esp32p4/src/mem.rs and the link script's own lines); every allocated section lies in its region (loaded in
`load`, NOLOAD in `noload`, only .udata in `slots`), no two overlap; the link markers sit at the region edges. A
missing symbol is a finding.
The numbers mirror platform/esp32p4/src/mem.rs and kernel/link-esp32p4.ld.
Exit 0 = clean, 1 = findings (printed), 2 = unreadable input.
"""
import hashlib
import pathlib
import re
import struct
import sys

LOAD_BASE = 0x4FF01000  # #740
LOAD_LIMIT = 0x4FF3ABD0
# #777: a load-ram image must end below this, under the link window (a flash-only image, `--flash-only`, may end up to LOAD_LIMIT). The ROM download mode faulted writing a segment
# that ended at 0x4FF3A9C0 (0x210 under LOAD_LIMIT); images ending at 0x4FF39BB0 and lower load. Conservative until the
# real bound is measured (bisect with a padded image, or the ROM's own RAM use at the top of L2MEM).
LOAD_RAM_END = 0x4FF3A000
# #792: what the ROM's RAM download leaves INTACT is lower than what it merely accepts. check-b at 2ec26bab ended at
# 0x4FF392D0 and booted with its libcore rodata damaged (decimal digits and "0x" printed blank, then an instruction fetch
# from address 0); a padded check-c ending at 0x4FF394C8 failed the same way, while check-b ended 0x4FF38130 (225,584 B)
# ran every row. #800 measured it: the ROM zeroes 16 bytes at 0x4FF38FC0. An image the bench loads by RAM download
# (`--ram-run`) must end at or below `__map_ram_intact` of kernel/link-esp32p4.ld, the one source of that bound.
def _ld_const(name: str) -> int:
    """An absolute symbol of kernel/link-esp32p4.ld (the one place the load-ram bound is written, #800)."""
    ld = pathlib.Path(__file__).resolve().parent.parent / "kernel" / "link-esp32p4.ld"
    m = re.search(rf"^{name}\s*=\s*(0x[0-9A-Fa-f]+);", ld.read_text(), re.M)
    if not m:
        raise SystemExit(f"check_image: {name} not found in {ld}")
    return int(m.group(1), 16)


LOAD_RAM_INTACT_END = _ld_const("__map_ram_intact")
NOLOAD_BASE = 0x4FF40000
NOLOAD_LIMIT = 0x4FF80000
PT_LOAD = 1
L2MEM_BASE = 0x4FF00000
L2MEM_LIMIT = 0x4FFC0000
# The L2MEM regions in address order (#662): name -> start; each ends where the next starts, the last at l2mem_end.
MAP = {
    "l2mem": 0x4FF00000,  # the base of L2MEM: an empty region since #740 (the handoff page starts there)
    "handoff": 0x4FF00000,  # the stage's handoff page (BootInfo at 0x4FF00C00)
    "load": LOAD_BASE,
    "rom": LOAD_LIMIT,  # ROM data and stack
    "noload": NOLOAD_BASE,  # kernel bss and stacks
    "slots": 0x4FF60000,  # fixed L2MEM app slots
    "l2cache": NOLOAD_LIMIT,
    "l2mem_end": L2MEM_LIMIT,
}
SHT_NOBITS = 8
SHF_ALLOC = 2
KERNEL_NOBITS = (b".bss", b".stack", b".stack1")  # the kernel's own zero-initialised memory


def check_elf_bytes(d: bytes, kcold: bool = False) -> list[str]:
    if d[:4] != b"\x7fELF" or d[4] != 1 or d[5] != 1:
        raise ValueError("not a little-endian ELF32")
    phoff, = struct.unpack_from("<I", d, 0x1C)
    phentsize, phnum = struct.unpack_from("<HH", d, 0x2A)
    errs = []
    for i in range(phnum):
        p_type, _off, vaddr, paddr, filesz, memsz, _flags, _align = struct.unpack_from("<8I", d, phoff + i * phentsize)
        if p_type != PT_LOAD or memsz == 0:
            continue
        if kcold and KCOLD_BASE <= vaddr and vaddr + memsz <= KCOLD_BASE + KCOLD_LEN:
            continue  # the cold code's own segment (#793): never loaded, it goes into the slot blob (check_kcold_bytes)
        if filesz:
            lo, hi, what = LOAD_BASE, LOAD_LIMIT, "loaded"
            span = (paddr, paddr + filesz)
        else:
            lo, hi, what = NOLOAD_BASE, NOLOAD_LIMIT, "NOLOAD"
            span = (paddr, paddr + memsz)
        if vaddr != paddr:
            errs.append(f"elf segment {i}: vaddr {vaddr:#x} != paddr {paddr:#x}")
        if not (lo <= span[0] and span[1] <= hi):
            errs.append(f"elf segment {i} ({what}) {span[0]:#x}..{span[1]:#x} outside {lo:#x}..{hi:#x}")
        if filesz and memsz != filesz:
            # a loaded segment with a zero tail would make the ROM load or skip bytes the linker meant to be bss
            errs.append(f"elf segment {i}: memsz {memsz:#x} != filesz {filesz:#x}")
    return errs


# Core apps allowed in a prod image (#711): sha256 hex of the whole app image -> name. Empty for now.
CORE_APPS: dict[str, str] = {}
APP_MAGIC = struct.pack("<I", 0x5050414C)  # abi IMAGE_MAGIC, "LAPP"
# magic, ABI version, entry, heap start, image end, and from lichen-abi PLACE_LEN_ABI on the place len (#749); an older
# image has the first five words only.
APP_HEADER = 24
APP_HEADER_V1 = 20
# No app image is larger than this (a group of 8 link places is 512 KB, #749); bounds a stray magic word.
APP_MAX = 1 << 20


def place_len_abi(src: str) -> int:
    """lichen-abi's PLACE_LEN_ABI from abi/src/lib.rs (a literal, or ABI_VERSION before the bump), as build.sh reads
    ABI_VERSION: the layout of an image header follows its ABI word, as in the kernel's image_header_len."""
    m = re.search(r"^pub const PLACE_LEN_ABI: u32 = (\w+);$", src, re.M)
    if m and m.group(1) == "ABI_VERSION":
        m = re.search(r"^pub const ABI_VERSION: u32 = (\w+);$", src, re.M)
    if not m or not m.group(1).isdigit():
        raise ValueError("PLACE_LEN_ABI not found in abi/src/lib.rs")
    return int(m.group(1))


PLACE_LEN_ABI = place_len_abi((pathlib.Path(__file__).resolve().parent.parent / "abi" / "src" / "lib.rs").read_text())


def embedded_apps(d: bytes) -> list[tuple[int, int, str]]:
    """(file offset, length, sha256) of every app image embedded in the bytes. Any ABI version and any link address:
    the header is the magic word, then entry = text base + the header length its ABI word gives (24, or 20 below
    PLACE_LEN_ABI) and an image end past the entry, so a new ABI version or a new link place cannot slip through. Image
    length = end - text base."""
    out, i = [], d.find(APP_MAGIC)
    while i >= 0:
        if i + APP_HEADER_V1 <= len(d):
            abi, entry, _heap, end = struct.unpack_from("<IIII", d, i + 4)
            hl = APP_HEADER if abi >= PLACE_LEN_ABI else APP_HEADER_V1
            n = end - (entry - hl)
            if i + hl <= len(d) and entry >= hl and end > entry and n <= min(APP_MAX, len(d) - i):
                out.append((i, n, hashlib.sha256(d[i:i + n]).hexdigest()))
        i = d.find(APP_MAGIC, i + 1)
    return out


def check_core_apps_bytes(d: bytes) -> list[str]:
    """#711: every app image embedded in a prod kernel must be a core app."""
    return [
        f"embeds an app image at file offset {off:#x} ({n} bytes, sha256 {h[:16]}) that is not a core app"
        for off, n, h in embedded_apps(d)
        if h not in CORE_APPS
    ]


def check_ram_text_bytes(d: bytes) -> list[str]:
    """The link-script markers `_ram_text_start` / `_ram_text_end` (the `.text.ram*` input sections) bound a non-empty range
    inside L2MEM."""
    if d[:4] != b"\x7fELF" or d[4] != 1 or d[5] != 1:
        raise ValueError("not a little-endian ELF32")
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, _shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    secs = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]
    syms = {}
    for _name, typ, _flags, _addr, off, size, link, *_ in secs:
        if typ != 2:  # SHT_SYMTAB
            continue
        stroff = secs[link][4]
        for i in range(size // 16):
            st_name, st_value, *_ = struct.unpack_from("<IIIBBH", d, off + 16 * i)
            end = d.index(b"\0", stroff + st_name)
            syms[d[stroff + st_name:end]] = st_value
    lo, hi = syms.get(b"_ram_text_start"), syms.get(b"_ram_text_end")
    if lo is None or hi is None:
        return ["_ram_text_start/_ram_text_end missing (the cache sync code must be placed explicitly)"]
    if not (lo < hi and L2MEM_BASE <= lo and hi <= L2MEM_LIMIT):
        return [f".text.ram {lo:#x}..{hi:#x} is empty or not inside L2MEM {L2MEM_BASE:#x}..{L2MEM_LIMIT:#x}"]
    return []


def elf_sections_and_symbols(d: bytes):
    """[(name, type, flags, addr, size)] of every section, and {name: value} of the symbol table."""
    if d[:4] != b"\x7fELF" or d[4] != 1 or d[5] != 1:
        raise ValueError("not a little-endian ELF32")
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    raw = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]
    names = raw[shstrndx][4] if 0 < shstrndx < shnum else None

    def cstr(base, off):
        return d[base + off:d.index(b"\0", base + off)]

    secs, syms = [], {}
    for sh_name, typ, flags, addr, off, size, link, *_ in raw:
        secs.append((cstr(names, sh_name) if names is not None else b"", typ, flags, addr, size))
        if typ == 2:  # SHT_SYMTAB
            stroff = raw[link][4]
            for i in range(size // 16):
                st_name, st_value, *_ = struct.unpack_from("<IIIBBH", d, off + 16 * i)
                syms[cstr(stroff, st_name)] = st_value
    return secs, syms


def region_bounds() -> dict:
    keys = list(MAP)
    return {k: (MAP[k], MAP[keys[i + 1]]) for i, k in enumerate(keys[:-1])}


def check_map_bytes(d: bytes, kcold: bool = False, prod: bool = False) -> list[str]:
    """#662: the link script's map, every allocated section inside its region, the link markers at the edges. `prod`
    (any image that is not a check image, #852): its NOLOAD (bss, stacks) may run past the unused app slots to the L2
    cache carve; a check image's stays below them."""
    secs, syms = elf_sections_and_symbols(d)
    errs = []
    for k, v in MAP.items():
        got = syms.get(b"__map_" + k.encode())
        if got != v:
            errs.append(f"map: __map_{k} is {'missing' if got is None else hex(got)}, want {v:#x}")
    reg = region_bounds()
    spans = []
    for name, typ, flags, addr, size in secs:
        if not flags & SHF_ALLOC or size == 0:
            continue
        if kcold and name == b".text.kcold":
            continue  # placed in KCOLD, bounded by check_kcold_bytes (#793)
        want = "slots" if name == b".udata" else ("noload" if typ == SHT_NOBITS else "load")
        lo, hi = reg[want]
        if want == "noload" and prod:
            hi = reg["slots"][1]
        if not (lo <= addr and addr + size <= hi):
            errs.append(f"map: section {name.decode()} {addr:#x}..{addr + size:#x} outside {want} {lo:#x}..{hi:#x}")
        spans.append((addr, addr + size, name.decode()))
    spans.sort()
    for (_a, a_end, a), (b_lo, _b, b) in zip(spans, spans[1:]):
        if b_lo < a_end:
            errs.append(f"map: sections {a} and {b} overlap")
    edges = [
        (b"_load_start", "==", MAP["load"]),
        (b"_load_end", "<=", MAP["rom"]),
        (b"_noload_start", "==", MAP["noload"]),
        (b"_noload_end", "<=", NOLOAD_LIMIT if prod else MAP["slots"]),
    ]
    for sym, op, v in edges:
        got = syms.get(sym)
        if got is None or not (got == v if op == "==" else got <= v):
            errs.append(f"map: {sym.decode()} is {got if got is None else hex(got)}, want {op} {v:#x}")
    return errs


KCOLD_BASE = 0x48240000  # palloc::KCOLD on the cached alias (#793)
KCOLD_LEN = 0x40000


def check_kcold_bytes(d: bytes, allowed: bool = False) -> list[str]:
    """#793: cold kernel code lives in PSRAM (KCOLD) and reaches the badge only from the booted slot's flash, as a blob
    build.sh dumps out of the link and the kernel verifies, copies and locks. An image with a non-empty `.text.kcold` that is
    not so built would carry code at a PSRAM address the loader never writes, so it is refused: a load-ram image (no slot) keeps
    its cold code resident. `allowed` is the slot-boot profiles' flag (--kcold), which also bounds the section."""
    secs, syms = elf_sections_and_symbols(d)
    errs = []
    for n, _t, _f, a, sz in secs:
        if n != b".text.kcold" or not sz:
            continue
        if not allowed:
            errs.append(f"kcold: .text.kcold is not empty ({sz} bytes at {a:#x}) in an image that cannot boot from a slot blob")
        elif a < KCOLD_BASE or a + sz > KCOLD_BASE + KCOLD_LEN:
            errs.append(f".text.kcold {a:#x}..{a + sz:#x} is outside KCOLD {KCOLD_BASE:#x}..{KCOLD_BASE + KCOLD_LEN:#x}")
    return errs


def _scan_module():
    import importlib.util
    import os

    spec = importlib.util.spec_from_file_location("kcold_scan", os.path.join(os.path.dirname(os.path.abspath(__file__)), "kcold_scan.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _kcold_data_allowed(d: bytes, raw) -> tuple:
    """(jump-table ranges, entry address -> symbol) from the symbol table. A jump table (`.LJTI*`) of a cold function holds
    absolute addresses of that function's own blocks; only the cold code's indexed jump reads it. `__kcold_entry_*` are the
    cold entries, each named by one `#[used]` pointer (kcold_fn!) that keeps the symbol alive."""
    syms = []  # (value, name, section index)
    for typ, off, size, link in ((r[1], r[4], r[5], r[6]) for r in raw):
        if typ != 2:
            continue
        stroff = raw[link][4]
        for i in range(size // 16):
            st_name, st_value, _sz, _info, _oth, shndx = struct.unpack_from("<IIIBBH", d, off + 16 * i)
            syms.append((st_value, d[stroff + st_name:d.index(b"\0", stroff + st_name)], shndx))
    tables, entries = [], {}
    for value, name, shndx in syms:
        if name.startswith(b"__kcold_entry_"):
            entries[value] = name.decode()
        elif name.startswith(b".LJTI"):
            later = [v for v, _n, x in syms if x == shndx and v > value]
            end = min(later) if later else raw[shndx][3] + raw[shndx][5]
            tables.append((value, end))
    return tables, entries


def check_kcold_data(d: bytes) -> list[str]:
    """#829: no resident data section holds a KCOLD address except what the design puts there: the cold functions' own jump
    tables, and one `#[used]` keep-alive pointer per cold entry. Anything else (a function pointer, a vtable, a fmt Debug
    impl pulled into KCOLD by a name glob) reaches cold code without the call table's NotReady check. Fail closed: a word
    that cannot be explained is a finding."""
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    raw = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]
    names = raw[shstrndx][4]
    scan_words = _scan_module().scan_words
    tables, entries = _kcold_data_allowed(d, raw)
    # Only the cold code actually linked can be named: a word past its end is a constant. An image without cold code (the
    # check, probe and load-ram profiles keep it resident) has nothing to reach, and its KCOLD-valued words are the region
    # constants of the memory map (palloc/pma tables, stride 20), not pointers.
    hi = None
    for sh_name, typ, _f, addr, _o, size, *_ in raw:
        if d[names + sh_name:d.index(b"\0", names + sh_name)] == b".text.kcold" and size:
            hi = addr + size
    if hi is None:
        return []
    kept, errs = set(), []
    for sh_name, typ, flags, addr, off, size, *_ in raw:
        name = d[names + sh_name:d.index(b"\0", names + sh_name)]
        # PROGBITS, ALLOC, not EXECINSTR; the cold section and anything linked inside KCOLD is the cold side itself
        if typ != 1 or not flags & SHF_ALLOC or flags & 4 or not size or KCOLD_BASE <= addr < KCOLD_BASE + KCOLD_LEN:
            continue
        for at, v in scan_words(d[off:off + size], addr, KCOLD_BASE, hi):
            if any(lo <= at < hi for lo, hi in tables):
                continue
            if v in entries and v not in kept:
                kept.add(v)  # the keep-alive pointer; a second word naming the same entry is a real reference
                continue
            what = f"the entry {entries[v]}" if v in entries else "cold code"
            errs.append(f"kcold: {name.decode()} at {at:#x} holds {v:#x}, an address in {what}: resident data must not name KCOLD (use the call table)")
    return errs


def check_kcold_calls(d: bytes) -> list[str]:
    """#793: no instruction outside `.text.kcold` calls an address in KCOLD directly (tools/kcold_scan.py). The only road in is
    the call table, whose NotReady check is what makes a call before the install (or in a load-ram boot) safe."""
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    raw = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]
    names = raw[shstrndx][4]
    scan, errs = _scan_module().scan, []
    funcs = _cold_functions(d, raw)
    named = funcs - {KCOLD_BASE}
    for sh_name, typ, flags, addr, off, size, *_ in raw:
        name = d[names + sh_name:d.index(b"\0", names + sh_name)]
        if name == b".text.kcold" and size and not funcs:
            # fail closed (review-852 M1): without the cold functions' starts the address-build check finds nothing
            errs.append("kcold: .text.kcold holds code but the symbol table names no function in it: the cold-address "
                        "check cannot run (a stripped ELF, or a symbol-table parse that broke)")
        if typ != 1 or not flags & 4 or not size or name == b".text.kcold":  # PROGBITS, EXECINSTR, not the cold section itself
            continue
        for pc, what in scan(d[off:off + size], addr, KCOLD_BASE, KCOLD_BASE + KCOLD_LEN, named):
            errs.append(f"kcold: {name.decode()} at {pc:#x}: {what}: a direct call into cold code (use the call table)")
    return errs


def _cold_functions(d: bytes, raw) -> frozenset:
    """#852: the start of every function symbol (STT_FUNC) inside KCOLD. The caller leaves out KCOLD's base: the install
    builds the region's base as data (the copy, the lock), and the first function there is a `.kcold.entry`, named only
    by its keep-alive pointer. A name glob that pulls a shared generic (a `core::fmt` impl instantiated in a cold crate) into KCOLD leaves
    resident formatting code building its address: refused (the fault would come at the first log line before the
    install, or in any boot that refused it)."""
    out = set()
    for typ, off, size, link in ((r[1], r[4], r[5], r[6]) for r in raw):
        if typ != 2:
            continue
        for i in range(size // 16):
            _n, value, _sz, info, _oth, _x = struct.unpack_from("<IIIBBH", d, off + 16 * i)
            if info & 0xF == 2 and KCOLD_BASE <= value < KCOLD_BASE + KCOLD_LEN:
                out.add(value & ~1)
    return frozenset(out)


def check_prod_bytes(d: bytes) -> list[str]:
    """#662b: a prod image links nothing loaded into the L2MEM app slots, and no U data page. Its bss and stacks may
    run into them (#852: check_map_bytes bounds them at the L2 cache carve)."""
    secs, syms = elf_sections_and_symbols(d)
    lo, hi = region_bounds()["slots"]
    errs = [f"prod: section {n.decode()} {a:#x}..{a + sz:#x} is in the L2MEM app slots {lo:#x}..{hi:#x}"
            for n, t, f, a, sz in secs
            if f & SHF_ALLOC and sz and a < hi and a + sz > lo and not (t == SHT_NOBITS and n in KERNEL_NOBITS)]
    u, e = syms.get(b"_udata"), syms.get(b"_eudata")
    if u is None or u != e:
        errs.append("prod: the U data page (_udata.._eudata) is missing or not empty")
    return errs


def check_check_bytes(d: bytes) -> list[str]:
    """#662b: a check image keeps its 4 KB U data page; an empty one means the link lost __lichen_check."""
    _secs, syms = elf_sections_and_symbols(d)
    u, e = syms.get(b"_udata"), syms.get(b"_eudata")
    if u is None or e is None or e - u != 4096:
        return ["check: the U data page (_udata.._eudata) is not 4096 bytes (link without __lichen_check?)"]
    return []


def bin_load_bytes(d: bytes) -> int:
    """The bytes the ROM copies in: the sum of the image's segment sizes."""
    if len(d) < 24 or d[0] != 0xE9:
        raise ValueError("not an esptool image")
    total, off = 0, 24
    for _ in range(d[1]):
        if off + 8 > len(d):
            raise ValueError("truncated image")
        _addr, size = struct.unpack_from("<II", d, off)
        total += size
        off += 8 + size
    return total


def bin_end_bytes(d: bytes) -> int:
    """The highest end of the image's segments."""
    if len(d) < 24 or d[0] != 0xE9:
        raise ValueError("not an esptool image")
    end, off = 0, 24
    for _ in range(d[1]):
        if off + 8 > len(d):
            raise ValueError("truncated image")
        addr, size = struct.unpack_from("<II", d, off)
        end = max(end, addr + size)
        off += 8 + size
    return end


# #852: headroom below these warns (a line, not a finding), so a lane sees the window closing before a link fails. A
# flash-only image is bound by LOAD_LIMIT and can move code to KCOLD; a load-ram one is bound by the RAM download.
WARN_FLASH = 16 * 1024
WARN_RAM = 4 * 1024
# #976: KCOLD is 256 KiB for good, so a lane must see it fill up before a link fails: every feature with kernel code
# takes from it, a few KB each.
WARN_KCOLD = 6 * 1024


def headroom(end: int, ram_run: bool, flash_only: bool) -> tuple:
    """(bytes left, the bound, its name, warn threshold) for an image ending at `end` in its class."""
    if flash_only:
        return LOAD_LIMIT - end, LOAD_LIMIT, "the flash-boot limit", WARN_FLASH
    if ram_run:
        return LOAD_RAM_INTACT_END - end, LOAD_RAM_INTACT_END, "the RAM-download intact limit", WARN_RAM
    return LOAD_RAM_END - end, LOAD_RAM_END, "the load-ram limit", WARN_RAM


def kcold_headroom(d: bytes) -> int | None:
    """Bytes left in KCOLD after the image's cold code; None for an image without any (#976)."""
    secs, _syms = elf_sections_and_symbols(d)
    ends = [a + sz for n, _t, _f, a, sz in secs if n == b".text.kcold" and sz]
    return KCOLD_BASE + KCOLD_LEN - max(ends) if ends else None


def check_flash_only_kcold(end: int, flash_only: bool, kcold: bool) -> list[str]:
    """#852: an image that outgrew the RAM download is slot-booted, so it has a slot blob to put cold code in: it must
    be a kcold profile, or its next resident addition breaks the window it alone is bound by."""
    if flash_only and not kcold and end > LOAD_RAM_INTACT_END:
        return [f"a flash-only image ending at {end:#x}, past the RAM-download bound {LOAD_RAM_INTACT_END:#x}, is not a "
                "kcold profile: build it with `kcold` (build.sh `kernel ... kcold`) and give it --kcold (#852)"]
    return []


def check_bin_bytes(d: bytes, ram_run: bool = False, flash_only: bool = False) -> list[str]:
    if len(d) < 24 or d[0] != 0xE9:
        raise ValueError("not an esptool image")
    nseg = d[1]
    entry, = struct.unpack_from("<I", d, 4)
    errs = []
    off = 24
    spans = []
    for i in range(nseg):
        if off + 8 > len(d):
            raise ValueError("truncated image")
        addr, size = struct.unpack_from("<II", d, off)
        spans.append((addr, addr + size))
        if not (LOAD_BASE <= addr and addr + size <= LOAD_LIMIT):
            errs.append(f"bin segment {i} {addr:#x}..{addr + size:#x} outside {LOAD_BASE:#x}..{LOAD_LIMIT:#x}")
        elif addr + size > LOAD_RAM_END and not flash_only:
            errs.append(f"bin segment {i} {addr:#x}..{addr + size:#x} ends past the load-ram limit {LOAD_RAM_END:#x} (#777)")
        elif ram_run and addr + size > LOAD_RAM_INTACT_END:
            errs.append(
                f"bin segment {i} {addr:#x}..{addr + size:#x} ends past {LOAD_RAM_INTACT_END:#x}, the highest end a RAM "
                "download leaves intact (the ROM zeroes 16 bytes there): the loaded tail is corrupted (#792)"
            )
        off += 8 + size
    if nseg == 0:
        errs.append("bin has no segments")
    if not any(lo <= entry < hi for lo, hi in spans):
        errs.append(f"bin entry {entry:#x} is not inside a loaded segment")
    return errs


def main(argv: list[str]) -> int:
    if len(argv) == 3 and argv[1] == "--ram-text":
        try:
            errs = check_ram_text_bytes(open(argv[2], "rb").read())
        except (OSError, ValueError, struct.error) as e:
            print(f"check_image: {e}", file=sys.stderr)
            return 2
        for e in errs:
            print(f"check_image: {e}")
        if not errs:
            print("check_image: .text.ram is in L2MEM")
        return 1 if errs else 0
    if len(argv) > 2 and argv[1] == "--core-apps-only":
        bad = 0
        for path in argv[2:]:
            try:
                errs = check_core_apps_bytes(open(path, "rb").read())
            except OSError as e:
                print(f"check_image: {e}", file=sys.stderr)
                return 2
            for e in errs:
                print(f"check_image: {path}: {e}")
            bad += bool(errs)
        if not bad:
            print(f"check_image: no non-core app embedded in {len(argv) - 2} prod image(s)")
        return 1 if bad else 0
    kcold = "--kcold" in argv
    argv = [a for a in argv if a != "--kcold"]
    flags = set()
    while len(argv) > 1 and argv[1] in ("--prod", "--ram-run", "--flash-only"):
        flags.add(argv[1])
        argv = argv[:1] + argv[2:]
    prod, ram_run, flash_only = "--prod" in flags, "--ram-run" in flags, "--flash-only" in flags
    if ram_run and flash_only:
        print("check_image: --ram-run and --flash-only exclude each other", file=sys.stderr)
        return 2
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        with open(argv[2], "rb") as f:
            b = f.read()
        with open(argv[1], "rb") as f:
            e = f.read()
            errs = check_elf_bytes(e, kcold) + check_map_bytes(e, kcold, prod) + check_bin_bytes(b, ram_run, flash_only) + check_kcold_bytes(e, kcold) + check_kcold_calls(e) + check_kcold_data(e)
            errs += check_prod_bytes(e) if prod else check_check_bytes(e)
            load = bin_load_bytes(b)
            end = bin_end_bytes(b)
            left, bound, name, warn = headroom(end, ram_run, flash_only)
            cold_left = kcold_headroom(e) if kcold else None
            errs += check_flash_only_kcold(end, flash_only, kcold)
    except (OSError, ValueError, struct.error) as e:
        print(f"check_image: {e}", file=sys.stderr)
        return 2
    for e in errs:
        print(f"check_image: {e}")
    if not errs:
        print(f"check_image: RAM-only, inside the limits and the memory map, loads {load} bytes")
    print(f"check_image: LOAD headroom {left} B to {name} {bound:#x}")
    if left < warn:
        print(f"check_image: WARNING: LOAD headroom {left} B is under {warn} B: move cold code to KCOLD (a module named "
              "`cold`, docs/v3-memory-map.md) before the next resident addition (#852)")
    if cold_left is not None:
        print(f"check_image: KCOLD headroom {cold_left} B of {KCOLD_LEN}")
        if cold_left < WARN_KCOLD:
            print(f"check_image: WARNING: KCOLD headroom {cold_left} B is under {WARN_KCOLD} B: the region does not grow, "
                  "make room (#976) before the next cold addition")
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
