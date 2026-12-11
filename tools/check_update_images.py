#!/usr/bin/env python3
"""Gate check of the built kernel images for the update trust model (#866, #886).

  check_update_images.py [DIR]      (default target/lichen/esp32p4, from the repository root)

1. The development update key (kernel/src/p4up/cold.rs `DEV_KEY`) is in no image that is not a sys-dev one: a production
   or bench image holding it would trust a key whose private half sits on the development machines. A self-test: some
   sys-dev file must hold it, or the scan is blind.
2. The images that can update (kernel-sys-dev-prod.bin; see UPDATERS) carry exactly one version record
   and its value is `updsig::IMAGE_VERSION`, so the version a manifest signs (read from the image by sign_update.py)
   is the version the running kernel enforces.
Exit 0 when DIR holds none of those images (a partial build is checked by what it has), 1 on a violation.
"""
import glob
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# the images whose serve pass runs the updater (c6-mgr with sys-dev; prod joins when the Updater app lands)
UPDATERS = ("kernel-sys-dev-prod.bin",)


def dev_key(src):
    m = re.search(r"const DEV_KEY: Option<FirmwareKey> = Some\(FirmwareKey\(\[(.*?)\]\)\);", src, re.S)
    if not m:
        raise ValueError("DEV_KEY not found in kernel/src/p4up/cold.rs")
    key = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})", m.group(1)))
    if len(key) != 32:
        raise ValueError(f"DEV_KEY is {len(key)} bytes")
    return key


def image_version(src):
    m = re.search(r"pub const IMAGE_VERSION: u32 = (\d+);", src)
    if not m:
        raise ValueError("IMAGE_VERSION not found in kcore/src/updsig.rs")
    return int(m.group(1))


def versions(data):
    tag, out, at = b"lichen-fw-ver-v1", [], 0
    while (at := data.find(tag, at)) >= 0:
        rec = data[at + 16:at + 24]
        if len(rec) == 8 and int.from_bytes(rec[:4], "little") == (~int.from_bytes(rec[4:], "little")) & 0xFFFFFFFF:
            out.append(int.from_bytes(rec[:4], "little"))
        at += 1
    return out


def check(dirpath, key, want):
    problems, held_by_dev = [], 0
    files = sorted(f for f in glob.glob(os.path.join(dirpath, "kernel*")) if f.endswith((".bin", ".blob", ".elf")))
    for f in files:
        name = os.path.basename(f)
        data = open(f, "rb").read()
        has = key in data
        if "sys-dev" in name:
            held_by_dev += has
        elif has:
            problems.append(f"{name} holds the development update key")
        if name in UPDATERS:
            v = versions(data)
            if v != [want]:
                problems.append(f"{name}: version records {v}, expected exactly [{want}] (updsig::IMAGE_VERSION)")
    if any("sys-dev" in os.path.basename(f) for f in files) and not held_by_dev:
        problems.append("self-test: no sys-dev image holds the development key, so the scan proves nothing")
    return problems, len(files)


def main(argv):
    d = argv[1] if len(argv) > 1 else os.path.join(ROOT, "target", "lichen", "esp32p4")
    key = dev_key(open(os.path.join(ROOT, "kernel/src/p4up/cold.rs")).read())
    want = image_version(open(os.path.join(ROOT, "kcore/src/updsig.rs")).read())
    problems, n = check(d, key, want)
    for p in problems:
        print("check_update_images:", p, file=sys.stderr)
    print(f"check_update_images: {n} kernel files scanned in {d}, {len(problems)} problem(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
