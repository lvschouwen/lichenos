import os
import re
import subprocess
import sys
import tempfile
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
    pkg("lichen-orch", "orch", ws="orch"),
    pkg("fs-svc", "apps/fs-svc", deps=["lichen-abi", "lichen-fs"]),
]


class Plan(unittest.TestCase):
    def test_leaf_change_selects_dependents(self):
        p = ca.plan(["abi/src/lib.rs"], PKGS)
        self.assertEqual(p["affected"], ["fs-svc", "lichen-abi", "lichen-kcore", "lichen-kernel"])
        self.assertIn(["./build.sh", "qemu-virt"], p["commands"])

    def test_library_only_change_tests_it_and_builds_no_image(self):
        p = ca.plan(["fs/src/a.rs"], [x for x in PKGS if x["name"] != "fs-svc"])
        self.assertEqual(p["affected"], ["lichen-fs"])
        self.assertNotIn(["./build.sh", "qemu-virt"], p["commands"])
        self.assertTrue(any(c[:2] == ["cargo", "test"] for c in p["commands"]))
        self.assertIn(["tools/gate_clippy.sh", "lichen-fs"], p["commands"])

    def test_service_change_builds_its_profiles_then_lints_it(self):
        c = ca.plan(["apps/fs-svc/src/main.rs"], PKGS)["commands"]
        lint = c.index(["tools/gate_clippy.sh", "fs-svc"])
        for profile in ("sys-fs-bench", "sd-image"):
            self.assertLess(c.index(["./build.sh", "esp32p4", profile]), lint)
        self.assertNotIn(["./build.sh", "esp32p4", "sys-bench"], c)

    def test_cross_workspace_dependent_runs_its_own_check(self):
        p = ca.plan(["boot/boot-core/src/x.rs"], PKGS)
        self.assertIn(["./boot/check.sh"], p["commands"])
        self.assertIn(["./bench/check.sh"], p["commands"])

    def test_orch_change_runs_its_own_check_only(self):
        p = ca.plan(["orch/src/bench.rs"], PKGS)
        self.assertIn(["./orch/check.sh"], p["commands"])
        self.assertNotIn(["./bench/check.sh"], p["commands"])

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


def read(rel):
    with open(os.path.join(ca.ROOT, rel)) as f:
        return f.read()


class SharedWithTheGate(unittest.TestCase):
    def clippy_calls(self, *crates):
        """The cargo argument lines tools/gate_clippy.sh runs, with cargo replaced by an echo."""
        with tempfile.TemporaryDirectory() as d:
            stub = os.path.join(d, "cargo")
            with open(stub, "w") as f:
                f.write('#!/bin/sh\necho "$*"\n')
            os.chmod(stub, 0o755)
            env = dict(os.environ, PATH=d + os.pathsep + os.environ["PATH"])
            return subprocess.run([os.path.join(ca.ROOT, "tools/gate_clippy.sh"), *crates], env=env, check=True,
                                  capture_output=True, text=True).stdout.splitlines()

    def test_clippy_of_a_service_is_the_gates_lines_for_it(self):
        every, one = self.clippy_calls(), self.clippy_calls("fs-svc")
        self.assertEqual(len(one), 2)  # with benchfmt and without
        self.assertTrue(all("-p fs-svc" in line and line in every for line in one))
        self.assertTrue(all("riscv32imac" in line and "-D warnings" in line for line in one))
        self.assertEqual(self.clippy_calls("boot-core"), [])

    def steps(self):
        """{label: (labels it waits for, command)} of the plan check.sh really runs."""
        out = subprocess.run(["./check.sh", "--steps"], cwd=ca.ROOT, check=True, capture_output=True, text=True).stdout
        rows = [line.split("\t") for line in out.splitlines()]
        return {r[0]: (r[1].split(","), r[2]) for r in rows}

    def test_the_gate_runs_every_profile_suite_and_workspace(self):
        steps = self.steps()
        commands = [c for _, c in steps.values()]
        for profile, _ in ca.service_profiles():
            self.assertIn(f"./build.sh esp32p4 {profile} --linked", commands)
        # every profile build.sh knows, read from its case; `links` and `both`, `check` are sums of others
        body = read("build.sh").split("case ${2:-both} in", 1)[1].split("\n  esac", 1)[0]
        known = {p for line in re.findall(r"^    ([a-z0-9-]+(?: \| [a-z0-9-]+)*)\)", body, re.M) for p in line.split(" | ")}
        self.assertGreater(len(known), 20)
        for profile in known - {"links", "both", "check"}:
            self.assertIn(f"image-{profile}", steps)
            self.assertIn("links", steps[f"image-{profile}"][0])
        for ws in ca.WORKSPACES[1:]:
            self.assertIn(f"./{ws}/check.sh", commands)
        # clippy reads what every image leaves
        self.assertEqual(steps["clippy"][1], "tools/gate_clippy.sh")
        self.assertNotIn("cargo clippy", read("check.sh"))
        self.assertEqual({s for s in steps if s.startswith("image-")}, set(steps["clippy"][0]))

    def test_the_gate_runs_every_tool_test(self):
        """A test file nobody runs is no test."""
        commands = "\n".join(c for _, c in self.steps().values())
        for f in sorted(os.listdir(os.path.join(ca.ROOT, "tools", "tests"))):
            name, ext = os.path.splitext(f)
            if ext in (".sh", ".py") and name.endswith("_test"):
                self.assertIn(f"tools/tests/{f}", commands)

    def test_service_profiles_match_build_sh(self):
        linked = {}
        for name, body in re.findall(r"^    ([a-z0-9-]+)\)(.*?);;", read("build.sh"), re.M | re.S):
            services = set(re.findall(r"\bslink ([a-z]+-svc)\b", body))
            if services:
                linked[name] = services
        linked.pop("links")  # the shared links of all profiles, not a profile (#900)
        self.assertEqual(linked, dict(ca.service_profiles()))

    def test_host_tested_is_the_gates_list(self):
        line = re.search(r"^cargo test --locked -q (-p [^;]*) --target x86_64-unknown-linux-gnu;", self.steps()["host-tests"][1]).group(1)
        self.assertEqual(set(line.split()[1::2]), set(ca.HOST_TESTED))


if __name__ == "__main__":
    unittest.main()
