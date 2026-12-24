"""The release folder (#984): what release.py writes is complete, and its check refuses every kind of wrong file. The images
are small made-up ones in the real formats; the keys are throw-away ones of the test itself."""
import dataclasses
import hashlib
import os
import pathlib
import re
import shlex
import struct
import sys
import unittest
import zlib
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import check_update_images  # noqa: E402
import release as r  # noqa: E402
import test_release_key as t  # noqa: E402
import test_sign_update as s  # noqa: E402

COMMIT = "1a2b3c4d" + "5e" * 16
FW_ID = int(COMMIT[:8], 16)
DEV = bytes(range(32))
C6, C6_STAGE, C6_REC = b"radio" * 400, b"stage" * 80, b"small" * 100


def bundle(label, stage=C6_STAGE, kernel=C6, places=(0, 0x8000, 0x9000, 0x10000)):
    """A C6 bundle as `lichen-bench c6img pack-lichen` lays it out (boot-core `c6img`)."""
    head, body = bytearray(4096), b""
    for i, (flash, data) in enumerate(zip(places, (stage, b"\xff" * 4096, b"\xff" * 4096, kernel))):
        body += b"\xff" * (-len(body) % 4096)
        struct.pack_into("<IIII", head, 64 + 64 * i, flash, len(data), 4096 + len(body), zlib.crc32(data))
        body += data
    struct.pack_into("<8sIII", head, 0, b"LICHC6IM", 1, len(places), 4096 + len(body))
    head[24:24 + len(label)] = label.encode()
    struct.pack_into("<I", head, 4060, zlib.crc32(head[:4060]))
    return bytes(head) + body


def table(kernel_size=0x600000, c6rec_size=0x80000):
    out = b""
    for kind, sub, at, size, name in ((0, 0x10, 0x10000, kernel_size, b"kernel_a"), (1, 0x44, 0xCD0000, c6rec_size, b"c6rec")):
        out += struct.pack("<2sBBII16sI", b"\xaa\x50", kind, sub, at, size, name, 0)
    out += b"\xeb\xeb" + b"\xff" * 14 + hashlib.md5(out, usedforsecurity=False).digest()
    return out.ljust(0xC00, b"\xff")


def code(build, reg=10):
    """The stage's own way to load a constant: lui, another instruction, addi."""
    high, low = build + 0x800 >> 12 & 0xFFFFF, build & 0xFFF
    return struct.pack("<IHI", high << 12 | reg << 7 | 0x37, 0x0001, low << 20 | reg << 15 | reg << 7 | 0x13)


def stage(slots, build=FW_ID, tail=b""):
    """A stage as the build packs it: one segment (the key record first), the checksum byte, the image's SHA-256."""
    rec = b"LKEY\x01" + bytes([sum(1 << i for i, k in enumerate(slots) if k), 0, 0])
    rec += b"".join(k or bytes(32) for k in slots) + bytes(4)
    body = rec + struct.pack("<I", zlib.crc32(rec)) + code(build) + tail
    body += bytes(-len(body) % 4)
    out = b"\xe9\x01" + bytes(21) + b"\x01" + struct.pack("<II", 0x4FF00000, len(body)) + body
    out = out.ljust((len(out) // 16 + 1) * 16, b"\0")
    return (out + hashlib.sha256(out).digest()).ljust(0x6000, b"\xff")


def kernel(fw_id=FW_ID, build=COMMIT[:8]):
    m = bytearray(s.c6_manifest(C6, C6_STAGE))
    struct.pack_into("<I", m, 8, fw_id)
    struct.pack_into("<I", m, 60, zlib.crc32(m[:60]))
    return b"\xe9kernel" + s.RECORD + b"banner " + build.encode() + b" x" + bytes(m) + b"end"


class Folder(t.Bench):
    def setUp(self):
        super().setUp()
        _, public = self.new_key()
        self.public = bytes.fromhex(public)
        self.tree = r.Tree(COMMIT, "2026-12-24", s.VERSION, 2, [self.public, None], DEV, ["bad_fs_cmd", "LICHEN-C6-[A-Z]+-BUILD"],
                           {n: n.encode() for n in r.TEXTS}, table())
        for name, value in (("tree_keys", (self.tree.slots, [], DEV, [])), ("tree_version", s.VERSION)):
            p = mock.patch.object(check_update_images, name, lambda value=value: value)
            p.start()
            self.addCleanup(p.stop)
        p = mock.patch.object(r, "read_tree", lambda: self.tree)
        p.start()
        self.addCleanup(p.stop)
        self.out = self.dir / "release"

    def images(self):
        return {r.STAGE: stage(self.tree.slots), r.TABLE: table(), r.KERNEL: kernel(),
                r.BUNDLE: bundle(COMMIT[:8]), r.C6REC: bundle(f"{FW_ID ^ 0xFFFFFFFF:08x}", kernel=C6_REC)}

    def make(self, request=True, link=2, **install):
        """A folder as `build` leaves it; `install` replaces images (stage=, table=, kernel=, bundled=, c6rec=)."""
        files = self.images()
        for name, data in install.items():
            files[{"stage": r.STAGE, "table": r.TABLE, "kernel": r.KERNEL, "bundled": r.BUNDLE, "c6rec": r.C6REC}[name]] = data
        out = self.dir / f"r{len(list(self.dir.iterdir()))}"
        req = r.sign_update.build_manifest(0, link, 3, files[r.KERNEL], C6, C6_STAGE) if request else None
        r.assemble(out, self.tree, files, req)
        return out

    def bad(self, out, words):
        with self.assertRaises((r.Refused, ValueError)) as e:
            r.check(out, self.tree)
        self.assertIn(words, str(e.exception))

    def resum(self, out):
        """Someone who changes a file can make new sums: the check must not stand on them alone."""
        names = sorted(p for p in out.rglob("*") if p.is_file() and p.name != "SHA256SUMS")
        (out / "SHA256SUMS").write_text(
            "".join(f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(out)}\n" for p in names))

    def test_from_the_folder_to_the_signed_update(self):
        out = self.make()
        self.assertIn("waits for its signature", r.check(out, self.tree))
        sig = self.dir / "release.sig"
        self.assertEqual(self.rk("sign", self.key, out / "release.req", sig, typed=(str(s.VERSION),))[0], 0)
        code, said, err = self.call(r.main, ["attach", out, sig])
        self.assertEqual((code, err), (0, ""))
        self.assertIn("signed with the key of slot 0", said)
        self.assertEqual(len((out / "update/manifest.sig").read_bytes()), 188)
        self.assertIn("signed with the key of slot 0", (out / "RELEASE.md").read_text())
        self.assertEqual(self.call(r.main, ["check", out])[0], 0)
        self.refused(self.call(r.main, ["attach", out, sig]), "signed already")

    def test_a_signature_that_does_not_belong_here_changes_nothing(self):
        out = self.make()
        before = {p: p.read_bytes() for p in out.rglob("*") if p.is_file()}
        self.refused(self.call(r.main, ["attach", out, self.path("sig", bytes(64))]), "no signature of this request")
        self.assertEqual({p: p.read_bytes() for p in out.rglob("*") if p.is_file()}, before)

    def test_without_a_key_there_is_no_request_and_the_text_says_so(self):
        self.tree.slots = [None, None]
        out = self.make(request=False)
        self.assertIn("no badge takes this update", r.check(out, self.tree))
        self.assertIn("0 of 2. A badge with it takes no update", (out / "RELEASE.md").read_text())
        self.refused(self.call(r.main, ["attach", out, self.path("sig", bytes(64))]), "no request")

    def test_the_arguments_for_esptool(self):
        args = shlex.split((self.make() / "install/flash_args").read_text())
        self.assertEqual(args[:6], ["--chip", "esp32p4", "--baud", "460800", "write-flash", "--erase-all"])
        self.assertEqual(args[-10:], ["0x2000", "stage.bin", "0x8000", "partition-table.bin", "0x10000", "kernel.bin",
                                      "0x410000", "c6.bundle", "0xcd0000", "c6rec.bin"])
        self.assertFalse([a for a in args if re.search("fuse|encrypt|force|secure", a)])

    def test_the_real_table_has_the_places(self):
        # boot-core `layout`: the tool takes the places from the table, this holds the table's names to the layout
        src = (HERE.parent / "boot/boot-core/src/layout.rs").read_text()
        for name in r.PARTITION.values():
            self.assertRegex(src, rf'part\("{name}", ')
        at = r.one(r"^pub const SLOT_C6_OFFSET: u32 = (\w+);", "boot/boot-core/src/layout.rs")
        self.assertEqual(int(at, 16), r.SLOT_C6_AT)

    def test_the_boot_area_is_written_completely_or_not_at_all(self):
        for change in ({"stage": stage([self.public, None])[:-1]}, {"table": table()[:-32]}):
            with self.assertRaisesRegex(r.Refused, "written completely"):
                self.make(**change)

    def test_an_image_that_does_not_fit_its_partition_is_refused(self):
        with self.assertRaisesRegex(r.Refused, "kernel.bin is .* its place in kernel_a has 16"):
            self.make(table=table(kernel_size=16))
        with self.assertRaisesRegex(r.Refused, "its place in c6rec has 4096"):
            self.make(table=table(c6rec_size=4096))
        # two files share the slot: the kernel stays below the bundle, the bundle inside the slot
        with self.assertRaisesRegex(r.Refused, "kernel.bin is .* its place in kernel_a has 4194304"):
            self.make(kernel=kernel() + bytes(r.SLOT_C6_AT))
        with self.assertRaisesRegex(r.Refused, "c6.bundle is .* its place in kernel_a has 4096"):
            self.make(table=table(kernel_size=r.SLOT_C6_AT + 4096))
        broken = bytearray(table())
        broken[5] ^= 1  # the offset of kernel_a: only the MD5 shows it
        with self.assertRaisesRegex(r.Refused, "not a partition table"):
            self.make(table=bytes(broken))

    def test_files_that_changed_came_or_went(self):
        out = self.make()
        (out / "install/kernel.bin").write_bytes(kernel() + b"!")
        self.bad(out, "install/kernel.bin does not match")
        out = self.make()
        (out / "update/notes.txt").write_text("x")
        self.bad(out, "not in both")
        self.resum(out)
        self.bad(out, "not part of a release: ['update/notes.txt']")
        out = self.make()
        os.unlink(out / "NOTICE")
        self.resum(out)
        self.bad(out, "missing: ['NOTICE']")
        out = self.make()
        os.unlink(out / "NOTICE")
        os.symlink(out / "LICENSE", out / "NOTICE")
        self.bad(out, "a link")

    def test_new_sums_do_not_hide_a_change(self):
        for name, data, words in (("NOTICE", b"other", "NOTICE is not the one"),
                                  ("install/flash_args", b"--chip esp32p4 write-flash 0x0 kernel.bin\n", "flash_args"),
                                  ("RELEASE.md", b"# Lichen OS, version 99\n", "RELEASE.md"),
                                  ("release.req.txt", b"another text", "something else than release.req"),
                                  ("update/p4.bin", kernel() + b"!", "different images"),
                                  ("update/c6.bundle", bundle("ffffffff"), "different images"),
                                  ("update/manifest.sig", bytes(188), "not the answer")):
            out = self.make()
            (out / name).write_bytes(data)
            self.resum(out)
            self.bad(out, words)

    def test_a_kernel_of_another_commit_version_or_kind(self):
        self.bad(self.make(kernel=kernel(build="ffffffff")), "does not carry the build id")
        self.bad(self.make(kernel=kernel(build=COMMIT[:8] + "-dirty")), "does not carry the build id")
        self.tree.version += 1
        self.bad(self.make(), f"is not version {s.VERSION + 1}")
        self.tree.version -= 1
        self.bad(self.make(kernel=kernel() + b"bad_fs_cmd"), "holds 'bad_fs_cmd'")
        self.bad(self.make(kernel=kernel() + DEV), "the development update key")

    def test_a_c6_pair_of_another_kernel(self):
        self.bad(self.make(request=False, bundled=bundle(COMMIT[:8], kernel=C6 + b"more")), "another --c6 file")
        self.bad(self.make(bundled=bundle("ffffffff")), "the kernel names 1a2b3c4d")
        self.bad(self.make(kernel=kernel(fw_id=7)), "the kernel names 00000007")
        self.bad(self.make(bundled=bundle(COMMIT[:8], places=(0, 0x8000, 0x9000, 0x400000))), "Lichen C6 layout")
        broken = bytearray(bundle(COMMIT[:8]))
        broken[-1] ^= 1
        self.bad(self.make(bundled=bytes(broken)), "is damaged")

    def test_a_recovery_image_of_another_build(self):
        # its own label would make the manager take it for the full image of this commit
        self.bad(self.make(c6rec=bundle(COMMIT[:8], kernel=C6_REC)), "not the recovery image")
        other = f"{FW_ID ^ 0xFFFFFFFF:08x}"
        self.bad(self.make(c6rec=bundle(other, stage=b"else" * 9, kernel=C6_REC)), "not the recovery image")
        self.bad(self.make(c6rec=bundle(other, kernel=b"LICHEN-C6-STARVE-BUILD")), "bench build")

    def test_a_stage_with_other_keys(self):
        self.bad(self.make(stage=stage([None, None])), "does not hold the keys")

    def test_a_stage_or_table_of_another_commit(self):
        # fresh sums do not help: `make` writes them over the wrong file
        self.bad(self.make(stage=stage(self.tree.slots, build=FW_ID + 1)), "does not name the commit 1a2b3c4d")
        changed = bytearray(stage(self.tree.slots, tail=b"some code"))
        changed[changed.index(b"some code")] ^= 1
        self.bad(self.make(stage=bytes(changed)), "does not match its own hash")
        moved = bytearray(table())
        moved[32 + 6] ^= 0x10  # c6rec elsewhere, with a right MD5
        moved[64 + 16:96] = hashlib.md5(moved[:64], usedforsecurity=False).digest()
        self.bad(self.make(table=bytes(moved)), "is not the layout of this commit")

    def test_the_commit_is_found_in_every_form_the_code_has(self):
        for build in (0x00000800, 0xFFFFFFFF, 0x12345FFF, 0x12345000, 0x12345678):
            self.assertTrue(r.names_build(b"\1\0" + code(build, 15), build), hex(build))
            self.assertFalse(r.names_build(code(build ^ 0x1000), build))
        self.assertFalse(r.names_build(code(0x12345678, 10)[:4] + code(0x12345678, 11)[4:], 0x12345678), "two registers")

    def test_the_commit_is_found_as_the_compiler_writes_it(self):
        """`fn f() -> u32 { ID }`, compiled for riscv32imac with opt-level=z: the short forms are the compiler's choice."""
        compiled = {0x12345001: "3755341205058280", 0x1234501F: "375534127d058280", 0x12345020: "37553412130505028280",
                    0x12345FE0: "3765341201158280", 0x12345FFF: "376534127d158280", 0x12345FDF: "376534121305f5fd8280",
                    0x12345000: "375534128280", 0x00012345: "4965130555348280", 0x0001F010: "7d6541058280",
                    0xFFFE1234: "0575130545238280"}
        for build, text in compiled.items():
            self.assertEqual([b for b in compiled if r.names_build(bytes.fromhex(text), b)],
                             # lui alone is the whole constant of ...000
                             [b for b in compiled if b == build or (b, build) in ((0x12345000, 0x12345001), (0x12345000, 0x1234501F),
                                                                                   (0x12345000, 0x12345020))], hex(build))

    def test_a_request_with_another_link(self):
        self.bad(self.make(link=9), "names link major 9, this commit has 2")

    def test_a_build_does_not_touch_a_folder_that_exists(self):
        self.out.mkdir()
        self.refused(self.call(r.main, ["build", self.out, "--no-request"]), "exists already")

    def test_a_build_that_fails_leaves_nothing(self):
        def broken(_tree, _tmp):
            raise r.Refused("./c6/check.sh ended with 1")
        with mock.patch.object(r, "build_images", broken):
            self.refused(self.call(r.main, ["build", self.out, "--no-request"]), "ended with 1")
        self.assertEqual([p.name for p in self.dir.iterdir()], ["key"])

    def test_a_build_makes_the_whole_folder(self):
        images = self.images()
        with mock.patch.object(r, "build_images", lambda _tree, _tmp: images):
            code, said, err = self.call(r.main, ["build", self.out, "--key-id", 0, "--min-version", 3])
            self.assertEqual((code, err), (0, ""))
            self.assertIn(f"to sign with  {t.rk.fingerprint(self.public)}", said)
            self.refused(self.call(r.main, ["build", self.dir / "b", "--key-id", 1]), "slot 1 is empty")
            moved = iter([self.tree, dataclasses.replace(self.tree, commit="f" * 40)])
            with mock.patch.object(r, "read_tree", lambda: next(moved)):
                self.refused(self.call(r.main, ["build", self.dir / "c", "--no-request"]), "moved to another commit")
        self.assertEqual(sorted(p.name for p in self.dir.iterdir()), ["key", "release"])

    def test_the_callers_variables_do_not_reach_the_build(self):
        env = {"LICHEN_WIFI_FILE": "x", "LICHEN_PIN_BUILD_ID": "y", "LICHEN_C6_BUILD": "z", "LICHEN_LOCK_DIR": "d", "HOME": "h",
               "SLINK_FEATURES": "bench", "KERNEL_RUSTFLAGS": "-g", "RUSTFLAGS": "-g", "CARGO_TARGET_DIR": "t",
               "CARGO_PROFILE_RELEASE_DEBUG": "1", "CARGO_HOME": "c", "RUSTC": "r"}
        with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(r.subprocess, "run") as step:
            step.return_value.returncode = 0
            self.call(lambda _: r.run(["true"], LICHEN_C6_MANIFEST="m"), [])
        self.assertEqual(step.call_args.kwargs["env"],
                         {"LICHEN_LOCK_DIR": "d", "HOME": "h", "CARGO_HOME": "c", "LICHEN_C6_MANIFEST": "m"})


class Sources(unittest.TestCase):
    def test_what_the_tool_reads_from_the_sources_is_there(self):
        with mock.patch.object(r, "git", lambda *a: "" if a[0] == "status" else COMMIT):
            tree = r.read_tree()
        self.assertGreaterEqual(tree.link_major, 1)
        self.assertIn("bad_p4up_cmd", tree.forbidden[0])
        self.assertIn("LICHEN-WIFI-BENCH-BUILD", tree.forbidden[1])

    def test_the_kernel_looks_for_the_bundle_where_an_update_has_it(self):
        path = r.one(r'^pub const UPDATE_BUNDLE: &str = "([^"]+)";', "kcore/src/c6mgr/machine/auto.rs")
        self.assertEqual(path, r.one(r'^pub const C6_BUNDLE: &str = "([^"]+)";', "coreapps/updater/src/platform.rs"))
        self.assertEqual(path, "/update/c6.bundle")

    def test_the_table_comes_from_the_layout(self):
        self.assertEqual(r.partitions(r.layout_table())["c6rec"], (0xCD0000, 0x80000))
        self.assertEqual(r.partitions(r.layout_table())["kernel_b"], (0x610000, 0x600000))

    def test_a_tree_with_changes_makes_no_release(self):
        with mock.patch.object(r, "git", lambda *a: " M build.sh"), self.assertRaisesRegex(r.Refused, "clean commit"):
            r.read_tree()


if __name__ == "__main__":
    unittest.main()
