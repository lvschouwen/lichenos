"""Host tests for check_licences.py: SPDX evaluation."""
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
                      "BSD-3-Clause", "0BSD", "Unlicense", "LicenseRef-Proprietary", "isc", "ISC-like"):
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


if __name__ == "__main__":
    unittest.main()
