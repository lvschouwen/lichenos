#!/usr/bin/env python3
"""Image size and growth of a v3 kernel ELF (#808): `lichen-bench image-size <elf>` and `image-diff <old> <new>`.

    image_size.py size <elf> [--top N] [--json]
    image_size.py diff <old.elf> <new.elf> [--top N] [--json]

Reads the section headers and symbol table; every address bound comes from check_image.py (MAP, LOAD_LIMIT,
NOLOAD_LIMIT, LOAD_RAM_INTACT_END, KCOLD_BASE/KCOLD_LEN: one set of constants, which test_check_image.py pins to the
link script and mem.rs). Reported: SRAM LOAD (what the ROM writes) and its headroom against the flash-boot limit and
the ROM-download "intact" limit (`--ram-run`), NOLOAD (bss and stacks), the fixed L2MEM app slots, KCOLD, and every other
allocated byte (PSRAM). `unattributed` is a section's size not covered by any sized symbol (padding, merged
constants). Stack depth per image is tools/stack_depth.py's. Exit 0, or 2 on unreadable input.
"""
import json
import os
import re
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_image as ci  # noqa: E402

STT_FUNC, STT_OBJECT = 2, 1


def read_elf(d: bytes) -> dict:
    """{sections: [(name, type, flags, addr, size)], symbols: [(name, addr, size, kind, shndx)]}."""
    if d[:4] != b"\x7fELF" or d[4] != 1 or d[5] != 1:
        raise ValueError("not a little-endian ELF32")
    shoff, = struct.unpack_from("<I", d, 0x20)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", d, 0x2E)
    raw = [struct.unpack_from("<10I", d, shoff + i * shentsize) for i in range(shnum)]

    def cstr(base, off):
        return d[base + off:d.index(b"\0", base + off)].decode("utf-8", "replace")

    secs = [(cstr(raw[shstrndx][4], r[0]) if shstrndx else "", r[1], r[2], r[3], r[5]) for r in raw]
    syms = []
    for _n, typ, _f, _a, off, size, link, *_ in raw:
        if typ == 2:
            stroff = raw[link][4]
            for i in range(size // 16):
                st_name, st_value, st_size, st_info, _o, st_shndx = struct.unpack_from("<IIIBBH", d, off + 16 * i)
                if st_info & 0xF in (STT_FUNC, STT_OBJECT) and st_size:
                    syms.append((demangle(cstr(stroff, st_name)), st_value, st_size, st_info & 0xF, st_shndx))
    return {"sections": secs, "symbols": syms}


def demangle(n: str) -> str:
    """Legacy `_ZN4core3fmt5write17h..E` -> core::fmt::write; v0 `_R...` -> its path segments (approximate); others unchanged."""
    if n.startswith("_R"):  # v0: keep the <len><ident> path segments, drop the crate disambiguator and generics
        out, i = [], 2
        while i < len(n):
            if n.startswith("Cs", i) and "_" in n[i:]:  # crate disambiguator: base-62 text up to "_"
                i = n.index("_", i) + 1
                continue
            m = re.match(r"\d+", n[i:])
            if m and int(m.group()) > 0 and i + len(m.group()) + int(m.group()) <= len(n):
                ln = int(m.group())
                out.append(n[i + len(m.group()):i + len(m.group()) + ln])
                i += len(m.group()) + ln
            else:
                i += 1
        return "::".join(out) or n
    if not (n.startswith("_ZN") and n.endswith("E")):
        return n
    parts, i = [], 3
    while i < len(n) - 1:
        m = re.match(r"\d+", n[i:])
        if not m:
            return n
        ln = int(m.group())
        i += len(m.group())
        parts.append(n[i:i + ln])
        i += ln
    if parts and re.fullmatch(r"h[0-9a-f]{16}", parts[-1]):
        parts.pop()
    return "::".join(p.replace("$LT$", "<").replace("$GT$", ">").replace("$u20$", " ").replace("..", "::") for p in parts)


def region_of(addr: int, nobits: bool, name: str) -> str:
    if name == ".text.kcold" or ci.KCOLD_BASE <= addr < ci.KCOLD_BASE + ci.KCOLD_LEN:
        return "kcold"
    if name == ".udata":
        return "slots"
    if 0x48000000 <= addr < 0x4C000000:
        return "psram"
    if ci.MAP["load"] <= addr < ci.MAP["rom"]:
        return "load"
    # #852: a prod kernel's bss and stacks may run past the unused app slots, up to the L2 cache carve
    if ci.MAP["noload"] <= addr < ci.NOLOAD_LIMIT:
        return "noload"
    return "other"


def summarise(elf: dict) -> dict:
    regions = {k: 0 for k in ("load", "noload", "slots", "kcold", "psram", "other")}
    secs = []
    for name, typ, flags, addr, size in elf["sections"]:
        if not flags & ci.SHF_ALLOC or size == 0:
            continue
        r = region_of(addr, typ == ci.SHT_NOBITS, name)
        regions[r] += size
        secs.append({"name": name, "addr": addr, "size": size, "region": r})
    # unattributed bytes per section: size minus the sized symbols inside it
    for s in secs:
        inside = sum(sz for _n, a, sz, _k, _x in elf["symbols"] if s["addr"] <= a < s["addr"] + s["size"])
        s["unattributed"] = max(0, s["size"] - inside)
    load_end = max([s["addr"] + s["size"] for s in secs if s["region"] == "load"], default=ci.MAP["load"])
    # only a check image (a non-empty U data page) has app slots that end NOLOAD (#852)
    check = any(s["name"] == ".udata" for s in secs)
    noload_end = ci.MAP["slots"] if check else ci.NOLOAD_LIMIT
    limits = {
        "load_total": ci.LOAD_LIMIT - ci.MAP["load"],
        "load_end": load_end,
        "headroom_flash_boot": ci.LOAD_LIMIT - load_end,
        "headroom_rom_download_intact": ci.LOAD_RAM_INTACT_END - load_end,
        "noload_headroom": (noload_end - ci.MAP["noload"]) - regions["noload"],
        "noload_end_name": "the app slots" if check else "the L2 cache carve",
        "kcold_headroom": ci.KCOLD_LEN - regions["kcold"],
    }
    return {"regions": regions, "limits": limits, "sections": secs,
            "symbols": {f"{n}@{a:#x}": sz for n, a, sz, _k, _x in elf["symbols"]}}


def top(d: dict, n: int):
    return sorted(d["symbols"].items(), key=lambda kv: -kv[1])[:n]


def show_size(path, n, as_json):
    s = summarise(read_elf(open(path, "rb").read()))
    if as_json:
        print(json.dumps({"file": path, "regions": s["regions"], "limits": s["limits"], "top": top(s, n)}))
        return
    print(f"image-size {os.path.basename(path)}")
    for k, v in s["regions"].items():
        print(f"  {k:7} {v:9,d} B")
    li = s["limits"]
    print(f"  LOAD ends {li['load_end']:#x}: headroom {li['headroom_flash_boot']:,d} B to the flash-boot limit {ci.LOAD_LIMIT:#x},"
          f" {li['headroom_rom_download_intact']:,d} B to the ROM-download intact limit {ci.LOAD_RAM_INTACT_END:#x}"
          f" (negative = a --ram-run load is refused)")
    print(f"  NOLOAD headroom {li['noload_headroom']:,d} B before {li['noload_end_name']}; KCOLD headroom {li['kcold_headroom']:,d} B")
    print("  sections (largest first):")
    for sec in sorted(s["sections"], key=lambda x: -x["size"])[:n]:
        print(f"    {sec['name']:24} {sec['region']:7} {sec['size']:9,d} B  unattributed {sec['unattributed']:,d}")
    print(f"  top {n} symbols:")
    for name, sz in top(s, n):
        print(f"    {sz:8,d}  {name.rsplit('@', 1)[0]}")


def show_diff(old, new, n, as_json):
    a, b = (summarise(read_elf(open(p, "rb").read())) for p in (old, new))
    reg = {k: b["regions"][k] - a["regions"][k] for k in a["regions"]}
    # symbols compared by name (the address moves): sum per name
    def by_name(s):
        out = {}
        for k, sz in s["symbols"].items():
            nm = k.rsplit("@", 1)[0]
            out[nm] = out.get(nm, 0) + sz
        return out
    na, nb = by_name(a), by_name(b)
    delta = {k: nb.get(k, 0) - na.get(k, 0) for k in set(na) | set(nb) if nb.get(k, 0) != na.get(k, 0)}
    grown = sorted(delta.items(), key=lambda kv: -kv[1])[:n]
    shrunk = sorted(delta.items(), key=lambda kv: kv[1])[:n]
    shrunk = [kv for kv in shrunk if kv[1] < 0]
    secd = {}
    for tag, s in (("old", a), ("new", b)):
        for sec in s["sections"]:
            secd.setdefault(sec["name"], {"old": 0, "new": 0})[tag] += sec["size"]
    sec_delta = {k: v["new"] - v["old"] for k, v in secd.items() if v["new"] != v["old"]}
    head = {k: b["limits"][k] - a["limits"][k] for k in ("headroom_flash_boot", "headroom_rom_download_intact")}
    if as_json:
        print(json.dumps({"old": old, "new": new, "regions": reg, "sections": sec_delta, "headroom_delta": head,
                          "grown": grown, "shrunk": shrunk}))
        return
    print(f"image-diff {os.path.basename(old)} -> {os.path.basename(new)}")
    for k, v in reg.items():
        if v:
            print(f"  {k:7} {v:+,d} B")
    print(f"  headroom to flash-boot limit {head['headroom_flash_boot']:+,d} B, to ROM-download intact limit {head['headroom_rom_download_intact']:+,d} B"
          f" (now {b['limits']['headroom_flash_boot']:,d} / {b['limits']['headroom_rom_download_intact']:,d})")
    for k, v in sorted(sec_delta.items(), key=lambda kv: -abs(kv[1]))[:n]:
        print(f"  section {k:24} {v:+,d} B")
    for title, rows in (("grown", grown), ("shrunk", shrunk)):
        print(f"  {title} (symbols by name, summed):")
        for k, v in rows:
            if v:
                print(f"    {v:+8,d}  {k}")
    print(f"  symbols new {sum(1 for k in delta if k not in na)}, gone {sum(1 for k in delta if k not in nb)}")


def main(argv):
    top_n, as_json, args = 15, False, []
    it = iter(argv[1:])
    for x in it:
        if x == "--top":
            top_n = int(next(it, "15"))
        elif x == "--json":
            as_json = True
        else:
            args.append(x)
    try:
        if len(args) == 2 and args[0] == "size":
            show_size(args[1], top_n, as_json)
        elif len(args) == 3 and args[0] == "diff":
            show_diff(args[1], args[2], top_n, as_json)
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (OSError, ValueError, struct.error) as e:
        print(f"image_size: {e}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
