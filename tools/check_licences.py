#!/usr/bin/env python3
"""Licence check for v3 (#611): every package in the Cargo workspace graph, dev-dependencies included, must be
under an allowed licence (ALLOWED below) by its SPDX `license` field. `A OR B` passes when either side does, `A AND B` when both do,
`X WITH Y` is judged by X. A package without a license field fails. A miss is an owner decision, never an exception
added here.

    check_licences.py            reads `cargo metadata --locked` of the workspace root
    check_licences.py --stdin    reads that JSON from stdin (tests)
    ... --blobs MANIFEST [--map LINKMAP [--build NAME]]
                                 also the binary objects (the C6 radio libraries, #735): every ar archive or ELF object
                                 in a package of the graph must be in MANIFEST with its SHA-256, and every non-Rust
                                 archive the link map shows objects from must be a shipped entry (fail closed). A test build
                                 that is never shipped (--build) links those and the entries with test_build = NAME
Exit 0 = clean, 1 = findings, 2 = metadata, manifest or map unreadable.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib

# Unicode-3.0 added by the owner decision of 2026-12-07 (#630): unicode-ident, reached through every proc-macro stack
# (syn), carries it. Permissive; the licence text ships via gen_notices.py when a crate with it is in an image.
# ISC added by the owner decision of 2026-12-08 (#735 option A, #761): esp-radio needs esp-sync, which pulls riscv and
# riscv-pac (the rust-embedded RISC-V crates, ISC). Permissive (MIT-equivalent, OSI and FSF approved). This covers
# crates only: Espressif's binary blobs are judged separately under the existing policy.
# 0BSD added by the owner decision of 2026-12-11 (Lucas, #735): esp-radio's wifi feature pulls xarxa-driver, and
# smoltcp (the no_std IP stack #770 needs) is 0BSD too. Public-domain equivalent; a general allowance, not a crate
# exception.
ALLOWED = {"MIT", "Apache-2.0", "Unicode-3.0", "ISC", "0BSD"}
ALLOWED_TEXT = "MIT, Apache-2.0, Unicode-3.0, ISC or 0BSD"
# Owner decision of 2026-12-10 (#832, #840): BSD-3-Clause for the one crate `littlefs` (the pure-Rust littlefs v2 engine,
# vendored under third_party/littlefs), judged by name and version, never as a licence allowed for other crates. The
# BSD-3-Clause notice ships via gen_notices.py; any other BSD-3-Clause crate, or another version of this one, is a finding.
CRATE_EXCEPTIONS = {("littlefs", "0.1.0"): "BSD-3-Clause"}
TOKEN = re.compile(r"\(|\)|[^\s()]+")


def allowed(expr: str) -> bool:
    toks = TOKEN.findall(expr.replace("/", " OR "))
    pos = 0

    def peek():
        return toks[pos] if pos < len(toks) else None

    def take():
        nonlocal pos
        pos += 1
        return toks[pos - 1]

    def atom() -> bool:
        t = take()
        if t == "(":
            v = parse_or()
            if peek() != ")":
                raise ValueError(f"unbalanced parentheses in {expr!r}")
            take()
            return v
        v = t in ALLOWED
        if peek() == "WITH":
            take()
            take()
        return v

    def parse_and() -> bool:
        v = atom()
        while peek() == "AND":
            take()
            v = atom() and v
        return v

    def parse_or() -> bool:
        v = parse_and()
        while peek() == "OR":
            take()
            v = parse_and() or v
        return v

    if not toks:
        return False
    v = parse_or()
    if pos != len(toks):
        raise ValueError(f"cannot parse licence expression {expr!r}")
    return v


def findings(meta: dict) -> list:
    out = []
    for p in meta["packages"]:
        lic = p.get("license")
        if not lic:
            out.append(f"{p['name']} {p['version']}: no license field")
            continue
        if CRATE_EXCEPTIONS.get((p["name"], p["version"])) == lic:
            continue
        try:
            ok = allowed(lic)
        except (ValueError, IndexError):
            ok = False
        if not ok:
            out.append(f"{p['name']} {p['version']}: {lic}")
    return out


# Binary objects (owner decision 2026-12-11, #735): an archive or an ELF object, by its magic, whatever its name (a
# `.a` that is a linker script, as esp-rom-sys ships, is not one).
BINARY_MAGIC = (b"!<arch>\n", b"\x7fELF")
MAP_ARCHIVE = re.compile(r"(\S+\.a)\(")


def sha256(path: str) -> str:
    with open(path, "rb") as fh:
        return hashlib.sha256(fh.read()).hexdigest()


def binaries(meta: dict) -> dict:
    """{(crate, version, path inside the package): sha256} of every binary object in the graph's packages."""
    out = {}
    for p in meta["packages"]:
        root = os.path.dirname(p["manifest_path"])
        for d, dirs, files in os.walk(root):
            dirs[:] = [x for x in dirs if x not in ("target", ".git")]
            for f in files:
                path = os.path.join(d, f)
                try:
                    with open(path, "rb") as fh:
                        head = fh.read(8)
                except OSError:
                    continue
                if head.startswith(BINARY_MAGIC):
                    out[(p["name"], p["version"], os.path.relpath(path, root))] = sha256(path)
    return out


def blob_findings(found: dict, manifest: list, linked: dict = None, build: str = None) -> list:
    """`found` from binaries(); `manifest` the [[blob]] entries; `linked` {archive path: sha256} from the link map of the
    shipped image, or of the test build `build`."""
    out = []
    listed = {(b["crate"], b["version"], b["path"]): b for b in manifest}
    for key, digest in sorted(found.items()):
        b = listed.get(key)
        if b is None:
            out.append(f"{key[0]} {key[1]} {key[2]}: binary not in the manifest")
        elif b["sha256"] != digest:
            out.append(f"{key[0]} {key[1]} {key[2]}: sha256 {digest} differs from the manifest")
    for key, b in sorted(listed.items()):
        if key not in found:
            out.append(f"{key[0]} {key[1]} {key[2]}: in the manifest but not in the graph")
        if (b.get("shipped") or b.get("test_build")) and not (b.get("licence") and b.get("upstream")):
            out.append(f"{key[2]}: shipped without a licence and an upstream record")
    if linked is not None:
        shipped = {b["sha256"]: b for b in manifest
                   if b.get("shipped") or (build is not None and b.get("test_build") == build)}
        seen = set()
        for path, digest in sorted(linked.items()):
            b = shipped.get(digest)
            if b is None:
                out.append(f"linked {os.path.basename(path)} ({digest}): not a shipped manifest entry")
            else:
                seen.add(digest)
        for digest, b in sorted(shipped.items()):
            if digest not in seen:
                out.append(f"{b['path']}: recorded as shipped but not linked")
    return out


def linked_archives(map_text: str) -> dict:
    """{path: sha256} of the non-Rust archives a link map shows objects from (rlibs are crates, judged above)."""
    paths = {m.group(1) for m in MAP_ARCHIVE.finditer(map_text) if not m.group(1).endswith(".rlib")}
    return {p: sha256(p) for p in sorted(paths)}


def main(argv: list) -> int:
    args = argv[1:]
    opts = {}
    for flag in ("--blobs", "--map", "--build"):
        if flag in args:
            i = args.index(flag)
            if i + 1 >= len(args):
                print(f"check_licences: {flag} needs a value", file=sys.stderr)
                return 2
            opts[flag] = args[i + 1]
            del args[i:i + 2]
    try:
        if args == ["--stdin"]:
            meta = json.load(sys.stdin)
        else:
            raw = subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1"], check=True,
                                 capture_output=True, text=True).stdout
            meta = json.loads(raw)
    except (OSError, subprocess.CalledProcessError, json.JSONDecodeError) as e:
        print(f"check_licences: {e}", file=sys.stderr)
        return 2
    bad = findings(meta)
    for b in bad:
        print(f"check_licences: not {ALLOWED_TEXT}: {b}")
    if not bad:
        print(f"check_licences: {len(meta['packages'])} packages, all {ALLOWED_TEXT}")
    if "--blobs" in opts:
        try:
            with open(opts["--blobs"], "rb") as fh:
                manifest = tomllib.load(fh).get("blob", [])
            linked = None
            if "--map" in opts:
                with open(opts["--map"], encoding="utf-8", errors="replace") as fh:
                    linked = linked_archives(fh.read())
        except (OSError, tomllib.TOMLDecodeError) as e:
            print(f"check_licences: {e}", file=sys.stderr)
            return 2
        blob_bad = blob_findings(binaries(meta), manifest, linked, opts.get("--build"))
        for b in blob_bad:
            print(f"check_licences: binary: {b}")
        if not blob_bad:
            n = sum(1 for b in manifest if b.get("shipped"))
            print(f"check_licences: {len(manifest)} binaries as recorded, {n} shipped"
                  + ("" if linked is None else f", the link took exactly those ({len(linked)})"))
        bad = bad + blob_bad
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
