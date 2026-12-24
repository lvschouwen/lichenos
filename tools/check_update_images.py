#!/usr/bin/env python3
"""Gate check of the built kernel images for the update trust model (#866, #886).

  check_update_images.py [DIR]      (default target/lichen/esp32p4, from the repository root)

1. The development update key (kernel/src/p4up/cold.rs `DEV_KEY`) is in no image that is not a sys-dev one: a production
   or bench image holding it would trust a key whose private half sits on the development machines. A self-test: some
   sys-dev file must hold it, or the scan is blind.
2. The images that can update (UPDATERS) carry exactly one version record and its value is `updsig::IMAGE_VERSION`, so
   the version a manifest signs (read from the image by sign_update.py) is the version the running kernel enforces.
3. Release key slot 0 is empty, which is allowed and said aloud, or holds a key that can be trusted: not the development
   key, not all zeros, a point of the prime-order group (`release_key.key_problem`; anyone can sign for a key of small
   order).
Exit 0 when DIR holds none of those images (a partial build is checked by what it has), 1 on a violation.
"""
import glob
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools"))
import release_key  # noqa: E402

# the images whose serve pass runs the updater: every one built with the kernel's `c6-mgr` feature
UPDATERS = ("kernel.bin", "kernel-sys-dev-prod.bin", "kernel-sys-dev-net.bin", "kernel-wifi-bench.bin")


def key_bytes(text, name):
    key = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})\b", text))
    if len(key) != 32:
        raise ValueError(f"{name} is {len(key)} bytes")
    return key


def dev_key(src):
    m = re.search(r"const DEV_KEY: Option<FirmwareKey> = Some\(FirmwareKey\(\[(.*?)\]\)\);", src, re.S)
    if not m:
        raise ValueError("DEV_KEY not found in kernel/src/p4up/cold.rs")
    return key_bytes(m.group(1), "DEV_KEY")


def release_slot(src):
    """The key in slot 0 of TRUSTED_KEYS, None when it is empty. Anything this cannot read is an error, never empty."""
    found = re.findall(r"const TRUSTED_KEYS: TrustedKeys = \[\s*(None|Some\(FirmwareKey\(\[[^\]]*\]\)\)),\s*DEV_KEY,?\s*\];", src)
    if len(found) != 1 or len(re.findall(r"\bTRUSTED_KEYS\s*:", src)) != 1:
        raise ValueError("release key slot 0 not found in kernel/src/p4up/cold.rs (TRUSTED_KEYS)")
    return None if found[0] == "None" else key_bytes(found[0], "release key slot 0")


def release_problems(key, dev):
    """What is wrong with the key in slot 0 (None: empty, which verifies nothing and so is no problem)."""
    if key is None:
        return []
    if key == dev:
        return ["release key slot 0 holds the development key"]
    problem = release_key.key_problem(key)
    return [f"release key slot 0 is not usable: {problem}"] if problem else []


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
    src = open(os.path.join(ROOT, "kernel/src/p4up/cold.rs")).read()
    key, release = dev_key(src), release_slot(src)
    want = image_version(open(os.path.join(ROOT, "kcore/src/updsig.rs")).read())
    problems, n = check(d, key, want)
    problems += release_problems(release, key)
    for p in problems:
        print("check_update_images:", p, file=sys.stderr)
    if release is None:
        print("check_update_images: release key slot 0 is EMPTY: a production image accepts no update (docs/release-key.md)")
    else:
        print(f"check_update_images: release key slot 0 has fingerprint {release_key.fingerprint(release)}")
    print(f"check_update_images: {n} kernel files scanned in {d}, {len(problems)} problem(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
