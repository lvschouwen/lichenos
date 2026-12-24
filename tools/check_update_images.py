#!/usr/bin/env python3
"""Gate check of the built kernel images for the update trust model (#866, #886).

  check_update_images.py [DIR]              (default target/lichen/esp32p4, from the repository root)
  check_update_images.py --stage FILE...    the packed P4 boot stages instead of the kernels

1. The development update key (kernel/src/p4up/cold.rs `DEV_KEY`) is in no image that is not a sys-dev one: a production
   or bench image holding it would trust a key whose private half sits on the development machines. A self-test: some
   sys-dev file must hold it, or the scan is blind.
2. The images that can update (UPDATERS) carry exactly one version record and its value is `updsig::IMAGE_VERSION`, so
   the version a manifest signs (read from the image by sign_update.py) is the version the running kernel enforces.
3. The two release key slots (boot/boot-esp32p4/release-keys.txt) are empty, which is allowed and said aloud, or hold
   keys that can be trusted: not the development key, not one key twice, not all zeros, a point of the prime-order group
   (`release_key.key_problem`; anyone can sign for a key of small order), with the fingerprint that belongs to it.
4. The kernel's list of refused keys (`REFUSED_KEYS`) leaves the stage at least one of its keys.
5. With --stage (boot/check.sh, right after it packed them): each stage image holds exactly the keys of that file, at the
   place where the kernel reads them (boot-core `fwkeys::FLASH_OFFSET`).
Exit 0 when DIR holds none of those images (a partial build is checked by what it has), 1 on a violation.
"""
import glob
import os
import re
import sys
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools"))
import release_key  # noqa: E402

# the images whose serve pass runs the updater: every one built with the kernel's `c6-mgr` feature
UPDATERS = ("kernel.bin", "kernel-sys-dev-prod.bin", "kernel-sys-dev-net.bin", "kernel-wifi-bench.bin")


def dev_key(src):
    m = re.search(r"const DEV_KEY: Option<FirmwareKey> = Some\(FirmwareKey\(\[(.*?)\]\)\);", src, re.S)
    if not m:
        raise ValueError("DEV_KEY not found in kernel/src/p4up/cold.rs")
    key = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})", m.group(1)))
    if len(key) != 32:
        raise ValueError(f"DEV_KEY is {len(key)} bytes")
    return key


# ---- the release keys: the owner's file, the record in the packed stage (boot-core `fwkeys`), the kernel's refusals ----

STAGE_RECORD_AT, RECORD_LEN = 0x20, 80  # in the packed stage, which lies at flash 0x2000


def release_file(text):
    """[slot 0, slot 1] of boot/boot-esp32p4/release-keys.txt, each a key or None. A fingerprint that is not its key's
    is an error: the two lines are pasted together, so one of them is wrong."""
    lines = [x.strip() for x in text.splitlines() if x.strip() and not x.strip().startswith("#")]
    slot = r"(empty|public key +([0-9a-fA-F]{64})\nfingerprint +([0-9a-f ]+))"
    m = re.fullmatch(rf"slot 0\n{slot}\nslot 1\n{slot}", "\n".join(lines))
    if not m:
        raise ValueError("release-keys.txt is not two slots, each `empty` or a public key and its fingerprint")
    slots = []
    for n, (body, key, shown) in enumerate((m.groups()[:3], m.groups()[3:])):
        slots.append(None if body == "empty" else bytes.fromhex(key))
        if slots[n] and release_key.fingerprint(slots[n]) != shown:
            raise ValueError(f"release-keys.txt: the fingerprint of slot {n} is not the one of its public key")
    return slots


def stage_record(stage):
    """[slot 0, slot 1] of a packed stage image; anything but one well-formed record at its place is an error."""
    r = stage[STAGE_RECORD_AT:STAGE_RECORD_AT + RECORD_LEN]
    if len(r) != RECORD_LEN or r[:5] != b"LKEY\x01" or zlib.crc32(r[:76]) != int.from_bytes(r[76:], "little"):
        raise ValueError(f"no release key record at {STAGE_RECORD_AT:#x}")
    if r[5] > 3 or any(r[6:8] + r[72:76]):
        raise ValueError("the release key record uses bits or bytes that are reserved")
    keys = [r[8:40], r[40:72]]
    if any(any(k) for i, k in enumerate(keys) if not r[5] >> i & 1):
        raise ValueError("the release key record has bytes in an empty slot")
    return [k if r[5] >> i & 1 else None for i, k in enumerate(keys)]


def release_problems(slots, dev):
    """What is wrong with the release keys. An empty slot verifies nothing and so is no problem."""
    out = []
    for n, key in enumerate(slots):
        if key is None:
            continue
        problem = "it is the development key" if key == dev else release_key.key_problem(key)
        if problem:
            out.append(f"release key slot {n} is not usable: {problem}")
    if slots[0] is not None and slots[0] == slots[1]:
        out.append("release key slots 0 and 1 hold the same key")
    return out


def refused_keys(src):
    """The kernel's list of refused release keys. What this cannot read is an error, never an empty list."""
    m = re.findall(r"^const REFUSED_KEYS: &\[FirmwareKey\] =\s*&\[(.*?)\];$", src, re.S | re.M)
    if len(m) != 1 or len(re.findall(r"\bREFUSED_KEYS\s*:", src)) != 1:
        raise ValueError("REFUSED_KEYS not found in kernel/src/p4up/cold.rs")
    body = re.sub(r"//[^\n]*|\s", "", m[0])
    if not re.fullmatch(r"(FirmwareKey::hex\(\"[0-9a-f]{64}\"\)(,|$))*", body):
        raise ValueError("REFUSED_KEYS holds something else than FirmwareKey::hex(\"<64 hex digits>\")")
    return [bytes.fromhex(k) for k in re.findall(r"[0-9a-f]{64}", body)]


def refused_problems(slots, refused):
    """A kernel that refuses every key of its stage could never be updated again."""
    held = [k for k in slots if k is not None]
    if held and all(k in refused for k in held):
        return ["REFUSED_KEYS refuses every release key of the boot stage: a badge with this image takes no update again"]
    return []


def show_keys(slots, refused):
    for n, key in enumerate(slots):
        says = "EMPTY" if key is None else f"fingerprint {release_key.fingerprint(key)}"
        print(f"check_update_images: release key slot {n}: {says}{' (REFUSED by the kernel)' if key in refused else ''}")
    for key in refused:
        where = f"slot {slots.index(key)}" if key in slots else "in NO slot of release-keys.txt: is it the right key?"
        print(f"check_update_images: the kernel refuses {release_key.fingerprint(key)}, {where}")
    if not any(k is not None and k not in refused for k in slots):
        print("check_update_images: no release key: a production image accepts no update (docs/release-key.md)")


def check_stages(paths, slots, dev):
    """Each packed stage carries exactly the keys of release-keys.txt, at the place the kernel reads."""
    problems = []
    for p in paths:
        with open(p, "rb") as f:
            data = f.read()
        name = os.path.basename(p)
        try:
            held = stage_record(data)
        except ValueError as e:
            problems.append(f"{name}: {e}")
            continue
        if held != slots:
            problems.append(f"{name} does not hold the keys of release-keys.txt: build it again")
        if dev in data:
            problems.append(f"{name} holds the development update key")
    return problems


def image_version(src):
    m = re.search(r"pub const IMAGE_VERSION: u32 = (\d+);", src)
    if not m:
        raise ValueError("IMAGE_VERSION not found in kcore/src/updsig.rs")
    return int(m.group(1))


def tree_version():
    """The version a kernel image built from the sources as they are now carries."""
    return image_version(read_text("kcore/src/updsig.rs"))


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
        with open(f, "rb") as fd:
            data = fd.read()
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


def read_text(name):
    with open(os.path.join(ROOT, name)) as f:
        return f.read()


def tree_keys():
    """(slots, refused keys, development key, what is wrong with them) as the sources have them now."""
    src = read_text("kernel/src/p4up/cold.rs")
    key, refused = dev_key(src), refused_keys(src)
    slots = release_file(read_text("boot/boot-esp32p4/release-keys.txt"))
    return slots, refused, key, release_problems(slots, key) + refused_problems(slots, refused)


def main(argv):
    slots, refused, key, problems = tree_keys()
    if argv[1:2] == ["--stage"]:
        stages = argv[2:]
        if not stages:
            raise SystemExit("--stage needs the packed stage images")
        problems += check_stages(stages, slots, key)
        done = f"{len(stages)} stage image(s) checked"
    else:
        d = argv[1] if len(argv) > 1 else os.path.join(ROOT, "target", "lichen", "esp32p4")
        found, n = check(d, key, tree_version())
        problems += found
        done = f"{n} kernel files scanned in {d}"
    for p in problems:
        print("check_update_images:", p, file=sys.stderr)
    show_keys(slots, refused)
    print(f"check_update_images: {done}, {len(problems)} problem(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
