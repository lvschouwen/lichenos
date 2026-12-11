"""Host tests for gen_notices.py (#687): rendering, the SPDX fallback and the staleness check."""
import contextlib
import io
import os
import shutil
import tempfile
import unittest
from unittest import mock

import gen_notices as gn

APACHE = "Apache License\nVersion 2.0, January 2004\nTERMS AND CONDITIONS FOR USE\nbody"


def crate(name, version, lic="MIT OR Apache-2.0", files=None, images=("kernel",)):
    return {"name": name, "version": version, "license": lic, "authors": ["A B <a@example.org>"],
            "files": [("LICENSE-MIT", f"MIT text of {name}")] if files is None else files, "images": list(images)}


TREE = """lichen-kernel v0.1.0 (/ws/v3/kernel)
embedded-graphics v0.8.2
az v1.2.1
az v1.2.1 (*)
num-traits v0.2.19
lichen-gfx v0.1.0 (/ws/v3/gfx)
"""


class TreeTests(unittest.TestCase):
    def test_workspace_paths_dropped_and_duplicates_merged(self):
        self.assertEqual(gn.parse_tree(TREE), {("embedded-graphics", "0.8.2"), ("az", "1.2.1"),
                                               ("num-traits", "0.2.19")})

    def test_proc_macros_are_excluded_by_the_edge_filter(self):
        # cargo itself drops them (and their subtree) with `-e normal,no-proc-macro`; pin the argument.
        seen = []
        with mock.patch.object(gn, "run", lambda args, cwd: seen.append(args) or TREE):
            gn.linked(".", ["-p", "x"])
        self.assertIn("normal,no-proc-macro", seen[0])


class LicenceFileTests(unittest.TestCase):
    def pkg(self, files):
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, True)
        for name, text in files.items():
            with open(os.path.join(d, name), "w") as f:
                f.write(text)
        return {"manifest_path": os.path.join(d, "Cargo.toml")}

    def test_reads_licence_and_notice_files_only(self):
        got = gn.read_licences(self.pkg({"LICENSE-MIT": "m\r\n", "LICENSE-APACHE": "a", "NOTICE": "n",
                                         "README.md": "r", "Cargo.toml": "c"}))
        self.assertEqual(got, [("LICENSE-APACHE", "a"), ("LICENSE-MIT", "m"), ("NOTICE", "n")])

    def test_no_files_leads_to_the_fallback(self):
        self.assertEqual(gn.read_licences(self.pkg({"Cargo.toml": "c"})), [])


class RenderTests(unittest.TestCase):
    def test_deterministic_and_lists_every_crate(self):
        cs = [crate("a", "1.0.0"), crate("b", "2.0.0")]
        self.assertEqual(gn.render(cs), gn.render(cs))
        out = gn.render(cs)
        self.assertIn("a 1.0.0", out)
        self.assertIn("MIT text of b", out)

    def test_identical_texts_given_once(self):
        same = [("LICENSE-APACHE", APACHE)]
        out = gn.render([crate("a", "1", files=same), crate("b", "1", files=same)])
        self.assertEqual(out.count("TERMS AND CONDITIONS FOR USE"), 1)
        self.assertIn("same text as a 1", out)

    def test_mit_fallback_without_a_file(self):
        out = gn.render([crate("a", "1", "MIT", files=[])])
        self.assertIn("SPDX-MIT (generated)", out)
        self.assertIn("Copyright (c) A B", out)

    def test_apache_fallback_copies_the_canonical_text(self):
        cs = [crate("a", "1", files=[("LICENSE-APACHE", APACHE)]), crate("b", "1", "Apache-2.0", files=[])]
        self.assertIn("SPDX-Apache-2.0 (generated)", gn.render(cs))

    def test_isc_fallback_without_a_file(self):
        out = gn.render([crate("riscv", "0.15.0", "ISC", files=[])])
        self.assertIn("SPDX-ISC (generated)", out)
        self.assertIn("ISC License", out)
        self.assertIn("Copyright (c) A B", out)
        self.assertIn("Permission to use, copy, modify, and/or distribute this software", out)

    def test_0bsd_fallback_without_a_file(self):
        # owner decision 2026-12-11 (#735): xarxa-driver declares 0BSD and ships no licence file
        out = gn.render([crate("xarxa-driver", "0.1.0", "0BSD", files=[])])
        self.assertIn("SPDX-0BSD (generated)", out)
        self.assertIn("Zero-Clause BSD", out)

    def test_the_radio_libraries_section_lists_each_shipped_binary_with_its_texts(self):
        blobs = [{"crate": "esp-wifi-sys-esp32c6", "version": "0.3.0", "path": "libs/libpp.a", "sha256": "ab" * 32,
                  "licence": "Apache-2.0", "upstream": "Espressif esp32-wifi-lib"},
                 {"crate": "esp-wifi-sys-esp32c6", "version": "0.3.0", "path": "libs/libwpa_supplicant.a",
                  "sha256": "cd" * 32, "licence": "BSD-3-Clause AND Apache-2.0", "upstream": "ESP-IDF"}]
        out = gn.render([crate("a", "1", files=[("LICENSE-APACHE", APACHE)])], blobs)
        self.assertIn("ESPRESSIF ESP32-C6 RADIO LIBRARIES", out)
        self.assertIn("libpp.a  (Apache-2.0)", out)
        self.assertIn("sha256: " + "cd" * 32, out)
        self.assertIn("--- BSD-3-Clause (libwpa_supplicant.a)", out)
        self.assertEqual(out.count(APACHE), 2, "the crate's own text and the libraries' copy")
        self.assertNotIn("RADIO LIBRARIES", gn.render([crate("a", "1")]))

    def test_the_manifest_lists_only_shipped_binaries(self):
        shipped = gn.shipped_blobs()
        self.assertTrue(shipped and all(b["shipped"] for b in shipped))

    def test_no_fallback_for_other_licences(self):
        with self.assertRaises(ValueError):
            gn.render([crate("a", "1", "GPL-3.0-only", files=[])])


class StalenessTests(unittest.TestCase):
    def run_check(self, crates, committed):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "N.txt")
            if committed is not None:
                with open(path, "w") as f:
                    f.write(committed)
            with mock.patch.object(gn, "OUT", path), mock.patch.object(gn, "collect", lambda: crates), \
                    mock.patch.object(gn, "shipped_blobs", lambda: []), \
                    contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
                return gn.main(["gen_notices.py", "--check"])

    def test_current_file_passes(self):
        cs = [crate("a", "1.0.0")]
        self.assertEqual(self.run_check(cs, gn.render(cs)), 0)

    def test_a_changed_lock_fails(self):
        # The lock moved a crate from 1.0.0 to 1.0.1 and added another: the committed file no longer matches.
        old = gn.render([crate("a", "1.0.0")])
        self.assertEqual(self.run_check([crate("a", "1.0.1")], old), 1)
        self.assertEqual(self.run_check([crate("a", "1.0.0"), crate("c", "0.1.0")], old), 1)

    def test_missing_file_fails(self):
        self.assertEqual(self.run_check([crate("a", "1.0.0")], None), 1)


if __name__ == "__main__":
    unittest.main()
