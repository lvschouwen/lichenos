#!/usr/bin/env python3
"""Decode a crash in a console log with the exact ELF of its build (#808): `lichen-bench decode-crash <log>`.

    decode_crash.py <log> [--elf FILE] [--build-id ID] [--archive DIR] [--json]

The build id comes from the boot banner (`lichen-v3 <build id> platform ...`, last banner in the log) or --build-id.
The ELF must carry that id string (kernel/build.rs bakes LICHEN_BUILD_ID into every image): candidates are the build
archive `$LICHEN_ELF_ARCHIVE/<id>/*.elf` (default ~/.local/state/lichen-elfs, written by build.sh) and the repository's
target/lichen/*/*.elf. An ELF of another build is never used: no match = exit 1. With several candidates the banner's
profile word picks `kernel.elf` (prod) or `kernel-<profile>.elf`; otherwise the run refuses and lists them (use --elf,
which is still checked for the id). Every `mepc|ra|pc|epc=0x..` on a crash line is resolved with addr2line (function,
file:line). A `-dirty` id names the last dirty build of that commit: said in the report, the match proves only the id.
Exit 0 decoded (or no crash in the log), 1 refused, 2 unreadable input.
"""
import glob
import json
import os
import re
import shutil
import subprocess
import sys

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BANNER = re.compile(r"lichen-v3 (\S+) platform (\S+) abi (\S+)(?: (\S+))?")
CRASH = ("KERNEL FAULT", "NESTED FAULT", "KERNEL PANIC", "overflow thread=", "Guru Meditation", "panicked at")
ADDR = re.compile(r"\b(mepc|ra|pc|epc)=(0x[0-9a-fA-F]+)")
EXC = re.compile(r"mcause=(0x[0-9a-fA-F]+) \(([^)]*)\)")


def last_banner(text: str):
    m = None
    for m in BANNER.finditer(text):
        pass
    return m


def carries(elf: str, build_id: str) -> bool:
    needle = build_id.encode()
    with open(elf, "rb") as f:
        return needle in f.read()


def candidates(build_id: str, archive: str, repo: str = REPO) -> list:
    found = sorted(glob.glob(os.path.join(archive, build_id, "*.elf")))
    found += sorted(glob.glob(os.path.join(repo, "target", "lichen", "*", "kernel*.elf")))
    return [p for p in found if not p.endswith(".flash.elf") and carries(p, build_id)]


def pick(cands: list, profile: str | None):
    """The one ELF for the banner's profile word, or None (ambiguous)."""
    if len(cands) == 1:
        return cands[0]
    names = ["kernel.elf"] if profile in (None, "prod") else [f"kernel-{profile}.elf"]
    hit = [c for c in cands if os.path.basename(c) in names]
    return hit[0] if hit else None  # the archive is listed before target/, so it wins a tie


def crash_lines(text: str) -> list:
    return [ln.strip() for ln in text.splitlines() if any(k in ln for k in CRASH)]


def symbolise(elf: str, addrs: list) -> dict:
    tool = shutil.which("riscv32-esp-elf-addr2line") or shutil.which("llvm-addr2line") or shutil.which("addr2line")
    if not tool or not addrs:
        return {}
    # one call per address: -f -i prints function/location pairs, several when inlined, with no delimiter between addresses
    res = {}
    for a in addrs:
        o = subprocess.run([tool, "-f", "-C", "-i", "-e", elf, a], capture_output=True, text=True, check=False).stdout.split("\n")
        pairs = [(o[i], o[i + 1]) for i in range(0, len(o) - 1, 2) if o[i]]
        res[a] = [f"{f} at {loc}" for f, loc in pairs]
    return res


def decode(text: str, build_id: str | None, profile: str | None, elf: str | None, archive: str, repo: str = REPO):
    lines = crash_lines(text)
    if not lines:
        return 0, {"crash": False}
    if build_id is None:
        b = last_banner(text)
        if not b:
            return 1, {"error": "no boot banner (lichen-v3 <build id> ...) in the log and no --build-id: the ELF cannot be named"}
        build_id, profile = b.group(1), b.group(4)
    if elf:
        if not carries(elf, build_id):
            return 1, {"error": f"{elf} does not carry build id {build_id}: refusing to decode with another build"}
    else:
        cands = candidates(build_id, archive, repo)
        if not cands:
            return 1, {"error": f"no ELF for build id {build_id} in {archive}/{build_id} or target/lichen: rebuild that commit (build.sh archives the ELF) or pass --elf"}
        elf = pick(cands, profile)
        if elf is None:
            return 1, {"error": f"{len(cands)} ELFs carry build id {build_id} and the profile {profile!r} picks none: pass --elf", "candidates": cands}
    addrs = []
    for ln in lines:
        addrs += [m.group(2) for m in ADDR.finditer(ln)]
    sym = symbolise(elf, sorted(set(addrs)))
    rep = {"crash": True, "build_id": build_id, "elf": elf, "dirty": build_id.endswith("-dirty"), "frames": []}
    for ln in lines:
        e = EXC.search(ln)
        frames = {m.group(1): {"addr": m.group(2), "at": sym.get(m.group(2), [])} for m in ADDR.finditer(ln)}
        rep["frames"].append({"line": ln[:200], "exception": e.group(2) if e else None, "addrs": frames})
    return 0, rep


def render(rep: dict) -> str:
    if not rep.get("crash"):
        return "decode-crash: no crash line in the log"
    out = [f"decode-crash: build {rep['build_id']} elf {rep['elf']}"]
    if rep["dirty"]:
        out.append("  note: dirty build id: the ELF is the last dirty build of that commit, the id alone cannot prove the content")
    for f in rep["frames"]:
        out.append(f"  {f['line']}")
        if f["exception"]:
            out.append(f"    exception: {f['exception']}")
        for k, v in f["addrs"].items():
            out.append(f"    {k} {v['addr']}: " + ("; ".join(v["at"]) if v["at"] else "no symbol"))
    return "\n".join(out)


def main(argv):
    args = argv[1:]
    opt = {"--elf": None, "--build-id": None, "--archive": os.environ.get("LICHEN_ELF_ARCHIVE") or os.path.expanduser("~/.local/state/lichen-elfs")}
    as_json, pos = False, []
    it = iter(args)
    for a in it:
        if a in opt:
            opt[a] = next(it, None)
        elif a == "--json":
            as_json = True
        else:
            pos.append(a)
    if len(pos) != 1:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        text = open(pos[0], errors="replace").read()
    except OSError as e:
        print(f"decode_crash: {e}", file=sys.stderr)
        return 2
    code, rep = decode(text, opt["--build-id"], None, opt["--elf"], opt["--archive"])
    if "error" in rep:
        print(f"decode-crash: {rep['error']}", file=sys.stderr)
        for c in rep.get("candidates", []):
            print(f"  candidate {c}", file=sys.stderr)
        return code
    print(json.dumps(rep) if as_json else render(rep))
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv))
