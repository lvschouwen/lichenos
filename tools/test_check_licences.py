"""Host tests for check_licences.py: SPDX evaluation."""
import hashlib
import os
import tempfile
import unittest

import check_licences as cl


class SpdxTests(unittest.TestCase):
    def test_simple(self):
        self.assertTrue(cl.allowed("MIT"))
        self.assertTrue(cl.allowed("Apache-2.0"))
        self.assertFalse(cl.allowed("GPL-3.0-only"))
        self.assertFalse(cl.allowed(""))

    def test_or_needs_one_and_needs_all(self):
        self.assertTrue(cl.allowed("MIT OR Apache-2.0"))
        self.assertTrue(cl.allowed("MIT OR GPL-3.0-only"))
        self.assertFalse(cl.allowed("GPL-2.0-only OR GPL-3.0-only"))
        self.assertTrue(cl.allowed("MIT AND Apache-2.0"))
        self.assertTrue(cl.allowed("MIT AND Unicode-3.0"))  # owner decision 2026-12-07 (#630)
        self.assertFalse(cl.allowed("MIT AND GPL-3.0-only"))
        self.assertTrue(cl.allowed("(MIT OR Apache-2.0) AND (MIT OR BSD-3-Clause)"))
        self.assertTrue(cl.allowed("(MIT OR Apache-2.0) AND Unicode-3.0"))

    def test_isc_passes_and_other_licences_still_fail(self):
        # owner decision 2026-12-08 (#735 option A, #761): riscv and riscv-pac, via esp-radio's esp-sync
        self.assertTrue(cl.allowed("ISC"))
        self.assertTrue(cl.allowed("ISC AND MIT"))
        self.assertTrue(cl.allowed("ISC OR GPL-3.0-only"))
        for other in ("GPL-2.0-only", "GPL-3.0-or-later", "LGPL-2.1-only", "MPL-2.0", "AGPL-3.0-only",
                      "BSD-3-Clause", "Unlicense", "LicenseRef-Proprietary", "isc", "ISC-like"):
            self.assertFalse(cl.allowed(other), other)
        self.assertFalse(cl.allowed("ISC AND MPL-2.0"))
        meta = {"packages": [
            {"name": "riscv", "version": "0.15.0", "license": "ISC"},
            {"name": "m", "version": "1", "license": "MPL-2.0"},
            {"name": "u", "version": "1", "license": "LicenseRef-Unknown"},
        ]}
        self.assertEqual(cl.findings(meta), ["m 1: MPL-2.0", "u 1: LicenseRef-Unknown"])

    def test_littlefs_bsd3_is_a_crate_exception_only(self):
        # owner decision 2026-12-10 (#832, #840): BSD-3-Clause for this crate at this version, nothing else
        meta = {"packages": [
            {"name": "littlefs", "version": "0.1.0", "license": "BSD-3-Clause"},
            {"name": "littlefs", "version": "0.2.0", "license": "BSD-3-Clause"},
            {"name": "other", "version": "1", "license": "BSD-3-Clause"},
            {"name": "littlefs", "version": "0.1.0", "license": "GPL-3.0-only"},
        ]}
        self.assertEqual(cl.findings(meta), ["littlefs 0.2.0: BSD-3-Clause", "other 1: BSD-3-Clause",
                                             "littlefs 0.1.0: GPL-3.0-only"])
        self.assertFalse(cl.allowed("BSD-3-Clause"))

    def test_legacy_slash_and_with(self):
        self.assertTrue(cl.allowed("MIT/Apache-2.0"))
        self.assertTrue(cl.allowed("Apache-2.0 WITH LLVM-exception"))
        self.assertFalse(cl.allowed("GPL-2.0-only WITH Classpath-exception-2.0"))

    def test_garbage_raises(self):
        with self.assertRaises((ValueError, IndexError)):
            cl.allowed("(MIT OR")

    def test_findings_list_missing_and_bad(self):
        meta = {"packages": [
            {"name": "a", "version": "1", "license": "MIT"},
            {"name": "b", "version": "1", "license": None},
            {"name": "c", "version": "2", "license": "GPL-3.0-only"},
        ]}
        self.assertEqual(cl.findings(meta), ["b 1: no license field", "c 2: GPL-3.0-only"])

    def test_0bsd_is_allowed_generally(self):
        # owner decision 2026-12-11 (#735): xarxa-driver via esp-radio, smoltcp for #770
        self.assertTrue(cl.allowed("0BSD"))
        self.assertTrue(cl.allowed("0BSD OR MIT"))
        meta = {"packages": [{"name": "xarxa-driver", "version": "0.1.0", "license": "0BSD"},
                             {"name": "smoltcp", "version": "0.14.0", "license": "0BSD"}]}
        self.assertEqual(cl.findings(meta), [])


class BlobTests(unittest.TestCase):
    """The C6 radio libraries (owner decision 2026-12-11, #735): an exact recorded set, fail closed."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = os.path.join(self.tmp.name, "pkg")
        os.makedirs(os.path.join(root, "libs"))
        self.manifest_path = os.path.join(root, "Cargo.toml")
        open(self.manifest_path, "w").close()
        self.pp = os.path.join(root, "libs", "libpp.a")
        with open(self.pp, "wb") as fh:
            fh.write(b"!<arch>\npp")
        with open(os.path.join(root, "libs", "libbt.a"), "wb") as fh:
            fh.write(b"!<arch>\nbt")
        # a linker script named .a (esp-rom-sys) is not a binary
        with open(os.path.join(root, "libs", "librom.a"), "w") as fh:
            fh.write("INCLUDE rom.x\n")
        self.meta = {"packages": [{"name": "w", "version": "1", "manifest_path": self.manifest_path}]}
        self.h_pp = hashlib.sha256(b"!<arch>\npp").hexdigest()
        self.h_bt = hashlib.sha256(b"!<arch>\nbt").hexdigest()
        self.manifest = [
            {"crate": "w", "version": "1", "path": "libs/libpp.a", "sha256": self.h_pp, "shipped": True,
             "licence": "Apache-2.0", "upstream": "vendor"},
            {"crate": "w", "version": "1", "path": "libs/libbt.a", "sha256": self.h_bt, "shipped": False},
        ]

    def tearDown(self):
        self.tmp.cleanup()

    def test_the_recorded_set_passes_and_linker_scripts_are_not_binaries(self):
        found = cl.binaries(self.meta)
        self.assertEqual(set(found), {("w", "1", "libs/libpp.a"), ("w", "1", "libs/libbt.a")})
        self.assertEqual(cl.blob_findings(found, self.manifest, {"/out/libpp.a": self.h_pp}), [])

    def test_a_changed_new_or_missing_binary_fails(self):
        with open(self.pp, "ab") as fh:
            fh.write(b"x")
        with open(os.path.join(os.path.dirname(self.pp), "libnew.o"), "wb") as fh:
            fh.write(b"\x7fELF")
        os.remove(os.path.join(os.path.dirname(self.pp), "libbt.a"))
        bad = cl.blob_findings(cl.binaries(self.meta), self.manifest)
        self.assertEqual(len(bad), 3, bad)
        self.assertTrue(any("libpp.a: sha256" in b for b in bad))
        self.assertTrue(any("libnew.o: binary not in the manifest" in b for b in bad))
        self.assertTrue(any("libbt.a: in the manifest but not in the graph" in b for b in bad))

    def test_the_link_must_take_exactly_the_shipped_set(self):
        found = cl.binaries(self.meta)
        # an unshipped library linked, and the shipped one missing
        bad = cl.blob_findings(found, self.manifest, {"/out/libbt.a": self.h_bt})
        self.assertEqual(bad, [f"linked libbt.a ({self.h_bt}): not a shipped manifest entry",
                               "libs/libpp.a: recorded as shipped but not linked"])
        # a shipped entry needs its licence and upstream
        del self.manifest[0]["upstream"]
        self.assertIn("libs/libpp.a: shipped without a licence and an upstream record",
                      cl.blob_findings(found, self.manifest, {"/out/libpp.a": self.h_pp}))

    def test_a_test_build_links_its_own_entries_too_and_the_shipped_image_never_does(self):
        found = cl.binaries(self.meta)
        self.manifest[1] |= {"test_build": "ble", "licence": "Apache-2.0", "upstream": "vendor"}
        both = {"/out/libpp.a": self.h_pp, "/out/libbt.a": self.h_bt}
        self.assertEqual(cl.blob_findings(found, self.manifest, both, "ble"), [])
        self.assertEqual(cl.blob_findings(found, self.manifest, {"/out/libpp.a": self.h_pp}), [])
        refused = [f"linked libbt.a ({self.h_bt}): not a shipped manifest entry"]
        self.assertEqual(cl.blob_findings(found, self.manifest, both), refused)
        self.assertEqual(cl.blob_findings(found, self.manifest, both, "other"), refused)
        # the build that names the library must link it, and its record is as complete as a shipped one's
        self.assertEqual(cl.blob_findings(found, self.manifest, {"/out/libpp.a": self.h_pp}, "ble"),
                         ["libs/libbt.a: recorded as shipped but not linked"])
        del self.manifest[1]["licence"]
        self.assertEqual(cl.blob_findings(found, self.manifest),
                         ["libs/libbt.a: shipped without a licence and an upstream record"])

    def test_the_map_parser_skips_rust_archives(self):
        d = os.path.dirname(self.pp)
        text = (f"  40802720 46 2 {self.pp}(if_hecfg.o):(.wifi0iram.2)\n"
                f"  4200 4 1 {d}/libcompiler_builtins-1.rlib(x.o):(.text)\n")
        self.assertEqual(cl.linked_archives(text), {self.pp: self.h_pp})


if __name__ == "__main__":
    unittest.main()
