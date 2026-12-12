"""#872: only the net service's table entry may hold `cap::TIME_SET`, the right to set the badge's wall clock. The sync lives
in net-svc (it already holds the network stack); a second holder would be a second process that can move the clock. This
scans every manifest in the tree (system apps' build.rs, core apps, the SDK's example apps) for a `caps:` line that names it.
The SD ceiling already keeps an SD app from holding it (`abi::manifest`); this keeps a system image from taking it quietly."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
HOLDERS = {"apps/net-svc/build.rs"}
SKIP = ("/target/", "/tools/", "/docs/", "/orchestration/")


def manifest_files():
    for pat in ("apps/*/build.rs", "apps/*/src/**/*.rs", "coreapps/*/src/**/*.rs", "sdk/examples/src/**/*.rs"):
        for p in ROOT.glob(pat):
            rel = "/" + p.relative_to(ROOT).as_posix()
            if not any(s in rel for s in SKIP):
                yield p


class TimeSetHolders(unittest.TestCase):
    def test_only_net_svc_names_time_set_in_a_manifest(self):
        found = set()
        for p in manifest_files():
            text = p.read_text(errors="replace")
            # a `caps:` field whose expression (up to the end of the statement's line group) names TIME_SET
            for m in re.finditer(r"\bcaps\s*:\s*([^,;]*?TIME_SET[^,;]*)", text):
                found.add(p.relative_to(ROOT).as_posix())
        self.assertEqual(found, HOLDERS)

    def test_the_scan_sees_the_real_holder(self):
        text = (ROOT / "apps/net-svc/build.rs").read_text()
        self.assertRegex(text, r"caps\s*:\s*lichen_abi::manifest::cap::TIME_SET")


if __name__ == "__main__":
    unittest.main()
