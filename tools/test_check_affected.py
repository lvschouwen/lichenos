import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_affected as ca  # noqa: E402


def pkg(name, d, ws=".", deps=()):
    return {"name": name, "dir": d, "ws": ws, "deps": set(deps)}


PKGS = [
    pkg("lichen-abi", "abi"),
    pkg("lichen-kcore", "kcore", deps=["lichen-abi"]),
    pkg("lichen-fs", "fs"),
    pkg("lichen-kernel", "kernel", deps=["lichen-kcore", "lichen-abi"]),
    pkg("boot-core", "boot/boot-core", ws="boot"),
    pkg("lichen-bench", "bench", ws="bench", deps=["boot-core"]),
]


class Plan(unittest.TestCase):
    def test_leaf_change_selects_dependents(self):
        p = ca.plan(["abi/src/lib.rs"], PKGS)
        self.assertEqual(p["affected"], ["lichen-abi", "lichen-kcore", "lichen-kernel"])
        self.assertIn(["./build.sh", "qemu-virt"], p["commands"])

    def test_fs_only_tests_fs_and_builds_no_image(self):
        p = ca.plan(["fs/src/a.rs"], PKGS)
        self.assertEqual(p["affected"], ["lichen-fs"])
        self.assertNotIn(["./build.sh", "qemu-virt"], p["commands"])
        self.assertTrue(any(c[:2] == ["cargo", "test"] for c in p["commands"]))

    def test_cross_workspace_dependent_runs_its_own_check(self):
        p = ca.plan(["boot/boot-core/src/x.rs"], PKGS)
        self.assertIn(["./boot/check.sh"], p["commands"])
        self.assertIn(["./bench/check.sh"], p["commands"])

    def test_docs_only_runs_nothing(self):
        p = ca.plan(["docs/a.md"], PKGS)
        self.assertEqual(p["commands"], [])
        self.assertIn("nothing to run", p["notes"][0])

    def test_infra_says_full_gate(self):
        p = ca.plan(["build.sh"], PKGS)
        self.assertTrue(any("--full" in n for n in p["notes"]))

    def test_tools_python_runs_unittests(self):
        p = ca.plan(["tools/check_image.py"], PKGS)
        self.assertTrue(any("unittest" in c for c in p["commands"]))

    def test_owner_is_longest_prefix(self):
        self.assertEqual(ca.owner("boot/boot-core/src/a.rs", PKGS)["name"], "boot-core")
        self.assertIsNone(ca.owner("tools/x.py", PKGS))


if __name__ == "__main__":
    unittest.main()
