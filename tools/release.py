#!/usr/bin/env python3
"""The files of a release (#984): made, signed and checked with one command each.

  release.py build OUT --key-id N [--min-version M]     build everything from this commit, unsigned, into the new folder OUT
  release.py build OUT --no-request                     the same without a signing request (no release key exists yet)
  release.py attach OUT SIGNATURE                       add the signature the offline machine made (docs/release-key.md)
  release.py check OUT                                  check a folder again

OUT holds:
  install/      the first installation over USB: the boot stage, the partition table, one kernel, the C6 bundle that goes behind
                it in its slot, the C6 recovery image, and `flash_args`, the arguments for esptool 5 (`esptool --port PORT @flash_args`, started inside install/)
  update/       what goes into /update/ on the card: p4.bin, c6.bundle and, once it is signed, manifest.sig
  release.req   the request for the offline machine, and release.req.txt, the same in words
  RELEASE.md, LICENSE, NOTICE, THIRD_PARTY_NOTICES.txt, SHA256SUMS

Everything comes from one clean commit, and `check` wants that commit checked out: it compares the files with the sources.
It cannot prove every byte of an image without building it again: a set whose origin is in doubt is made again with `build`.
No key is made, read or looked for here. Nothing here talks to a badge.
"""
import argparse
import dataclasses
import fnmatch
import hashlib
import os
import pathlib
import re
import shutil
import struct
import subprocess
import sys
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_update_images  # noqa: E402
import release_key  # noqa: E402
import sign_update  # noqa: E402
from release_key import Refused  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parent.parent
P4 = ROOT / "target/lichen/esp32p4"
C6_STAGE, C6_KERNEL = ROOT / "boot/target/c6stage/stage-c6.bin", ROOT / "c6/target/kernel-c6.bin"
TEXTS = ("LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.txt")
# file in install/: the partition it goes to, or its place in the boot area (the ROM reads the stage at 0x2000)
STAGE, TABLE, KERNEL, BUNDLE, C6REC = "stage.bin", "partition-table.bin", "kernel.bin", "c6.bundle", "c6rec.bin"
STAGE_AT, STAGE_LEN, TABLE_AT, TABLE_LEN = 0x2000, 0x6000, 0x8000, 0xC00
PARTITION = {KERNEL: "kernel_a", BUNDLE: "kernel_a", C6REC: "c6rec"}
SLOT_C6_AT = 0x400000  # the bundle's place inside the kernel's slot (boot-core `layout::SLOT_C6_OFFSET`)
# what of the caller's environment a build step gets: who and where, the place of the tools, and how a build runs (queue,
# limits, logs). Everything else could change an image: SLINK_FEATURES, KERNEL_RUSTFLAGS, RUSTFLAGS, CARGO_*, LICHEN_*
PASSED = ("HOME", "USER", "LOGNAME", "PATH", "SHELL", "TERM", "LANG", "LC_*", "TMPDIR", "XDG_*", "DBUS_SESSION_BUS_ADDRESS",
          "CARGO_HOME", "RUSTUP_HOME", "IDF_PATH", "BADGE_IDF_PATH", "ESPTOOL",
          *(f"LICHEN_{x}" for x in ("LOCK_*", "MIN_*", "RAM_*", "HEAVY_*", "ELF_*", "PREFLIGHT*")))


@dataclasses.dataclass
class Tree:
    """What the sources of this commit say. The tests make their own."""
    commit: str
    date: str
    version: int
    link_major: int
    slots: list
    dev_key: bytes
    forbidden: list
    texts: dict
    table: bytes

    @property
    def id(self):
        """The build id of the P4 kernel and, as a number, the fw_id of the C6 image."""
        return self.commit[:8]


def git(*args):
    return subprocess.run(["git", "-C", str(ROOT), *args], check=True, capture_output=True, text=True).stdout.strip()


def one(pattern, path):
    found = re.findall(pattern, (ROOT / path).read_text(), re.M)
    if len(found) != 1:
        raise Refused(f"{pattern!r} is {len(found)} times in {path}, expected once")
    return found[0]


def layout_table():
    """The partition table of boot-core's `layout` (`table_bytes`), from its source."""
    src = (ROOT / "boot/boot-core/src/layout.rs").read_text()
    const = {n: int(v, 0) for n, v in re.findall(r"^pub const ((?:SUB)?TYPE_\w+): u8 = (\w+);", src, re.M)}
    parts = {}
    for name, *fields in re.findall(
            r'^pub const (\w+): Part = part\("(\w+)", (\w+), (\w+), (\w+), (\w+)\);', src, re.M):
        parts[name] = fields
    listed = [n.strip() for n in one(r"^pub const PARTS: \[Part; \d+\] = \[([^\]]+)\];", "boot/boot-core/src/layout.rs").split(",")]
    if set(listed) != set(parts) or not all(k in const and s in const for _, k, s, _, _ in parts.values()):
        raise Refused("the partitions could not be read from layout.rs")
    out = b"".join(struct.pack("<2sBBII16sI", b"\xaa\x50", const[kind], const[sub], int(at, 0), int(size, 0), name.encode(), 0)
                   for name, kind, sub, at, size in (parts[n] for n in listed))
    out += b"\xeb\xeb" + b"\xff" * 14 + hashlib.md5(out, usedforsecurity=False).digest()
    return out.ljust(TABLE_LEN, b"\xff")


def read_tree():
    dirty = git("status", "--porcelain")
    if dirty:
        raise Refused(f"a release is made from a clean commit, and this tree has changes:\n{dirty}")
    slots, _refused, dev, problems = check_update_images.tree_keys()
    if problems:
        raise Refused("; ".join(problems))
    # the words the gate looks for in every image that must not have them (check.sh), and the marks of the C6's bench builds
    forbidden = [one(rf"^  {name}='([^']+)'$", "check.sh") for name in ("sd_text", "wb_text")]
    return Tree(git("rev-parse", "HEAD"), git("show", "-s", "--format=%cs", "HEAD"), check_update_images.tree_version(),
                int(one(r"^pub const VERSION_MAJOR: u8 = (\d+);", "link/src/frame.rs")), slots, dev,
                [*forbidden, r"LICHEN-C6-[A-Z0-9-]+-BUILD"], {n: (ROOT / n).read_bytes() for n in TEXTS}, layout_table())


# ---- the formats, as far as a check needs them ----

def partitions(table):
    """{name: (offset, size)} of a partition table (boot-core `partition`), whose MD5 entry must be right."""
    out = {}
    for at in range(0, len(table) - 31, 32):
        e = table[at:at + 32]
        if e[:2] == b"\xeb\xeb":
            if e[16:] != hashlib.md5(table[:at], usedforsecurity=False).digest():
                break
            return out
        if e[:2] != b"\xaa\x50":
            break
        out[e[12:28].rstrip(b"\0").decode("ascii", "replace")] = struct.unpack_from("<II", e, 4)
    raise Refused(f"{TABLE} is not a partition table")


def bundle_parts(data, name):
    """(label, {C6 flash offset: bytes}) of a C6 bundle (boot-core `c6img`)."""
    count, length = struct.unpack_from("<II", data.ljust(24, b"\0"), 12)
    if data[:8] != b"LICHC6IM" or not 1 <= count <= 8 or length != len(data) or \
            zlib.crc32(data[:4060]) != int.from_bytes(data[4060:4064], "little"):
        raise Refused(f"{name} is not a C6 bundle")
    parts = {}
    for i in range(count):
        flash, size, at, crc = struct.unpack_from("<IIII", data, 64 + 64 * i)
        body = data[at:at + size]
        if len(body) != size or zlib.crc32(body) != crc:
            raise Refused(f"{name}: the part for {flash:#x} is damaged")
        parts[flash] = body
    return data[24:64].rstrip(b"\0").decode("ascii", "replace"), parts


def pair_of(data, name):
    """(label, stage, kernel) of a bundle in the Lichen layout: stage, two selector records, one kernel in slot a."""
    label, parts = bundle_parts(data, name)
    if sorted(parts) != [0, 0x8000, 0x9000, 0x10000]:
        raise Refused(f"{name} does not have the Lichen C6 layout")
    return label, parts[0], parts[0x10000]


def flash_args(where):
    """The arguments for esptool, one per line. The whole flash is erased first: records of other firmware could start an
    old kernel or stop the store for secrets (docs/first-installation.md). `keep`: the stage holds its own flash settings
    and a checksum over them."""
    keep = [x for o in ("mode", "freq", "size") for x in (f"--flash-{o}", "keep")]
    lines = ["--chip", "esp32p4", "--baud", "460800", "write-flash", "--erase-all", *keep]
    return "\n".join([*lines, *(f"{at:#x} {name}" for at, name in where)]) + "\n"


def install_places(files):
    """[(flash offset, file)] of install/, each inside its partition; the boot area is written completely."""
    parts = partitions(files[TABLE])
    if len(files[STAGE]) != STAGE_LEN or len(files[TABLE]) != TABLE_LEN:
        raise Refused("the stage or the partition table does not have its full length: the boot area is written completely")
    out = [(STAGE_AT, STAGE), (TABLE_AT, TABLE)]
    for name, partition in PARTITION.items():
        at, size = parts.get(partition, (0, 0))
        # the kernel's slot holds two files: the kernel up to SLOT_C6_AT, the C6 bundle from there
        start, end = {KERNEL: (0, min(size, SLOT_C6_AT)), BUNDLE: (SLOT_C6_AT, size)}.get(name, (0, size))
        if len(files[name]) > end - start:
            raise Refused(f"{name} is {len(files[name])} bytes, its place in {partition} has {max(end - start, 0)}")
        out.append((at + start, name))
    return out


# ---- the check ----

def check_sums(out):
    """SHA256SUMS names every file of the folder, and each matches."""
    want = dict(reversed(x.split("  ", 1)) for x in (out / "SHA256SUMS").read_text().splitlines())
    if any(p.is_symlink() for p in out.rglob("*")):
        raise Refused("there is a link in the folder")
    have = {str(p.relative_to(out)) for p in out.rglob("*") if p.is_file()} - {"SHA256SUMS"}
    if have != set(want):
        raise Refused(f"not in both the folder and SHA256SUMS: {', '.join(sorted(have ^ set(want)))}")
    for name, digest in want.items():
        if hashlib.sha256((out / name).read_bytes()).hexdigest() != digest:
            raise Refused(f"{name} does not match SHA256SUMS")
    return have


def check_kernel(data, tree):
    """The kernel was built from this commit, with this version, and holds nothing of a development build."""
    ids = set(re.findall(tree.id.encode() + rb"(?:-dirty)?", data))
    if ids != {tree.id.encode()}:
        raise Refused(f"{KERNEL} does not carry the build id {tree.id} of this commit")
    if sign_update.find_version(data) != tree.version:
        raise Refused(f"{KERNEL} is not version {tree.version}")


def names_build(code, build):
    """Whether RISC-V code loads the constant `build`: `lui`, then `addi` on the same register within a few instructions. The
    compiler takes the 2-byte form of either one when its number fits into six bits with a sign."""
    low, high = (build & 0xFFF ^ 0x800) - 0x800, (build + 0x800 >> 12 & 0xFFFFF ^ 0x80000) - 0x80000
    words = [int.from_bytes(code[at:at + 4], "little") for at in range(0, len(code) - 3, 2)]

    def forms(rd, long, funct3, number):
        short = funct3 << 13 | (number >> 5 & 1) << 12 | rd << 7 | (number & 31) << 2 | 1
        return lambda w: w == long or (-32 <= number < 32 and number != 0 and w & 0xFFFF == short)

    for i, w in enumerate(words):
        rd = w >> 7 & 31
        lui = forms(rd, (high & 0xFFFFF) << 12 | rd << 7 | 0x37, 3, high)
        addi = forms(rd, (low & 0xFFF) << 20 | rd << 15 | rd << 7 | 0x13, 0, low)
        if lui(w) and (low == 0 or any(map(addi, words[i + 1:i + 32]))):
            return True
    return False


def check_stage(data, tree):
    """The stage is a whole image, holds the keys of release-keys.txt and names this commit (its BootInfo `stage_build`).
    That tells a stage of another build. It does not prove every byte: for that the stage has to be built again."""
    if check_update_images.stage_record(data) != tree.slots:
        raise Refused(f"{STAGE} does not hold the keys of release-keys.txt")
    end = 24
    for _ in range(data[1]):
        end += 8 + int.from_bytes(data[end + 4:end + 8], "little")
    end = (end // 16 + 1) * 16  # the checksum byte ends a 16-byte block, the image's SHA-256 follows
    if data[23] != 1 or hashlib.sha256(data[:end]).digest() != data[end:end + 32]:
        raise Refused(f"{STAGE} is damaged: it does not match its own hash")
    if not names_build(data[:end], int(tree.id, 16)):
        raise Refused(f"{STAGE} does not name the commit {tree.id}")


def check_forbidden(name, data, tree):
    for pattern in tree.forbidden:
        found = re.search(pattern.encode(), data)
        if found:
            raise Refused(f"{name} holds {found[0].decode()!r}: it is a development or bench build")
    if tree.dev_key in data:
        raise Refused(f"{name} holds the development update key")


def check_pairs(kernel, bundle, rescue, tree):
    """The C6 files belong to this kernel. Returns the C6 kernel and stage of the update."""
    label, stage, c6 = pair_of(bundle, "c6.bundle")
    sign_update.check_pair(kernel, c6, stage, tree.link_major)
    fw_id = f"{sign_update.c6_fw_id(kernel):08x}"
    if not label == fw_id == tree.id:
        raise Refused(f"c6.bundle is {label}, the kernel names {fw_id}, this commit is {tree.id}")
    label, rescue_stage, _ = pair_of(rescue, C6REC)
    # the recovery kernel reports the complement of its build's id (c6/kernel/src/main.rs `FW_ID`)
    if label != f"{int(tree.id, 16) ^ 0xFFFFFFFF:08x}" or rescue_stage != stage:
        raise Refused(f"{C6REC} is not the recovery image of this commit")
    return c6, stage


def check_request(out, have, kernel, c6, stage, tree):
    """The request, its words and the signature, as far as they are there, are for exactly these images."""
    if "release.req" not in have:
        if have & {"release.req.txt", "update/manifest.sig"}:
            raise Refused("there is no release.req")
        return "UNSIGNED, without a request: no badge takes this update"
    request = (out / "release.req").read_bytes()
    if (out / "release.req.txt").read_text() != release_key.summary(request):
        raise Refused("release.req.txt says something else than release.req")
    r = release_key.parse_request(request)
    if r["link"] != tree.link_major:
        raise Refused(f"release.req names link major {r['link']}, this commit has {tree.link_major}")
    if request != sign_update.build_manifest(r["key_id"], r["link"], r["min_version"], kernel, c6, stage):
        raise Refused("release.req is not a request for these images")
    if "update/manifest.sig" not in have:
        return "UNSIGNED: release.req waits for its signature"
    signed = (out / "update/manifest.sig").read_bytes()
    if signed[:len(request)] != request:
        raise Refused("update/manifest.sig is not the answer to release.req")
    sign_update.attach(request, signed[len(request):], kernel, c6, stage)
    return f"signed with the key of slot {r['key_id']}"


def check(out, tree):
    """Everything about a release folder that the files and the sources can show. Returns what to say about it."""
    have = check_sums(out)
    install = {n: (out / "install" / n).read_bytes() for n in (STAGE, TABLE, KERNEL, BUNDLE, C6REC)}
    want = {f"install/{n}" for n in (*install, "flash_args")} | {"update/p4.bin", "update/c6.bundle", "RELEASE.md", *TEXTS}
    extra = have - want - {"update/manifest.sig", "release.req", "release.req.txt"}
    if want - have or extra:
        raise Refused(f"missing: {sorted(want - have)}, not part of a release: {sorted(extra)}")
    bundle = install[BUNDLE]
    if (out / "update/p4.bin").read_bytes() != install[KERNEL] or (out / "update/c6.bundle").read_bytes() != bundle:
        raise Refused("install/ and update/ hold different images")
    check_kernel(install[KERNEL], tree)
    for name, data in install.items():
        check_forbidden(name, data, tree)
    c6, stage = check_pairs(install[KERNEL], bundle, install[C6REC], tree)
    check_stage(install[STAGE], tree)
    if install[TABLE] != tree.table:
        raise Refused(f"{TABLE} is not the layout of this commit")
    if (out / "install/flash_args").read_text() != flash_args(install_places(install)):
        raise Refused("flash_args does not write these files to their places")
    for name, data in tree.texts.items():
        if (out / name).read_bytes() != data:
            raise Refused(f"{name} is not the one of this commit")
    state = check_request(out, have, install[KERNEL], c6, stage, tree)
    if (out / "RELEASE.md").read_text() != release_text(out, tree, state):
        raise Refused("RELEASE.md does not describe these files")
    return state


# ---- making the folder ----

def release_text(out, tree, state):
    keys = sum(k is not None for k in tree.slots)
    lines = [f"# Lichen OS, version {tree.version}", "",
             f"Commit {tree.commit}, {tree.date}. Build id `{tree.id}`.", "",
             f"- Update: {state}.",
             f"- Release keys in the boot stage: {keys} of 2." + ("" if keys else " A badge with it takes no update."), "",
             "`install/` is for a badge with other firmware. **It erases the whole flash of the badge.** `update/` is for a badge",
             "that runs Lichen: its files go into `/update/` on the SD card. How: `docs/guide.md` in the sources.", "",
             "| File | Bytes |", "|---|---|"]
    names = sorted(str(p.relative_to(out)) for d in ("install", "update") for p in (out / d).iterdir())
    return "\n".join([*lines, *(f"| `{n}` | {(out / n).stat().st_size} |" for n in names)]) + "\n"


def describe(out, tree, state):
    """RELEASE.md, then the sums over everything."""
    (out / "RELEASE.md").write_text(release_text(out, tree, state))
    files = sorted(p for p in out.rglob("*") if p.is_file() and p.name != "SHA256SUMS")
    sums = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(out)}\n" for p in files]
    (out / "SHA256SUMS").write_text("".join(sums))


def assemble(out, tree, install, request):
    """Writes the folder from the images; `request` is the 124 bytes to sign, or None."""
    (out / "install").mkdir(parents=True)
    (out / "update").mkdir()
    for name, data in install.items():
        (out / "install" / name).write_bytes(data)
    (out / "install/flash_args").write_text(flash_args(install_places(install)))
    (out / "update/p4.bin").write_bytes(install[KERNEL])
    (out / "update/c6.bundle").write_bytes(install[BUNDLE])
    for name, data in tree.texts.items():
        (out / name).write_bytes(data)
    state = "UNSIGNED, without a request: no badge takes this update"
    if request is not None:
        (out / "release.req").write_bytes(request)
        (out / "release.req.txt").write_text(release_key.summary(request))
        state = "UNSIGNED: release.req waits for its signature"
    describe(out, tree, state)


def run(cmd, **env):
    """One build step, with only the variables of the caller's shell that `PASSED` names."""
    clean = {k: v for k, v in os.environ.items() if any(fnmatch.fnmatchcase(k, p) for p in PASSED)}
    print("release:", " ".join(str(c) for c in cmd), flush=True)
    r = subprocess.run([str(c) for c in cmd], cwd=ROOT, env={**clean, **{k: str(v) for k, v in env.items()}})
    if r.returncode:
        raise Refused(f"{cmd[0]} ended with {r.returncode}: no release was made")


def build_images(tree, tmp):
    """Every image from this commit, in the order in which one names the other: C6, its manifest, the P4 kernel."""
    run(["./boot/check.sh"])
    run(["./c6/check.sh"])
    run(["cargo", "build", "--locked", "--release", "--manifest-path", "bench/Cargo.toml"])
    c6img = [ROOT / "bench/target/release/lichen-bench", "c6img"]
    manifest, bundle, rescue = (tmp / n for n in ("c6.manifest", "c6.bundle", C6REC))
    run([*c6img, "manifest", C6_STAGE, C6_KERNEL, "--label", tree.id, "--link-major", tree.link_major, "-o", manifest])
    run([*c6img, "pack-lichen", C6_STAGE, C6_KERNEL, "--label", tree.id, "-o", bundle])
    run([*c6img, "pack-lichen", C6_STAGE, ROOT / "c6/target/kernel-c6-rec.bin",
         "--label", f"{int(tree.id, 16) ^ 0xFFFFFFFF:08x}", "-o", rescue])
    # through yard where it runs: a direct build waits behind its jobs. The two above are direct on purpose: yard answers
    # them from an earlier verdict, and then builds nothing
    run(["tools/managed.sh", "image-esp32p4", "prod"], LICHEN_C6_MANIFEST=manifest)
    elf = P4 / "kernel.elf"
    run(["python3", "-I", "tools/check_image.py", "--prod", "--kcold", "--flash-only", elf, P4 / "kernel.bin"])
    run(["python3", "-I", "tools/kcold_pack.py", "verify-slot", P4 / "kernel.slot.bin", elf])
    paths = {STAGE: ROOT / "boot/target/stage/stage-slice.bin", TABLE: ROOT / "boot/target/stage/table.bin",
             KERNEL: P4 / "kernel.slot.bin", BUNDLE: bundle, C6REC: rescue}
    return {n: p.read_bytes() for n, p in paths.items()}


def build(o):
    out = pathlib.Path(o.out).resolve()
    if out.exists():
        raise Refused(f"{out} exists already: a release goes into a new folder")
    tree = read_tree()
    if not o.no_request:
        sign_update.signing_key(o.key_id)  # before the long build: may this release be signed with that key?
    part = out.with_name(out.name + ".part")
    part.mkdir(parents=True)
    try:
        tmp = part / "tmp"
        tmp.mkdir()
        install = build_images(tree, tmp)
        shutil.rmtree(tmp)
        request = None
        if not o.no_request:
            _, stage, c6 = pair_of(install[BUNDLE], BUNDLE)
            request = sign_update.build_manifest(o.key_id, tree.link_major, o.min_version or 0, install[KERNEL], c6, stage)
        assemble(part, tree, install, request)
        if read_tree() != tree:
            raise Refused("the tree moved to another commit while it was building")
        state = check(part, tree)
        part.rename(out)
    finally:
        if part.exists():
            shutil.rmtree(part)
    if request is not None:
        print((out / "release.req.txt").read_text(), end="")
        print(f"to sign with  {release_key.fingerprint(sign_update.signing_key(o.key_id))}")
    print(f"release: {out}: version {tree.version}, {tree.id}, {state}")


def attach(o):
    out, tree = pathlib.Path(o.out), read_tree()
    check(out, tree)
    if not (out / "release.req").exists() or (out / "update/manifest.sig").exists():
        raise Refused("this folder has no request, or it is signed already")
    request, signature = (out / "release.req").read_bytes(), pathlib.Path(o.signature).read_bytes()
    _, stage, c6 = pair_of((out / "update/c6.bundle").read_bytes(), "c6.bundle")
    signed = sign_update.attach(request, signature, (out / "update/p4.bin").read_bytes(), c6, stage)
    (out / "update/manifest.sig").write_bytes(signed)
    describe(out, tree, f"signed with the key of slot {request[5]}")
    print(f"release: {out}: {check(out, tree)}")


def arguments(argv):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = a.add_subparsers(dest="step", required=True)
    b = sub.add_parser("build")
    b.add_argument("out")
    how = b.add_mutually_exclusive_group(required=True)
    how.add_argument("--key-id", type=int, choices=(0, 1), help="the slot of the key that will sign")
    how.add_argument("--no-request", action="store_true", help="make no signing request")
    b.add_argument("--min-version", type=int, help="the oldest version that may take this update")
    s = sub.add_parser("attach")
    s.add_argument("out")
    s.add_argument("signature")
    sub.add_parser("check").add_argument("out")
    return a.parse_args(argv)


def main(argv=None):
    o = arguments(argv)
    try:
        if o.step == "build":
            build(o)
        elif o.step == "attach":
            attach(o)
        else:
            print(f"release: {o.out}: {check(pathlib.Path(o.out), read_tree())}")
            print("release: the stage names this commit and holds its keys; only `build` proves its other bytes")
    except (Refused, ValueError, OSError, subprocess.CalledProcessError) as e:
        print(f"release: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
