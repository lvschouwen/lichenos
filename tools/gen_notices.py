#!/usr/bin/env python3
"""Third-party notices for the shipped Lichen images (#687).

Builds THIRD_PARTY_NOTICES.txt from `cargo tree` / `cargo metadata` (offline, locked): for each shipped image, the
third-party crates that are actually linked (normal dependencies for the riscv32 target; no dev-dependencies, build
scripts or host tools), then each crate's own licence files from the cargo registry, with an SPDX fallback. Workspace
crates (no registry source) are our own code and are not listed, vendored crates under third_party/ are. The output is deterministic: sorted by name and
version, no paths, no dates.

    gen_notices.py            rewrite THIRD_PARTY_NOTICES.txt
    gen_notices.py --check    exit 1 when the committed file differs from what the lock files give (the gate)
Exit 0 = ok, 1 = stale, 2 = cargo or the registry unreadable.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib

TARGET = "riscv32imac-unknown-none-elf"
V3 = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(V3, "THIRD_PARTY_NOTICES.txt")

# One entry per shipped image: (name, workspace dir relative to v3/, cargo tree selection). The kernel carries the
# worker and rogue apps (their own crates, plus lichen-abi); heartbeat and attacker exist only for the QEMU harness.
IMAGES = [
    ("boot stage (boot-esp32p4)", "boot", ["-p", "boot-esp32p4"]),
    ("kernel (lichen-kernel, esp32p4)", ".", ["-p", "lichen-kernel", "--no-default-features", "--features", "esp32p4"]),
    ("app worker", ".", ["-p", "worker"]),
    ("app rogue", ".", ["-p", "rogue"]),
    # the fs service (hadris-fat; littlefs, vendored under third_party/, #840) ships in the prod system bundle
    ("system service fs-svc", ".", ["-p", "fs-svc"]),
    ("SDK example apps (lichen-examples)", "sdk/examples", ["-p", "lichen-examples"]),
    # the C6 images (#735): esp-radio's crates, ISC ones among them (#761), will ship in the kernel
    ("C6 boot stage (boot-esp32c6)", "boot", ["-p", "boot-esp32c6"]),
    ("C6 kernel (lichen-c6-kernel)", "c6", ["-p", "lichen-c6-kernel"]),
]

LICENCE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE)([-_.].*)?$", re.I)
TREE_LINE = re.compile(r"^(\S+) v(\S+)(?: \((.*)\))?$")
MIT_TEMPLATE = """MIT License

Copyright (c) {holder}

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
"""
# The ISC licence as SPDX gives it (#761): riscv and riscv-pac declare ISC and ship no licence file.
ISC_TEMPLATE = """ISC License

Copyright (c) {holder}

Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted,
provided that the above copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF
THIS SOFTWARE.
"""
# The 0BSD licence as SPDX gives it (owner decision 2026-12-11, #735): xarxa-driver declares 0BSD and ships no file.
ZERO_BSD_TEMPLATE = """Zero-Clause BSD

Copyright (c) {holder}

Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF
THIS SOFTWARE.
"""
# The BSD licence of hostap (wpa_supplicant), which ESP-IDF's wpa_supplicant component and so libwpa_supplicant.a carry.
HOSTAP_BSD = """wpa_supplicant and hostapd (hostap)

Copyright (c) 2002-2022, Jouni Malinen and contributors
All Rights Reserved.

This software may be distributed, used, and modified under the terms of BSD license:

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following
   disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following
   disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name(s) of the above-listed copyright holder(s) nor the names of its contributors may be used to endorse
   or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES,
INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
"""
# The radio libraries the C6 kernel links (owner decision 2026-12-11, #735; check_licences.py --blobs enforces the set).
BLOBS = os.path.join(V3, "c6", "radio-blobs.toml")


def run(args: list, cwd: str) -> str:
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, text=True).stdout


def parse_tree(out: str) -> set:
    """(name, version) of the registry crates in `cargo tree --prefix none` output."""
    found = set()
    for line in out.splitlines():
        m = TREE_LINE.match(line.replace(" (*)", "").strip())
        # a path in parentheses = a workspace crate, except vendored third-party code (third_party/, #840)
        if m and (not (m.group(3) or "").startswith("/") or "/third_party/" in m.group(3)):
            found.add((m.group(1), m.group(2)))
    return found


def linked(wsdir: str, sel: list) -> set:
    """(name, version) of the registry crates linked into one image."""
    # no-proc-macro: a proc-macro crate runs on the host and is not linked, nor are its own dependencies.
    out = run(["cargo", "tree", "--offline", "--locked", "-e", "normal,no-proc-macro", "--target", TARGET,
               "--prefix", "none", *sel], os.path.join(V3, wsdir))
    return parse_tree(out)


def packages(wsdir: str) -> dict:
    meta = json.loads(run(["cargo", "metadata", "--offline", "--locked", "--format-version", "1"],
                          os.path.join(V3, wsdir)))
    return {(p["name"], p["version"]): p for p in meta["packages"]}


def collect() -> list:
    """The model render() takes: [{name, version, license, authors, files: [(name, text)], images: [..]}], sorted."""
    pkgs, used = {}, {}
    for image, wsdir, sel in IMAGES:
        if wsdir not in pkgs:
            pkgs[wsdir] = packages(wsdir)
        for key in linked(wsdir, sel):
            used.setdefault((wsdir, key), []).append(image)
    crates = {}
    for (wsdir, key), images in used.items():
        p = pkgs[wsdir][key]
        c = crates.setdefault(key, {"name": key[0], "version": key[1], "license": p.get("license") or "",
                                    "authors": p.get("authors") or [], "files": read_licences(p), "images": []})
        c["images"] = sorted(set(c["images"]) | set(images))
    return [crates[k] for k in sorted(crates)]


def read_licences(pkg: dict) -> list:
    root = os.path.dirname(pkg["manifest_path"])
    files = []
    for f in sorted(os.listdir(root)):
        if LICENCE_FILE.match(f) and os.path.isfile(os.path.join(root, f)):
            with open(os.path.join(root, f), encoding="utf-8", errors="replace") as fh:
                files.append((f, fh.read().replace("\r\n", "\n").strip("\n")))
    return files


def apache_text(crates: list):
    for c in crates:
        for name, text in c["files"]:
            if "Apache License" in text and "Version 2.0" in text and "TERMS AND CONDITIONS" in text:
                return text
    return None


def fallback(c: dict, apache) -> list:
    """SPDX fallback for a crate that ships no licence file: MIT and ISC from their templates, Apache-2.0 from the
    canonical text another crate in the set ships (it is the same text everywhere). Anything else is an error: the
    gate's licence check admits no other licence a crate could need a text for."""
    lic = c["license"]
    out = []
    holder = ", ".join(re.sub(r"\s*<.*>", "", a) for a in c["authors"]) or f"the {c['name']} authors"
    if "MIT" in lic:
        out.append(("SPDX-MIT (generated)", MIT_TEMPLATE.format(holder=holder).strip("\n")))
    elif "0BSD" in lic:
        out.append(("SPDX-0BSD (generated)", ZERO_BSD_TEMPLATE.format(holder=holder).strip("\n")))
    elif re.search(r"\bISC\b", lic):
        out.append(("SPDX-ISC (generated)", ISC_TEMPLATE.format(holder=holder).strip("\n")))
    elif "Apache-2.0" in lic:
        if apache is None:
            raise ValueError(f"{c['name']}: Apache-2.0 without a licence file and no canonical text to copy")
        out.append(("SPDX-Apache-2.0 (generated)", apache))
    else:
        raise ValueError(f"{c['name']}: no licence file and no fallback for {lic!r}")
    return out


def shipped_blobs(path: str = BLOBS) -> list:
    """The manifest's shipped binaries, sorted by path."""
    with open(path, "rb") as fh:
        return sorted((b for b in tomllib.load(fh).get("blob", []) if b.get("shipped")), key=lambda b: b["path"])


def render_blobs(blobs: list, apache) -> list:
    """The C6 radio libraries' section: each shipped binary with its record, then the licence texts they need."""
    if not blobs:
        return []
    lines = ["", "=" * 78, "ESPRESSIF ESP32-C6 RADIO LIBRARIES (in: C6 kernel (lichen-c6-kernel))", "=" * 78, "",
             "Binary libraries, shipped under a specific owner-approved exception (2026-12-11, #735): trusted but",
             "unauditable vendor code, confined to the C6 radio behind Lichen's own interfaces. The set and every",
             "SHA-256 below are enforced by tools/check_licences.py (c6/radio-blobs.toml).", ""]
    for b in blobs:
        lines += [f"{os.path.basename(b['path'])}  ({b['licence']})",
                  f"    from: {b['crate']} {b['version']}, {b['path']}",
                  f"    upstream: {b['upstream']}",
                  f"    sha256: {b['sha256']}"]
    if any("Apache-2.0" in b["licence"] for b in blobs):
        lines += ["", "--- Apache-2.0", "", apache or "(the Apache License 2.0; text missing)"]
    if any("BSD-3-Clause" in b["licence"] for b in blobs):
        lines += ["", "--- BSD-3-Clause (libwpa_supplicant.a)", "", HOSTAP_BSD.strip("\n")]
    return lines


def render(crates: list, blobs: list = ()) -> str:
    apache = apache_text(crates)
    lines = ["THIRD-PARTY NOTICES for the Lichen OS v3 images",
             "",
             "Generated by tools/gen_notices.py from the Cargo.lock files; do not edit. The images contain the",
             "crates below (normal dependencies for the riscv32 target, per image), each under the licence shown.",
             "The licence texts are the crates' own files from the cargo registry; identical texts are given once.",
             "", "=" * 78, "SUMMARY", "=" * 78, ""]
    for c in crates:
        lines.append(f"{c['name']} {c['version']}  ({c['license']})")
        lines.append("    in: " + "; ".join(c["images"]))
    seen = {}
    for c in crates:
        lines += ["", "=" * 78, f"{c['name']} {c['version']}  ({c['license']})", "=" * 78]
        for name, text in c["files"] or fallback(c, apache):
            digest = hashlib.sha256(text.encode()).hexdigest()
            lines += ["", f"--- {name}"]
            if digest in seen:
                lines.append(f"(same text as {seen[digest]})")
            else:
                seen[digest] = f"{c['name']} {c['version']}, {name}"
                lines += ["", text]
    lines += render_blobs(list(blobs), apache)
    return "\n".join(lines) + "\n"


def stale(expected: str, committed) -> bool:
    return committed != expected


def main(argv: list) -> int:
    try:
        text = render(collect(), shipped_blobs())
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError, tomllib.TOMLDecodeError) as e:
        print(f"gen_notices: {e}", file=sys.stderr)
        return 2
    if argv[1:] == ["--check"]:
        try:
            with open(OUT, encoding="utf-8") as fh:
                committed = fh.read()
        except OSError:
            committed = None
        if stale(text, committed):
            print("gen_notices: THIRD_PARTY_NOTICES.txt is out of date; run python3 -I tools/gen_notices.py "
                  "and commit it", file=sys.stderr)
            return 1
        print(f"gen_notices: up to date")
        return 0
    with open(OUT, "w", encoding="utf-8") as fh:
        fh.write(text)
    print(f"gen_notices: wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
