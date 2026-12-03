"""Host tests for gen_notices.py (#687): rendering, the SPDX fallback and the staleness check."""
import contextlib
import io
import os
import tempfile
import unittest
from unittest import mock

import gen_notices as gn

APACHE = "Apache License\nVersion 2.0, January 2004\nTERMS AND CONDITIONS FOR USE\nbody"


def crate(name, version, lic="MIT OR Apache-2.0", files=None, images=("kernel",)):
    return {"name": name, "version": version, "license": lic, "authors": ["A B <a@example.org>"],
            "files": [("LICENSE-MIT", f"MIT text of {name}")] if files is None else files, "images": list(images)}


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
