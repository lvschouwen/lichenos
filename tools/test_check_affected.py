import json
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

    def test_docs_only_runs_nothing(self):
        p = ca.plan(["docs/a.md"], PKGS)
        self.assertEqual(p["commands"], [])
        self.assertIn("nothing to run", p["notes"][0])

    def test_infra_says_full_gate(self):
        for f in ("build.sh", "tools/app_ld_flags.sh"):  # the flags of every image of the P4 (#976)
            self.assertTrue(os.path.exists(os.path.join(ca.ROOT, f)))
            self.assertTrue(any("--full" in n for n in ca.plan([f], PKGS)["notes"]), f)

    def test_tools_python_runs_unittests(self):
        p = ca.plan(["tools/check_image.py"], PKGS)
        self.assertTrue(any("unittest" in c for c in p["commands"]))

    def test_a_kernel_or_kcore_source_checks_the_hot_functions(self):
        self.assertTrue(os.path.exists(os.path.join(ca.ROOT, ca.HOT_TEST[-1])))
        for f in ("kernel/src/sched.rs", "kcore/src/ipc.rs"):
            self.assertIn(ca.HOT_TEST, ca.plan([f], PKGS)["commands"], f)
            both = ca.plan([f, "tools/check_image.py"], PKGS)["commands"]  # every test of tools/ runs, this one too
            self.assertNotIn(ca.HOT_TEST, both)
            self.assertTrue(any("discover" in c for c in both))
        self.assertNotIn(ca.HOT_TEST, ca.plan(["abi/src/lib.rs", "kernel/build.rs"], PKGS)["commands"])

    def test_the_images_it_builds_are_checked_after_the_build(self):
        c = ca.plan(["kernel/src/main.rs"], PKGS)["commands"]
        self.assertEqual(len(ca.IMAGE_CHECKS), 8)
        for check in ca.IMAGE_CHECKS:
            self.assertLess(c.index(["./build.sh", "esp32p4"]), c.index(check))
        self.assertFalse(any(check in ca.plan(["bench/src/a.rs"], PKGS)["commands"] for check in ca.IMAGE_CHECKS))

    def test_littlefs_change_runs_its_tests_and_its_users(self):
        fs = pkg("lichen-fs", "fs", deps=["littlefs"])
        pkgs = [p for p in PKGS if p["name"] != "lichen-fs"] + [fs, pkg("littlefs", "third_party/littlefs", ws="third_party/littlefs")]
        p = ca.plan(["third_party/littlefs/src/dir.rs"], pkgs)
        self.assertIn(ca.LITTLEFS, p["commands"])
        self.assertEqual(p["affected"], ["fs-svc", "lichen-fs", "littlefs"])
        self.assertNotIn(ca.LITTLEFS, ca.plan(["fs/src/a.rs"], pkgs)["commands"])
        self.assertIn("littlefs", {x["name"] for x in ca.load_workspaces()})

    def test_the_stack_check_follows_the_images_it_reads(self):
        stack = ["python3", "-I", "tools/image_stack.py", "bundle"]
        links = ["./build.sh", "esp32p4", "links"]
        pkgs = PKGS + [pkg("lichen-files", "coreapps/files", ws="coreapps")]
        c = ca.plan(["apps/fs-svc/src/main.rs"], pkgs)["commands"]
        self.assertLess(c.index(["./build.sh", "esp32p4"]), c.index(stack))
        for f in ("coreapps/files/src/a.rs", "tools/image_stack.toml", "tools/stack_depth.py", "apps/sys.ld.in",
                  "coreapps/Cargo.toml", "coreapps/Cargo.lock", "coreapps/.cargo/config.toml", "tools/app_ld_flags.sh",
                  "sdk/Cargo.toml", "sdk/Cargo.lock"):
            c = ca.plan([f], pkgs)["commands"]
            self.assertLess(c.index(links), c.index(stack), f)
            self.assertEqual(["./boot/check.sh"] in c, f == "tools/stack_depth.py", f)  # the stage's check uses the parser
        self.assertNotIn(stack, ca.plan(["boot/boot-core/src/x.rs"], pkgs)["commands"])

    def test_the_stack_of_the_examples_is_checked_with_the_sdk_and_with_the_tool(self):
        examples = ["python3", "-I", "tools/image_stack.py", "examples"]
        for f in ("sdk/examples/src/bin/hello.rs", "sdk/examples/Cargo.lock", "sdk/examples/.cargo/config.toml", "sdk/Cargo.toml",
                  "sdk/Cargo.lock", "sdk/check.sh"):
            c = ca.plan([f], PKGS)["commands"]
            self.assertLess(c.index(["./sdk/check.sh"]), c.index(examples), f)
        for f in ("tools/image_stack.py", "tools/image_stack.toml", "tools/stack_depth.py"):
            c = ca.plan([f], PKGS)["commands"]
            self.assertLess(c.index(ca.BUILD_EXAMPLES), c.index(examples), f)
        self.assertNotIn(examples, ca.plan(["apps/sys.ld.in"], PKGS)["commands"])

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

    def test_the_image_checks_carry_the_gates_flags(self):
        gate = read("check.sh")
        self.assertIn(" ".join(ca.IMAGE_CHECKS[0]) + "\n", gate)  # prod's slot image, the whole line
        ram_run = re.search(r"^  ram_run=\((.*)\)$", gate, re.M)[1].split()
        for check in ca.IMAGE_CHECKS[1:4]:
            self.assertEqual(check[3], "--ram-run")
            self.assertIn(os.path.basename(check[4])[: -len(".elf")], ram_run)

    def steps(self):
        """{label: (labels it waits for, command)} of the plan check.sh really runs."""
        out = subprocess.run(["./check.sh", "--steps"], cwd=ca.ROOT, check=True, capture_output=True, text=True).stdout
        rows = [line.split("\t") for line in out.splitlines()]
        return {r[0]: (r[1].split(","), r[2]) for r in rows}

    # Every step that is neither an image nor a file of tools/tests, with its exact command. A step leaves the gate only
    # by an edit here, where a reviewer sees it.
    PINNED = {
        "python-tests": 'python3 -I -m unittest discover -s tools -p "test_*.py"',
        "gate-select": "python3 -I tools/gate/test_select.py",
        "review-records": "python3 -I orchestration/tools/test_records.py",
        "links": "./build.sh esp32p4 links",
        "image-qemu": "./build.sh qemu-virt",
        "probe-perf": "./probe-perf/check.sh",
        "littlefs": "cargo test --locked -q --manifest-path third_party/littlefs/Cargo.toml"
                    " --target x86_64-unknown-linux-gnu --target-dir target/littlefs",
        "clippy": "tools/gate_clippy.sh",
        "probe-p4": "LICHEN_PROBE_ID=check cargo build --locked -q --release -p lichen-probe-p4"
                    " --target riscv32imac-unknown-none-elf --target-dir target/probe-p4",
        "probe-psram": "LICHEN_PSRAM_STAGE=all cargo build --locked -q --release -p lichen-probe-psram"
                       " --target riscv32imac-unknown-none-elf --target-dir target/probe-psram",
        **{f"probe-low-{m}": f"LICHEN_PROBE_LOW_MODE={m} cargo build --locked -q --release -p lichen-probe-low"
                             f" --target riscv32imac-unknown-none-elf --target-dir target/probe-low-{m}"
           for m in ("load", "arm", "verify")},
    }

    # gate_gitdir_test.sh: every suite in both git environments, plus what follows them. Dropping a suite from its table
    # fails here; adding one is an edit of this list.
    GITDIR_SUITES = ("gate_hook_e2e_test", "gate_prepush_test", "gate_dirty_test", "guard_agent_test", "v3_load_ram_test",
                     "test_records", "gate_override_test", "gate_legacy_stamp_test", "load_ram_run_test", "test_select")
    GITDIR_PARTS = [f"{s}.{m}" for s in GITDIR_SUITES for m in ("hookenv", "slotenv")] + ["rest"]

    def test_gitdir_parts_are_all_suites_in_both_modes_and_the_rest(self):
        out = subprocess.run(["bash", "tools/tests/gate_gitdir_test.sh", "--list"], cwd=ca.ROOT, check=True,
                             capture_output=True, text=True).stdout.split()
        self.assertEqual(len(out), 21)
        self.assertEqual(sorted(out), sorted(self.GITDIR_PARTS))
        self.assertEqual(len(set(out)), len(out))
        steps = self.steps()
        for p in out:
            self.assertEqual(steps[f"gitdir-{p}"][0], ["-"])
        self.assertNotIn("gate_gitdir_test", steps)  # only its parts run, never the whole file again
        bad = subprocess.run(["bash", "tools/tests/gate_gitdir_test.sh", "no.such.part"], cwd=ca.ROOT, capture_output=True)
        self.assertNotEqual(bad.returncode, 0)

    def test_the_gate_fails_when_the_gitdir_list_does(self):
        # a --list that fails or prints nothing must stop check.sh, not drop the steps (a failure inside $(...) of a
        # for does not trip set -e, so check.sh reads the list in an assignment of its own)
        src = read("check.sh")
        self.assertRegex(src, r'(?m)^GITDIR_PARTS=\$\(bash tools/tests/gate_gitdir_test\.sh --list\)$')
        self.assertRegex(src, r'(?m)^\[ -n "\$GITDIR_PARTS" \] \|\| \{')

    def test_the_gate_runs_exactly_its_steps(self):
        steps = self.steps()
        want = dict(self.PINNED)
        want.update({ws: f"./{ws}/check.sh" for ws in ca.WORKSPACES[1:]})
        # every profile build.sh knows, read from its case; `links`, `both` and `check` are sums of others
        body = read("build.sh").split("case ${2:-both} in", 1)[1].split("\n  esac", 1)[0]
        known = {p for line in re.findall(r"^    ([a-z0-9-]+(?: \| [a-z0-9-]+)*)\)", body, re.M) for p in line.split(" | ")}
        self.assertGreater(len(known), 20)
        self.assertLessEqual({p for p, _ in ca.service_profiles()}, known)
        wifi = f"LICHEN_WIFI_FILE={ca.ROOT}/tools/tests/wifi-gate-dummy "
        man = f"LICHEN_C6_MANIFEST={ca.ROOT}/tools/tests/c6-gate-manifest "
        for p in known - {"links", "both", "check"}:
            pre = (wifi if p in ("wifi-bench", "sys-dev-net", "sys-dev-bt") else "") + \
                (man if p in ("sys-dev-prod", "sys-dev-net", "sys-dev-bt") else "")
            want[f"image-{p}"] = pre + f"./build.sh esp32p4 {p} --linked"
        # a test file nobody runs is no test
        for f in os.listdir(os.path.join(ca.ROOT, "tools", "tests")):
            name, ext = os.path.splitext(f)
            if name.endswith("_test") and ext in (".sh", ".py") and name != "gate_gitdir_test":
                want[name] = ("bash" if ext == ".sh" else "python3 -I") + f" tools/tests/{f}"
        # gate_gitdir_test runs as one step per part (#865), pinned below
        want.update({f"gitdir-{p}": f"bash tools/tests/gate_gitdir_test.sh {p}" for p in self.GITDIR_PARTS})
        have = {label: command for label, (_, command) in steps.items()}
        for label in ("host-tests", "miri"):
            self.assertIn("cargo", have.pop(label))  # judged below and by its own skip note
        self.assertEqual(have, want)

    def test_the_gate_waits_where_it_must(self):
        waits = {label: set(after) for label, (after, _) in self.steps().items() if after != ["-"]}
        images = {s for s in self.steps() if s.startswith("image-")}
        want = {s: {"links"} for s in images - {"image-qemu"}}
        want.update({"c6": {"boot"}, "coreapps": {"sdk"}, "clippy": images})
        self.assertEqual(waits, want)

    def test_the_plan_is_what_check_sh_runs(self):
        self.assertRegex(read("check.sh"), r"(?m)^set -euo pipefail$")
        self.assertRegex(read("check.sh"), r"(?m)^gate_steps \| python3 -I tools/par\.py$")
        self.assertNotIn("cargo clippy", read("check.sh"))

    def test_every_guard_runs_in_the_second_block(self):
        """#920: the guards on the finished images run as a second par.py block; a guard function nobody lists never runs."""
        src = read("check.sh")
        self.assertRegex(src, r"(?m)^guard_steps \| python3 -I tools/par\.py -j \"\$\(nproc\)\"$")
        funcs = set(re.findall(r"(?m)^(guard_[a-z0-9_]+)\(\) \{", src)) - {"guard_steps"}
        body = src.split("guard_steps() {", 1)[1].split("\n}", 1)[0]
        listed = set(re.findall(r"(guard_[a-z0-9_]+)$", body, re.M))
        self.assertEqual(funcs, listed)
        self.assertGreater(len(funcs), 25)

    def test_service_profiles_match_build_sh(self):
        linked = {}
        for name, body in re.findall(r"^    ([a-z0-9-]+)\)(.*?);;", read("build.sh"), re.M | re.S):
            services = set(re.findall(r"\bslink ([a-z]+-svc)\b", body))
            for names in re.findall(r"^ *shared (.*)$", body, re.M):
                services |= {n for n in names.split() if n.endswith("-svc")}
            if services:
                linked[name] = services
        self.assertEqual(linked, dict(ca.service_profiles()))

    def test_host_tested_is_the_gates_list(self):
        first, second, third = [c.strip() for c in self.steps()["host-tests"][1].split(";")]
        host = " --target x86_64-unknown-linux-gnu"
        crates = re.fullmatch(r"cargo test --locked -q (-p .*)" + host, first).group(1)
        self.assertEqual(set(crates.split()[1::2]), set(ca.HOST_TESTED))
        self.assertEqual(second, "cargo test --locked -q -p lichen-platform-esp32p4 --features bench-experiments,probe-622" + host)
        self.assertEqual(third.split(), ca.LINK_BT)

    # #969: root workspace members (path dependencies are members too) whose tests another script of the gate runs
    OWN_CHECK = {"lichen-perflab": "probe-perf/check.sh", "lichen-appmgr": "coreapps/check.sh",
                 "lichen-home": "coreapps/check.sh", "lichen-sdk": "sdk/check.sh"}

    def metadata(self, workspace="."):
        out = subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"],
                             cwd=os.path.join(ca.ROOT, workspace), check=True, capture_output=True, text=True).stdout
        return json.loads(out)

    def members_with_tests(self, workspace="."):
        """Members of a workspace (from cargo metadata) with a test target of their own or a #[test] in their sources."""
        found = set()
        for p in self.metadata(workspace)["packages"]:
            d = os.path.dirname(p["manifest_path"])
            if any("test" in t["kind"] for t in p["targets"]):
                found.add(p["name"])
            for top, dirs, files in os.walk(d):
                dirs[:] = [x for x in dirs if x != "target"]
                for f in files:
                    if f.endswith(".rs") and re.search(r"(?m)^\s*#\[test\]", read(os.path.join(top, f))):
                        found.add(p["name"])
        return found

    def test_every_member_with_tests_is_run_by_the_gate(self):
        steps = self.steps()
        listed = set(re.findall(r"-p (\S+)", steps["host-tests"][1]))
        members = self.members_with_tests()
        self.assertIn("lichen-kcore", members)  # the scan finds tests at all
        self.assertEqual(sorted(members - listed - set(self.OWN_CHECK)), [], "tests that no script of the gate runs")
        commands = [command for _, command in steps.values()]
        for crate, script in self.OWN_CHECK.items():
            self.assertIn(f"./{script}", commands, f"the gate does not call {script}")
            self.assertRegex(read(script), rf"-p {re.escape(crate)}(\s|$)", f"{script} does not name {crate}")
            tests = [line for line in read(script).splitlines() if line.lstrip().startswith("cargo test ")]
            named = any(crate in re.findall(r"-p (\S+)", line) for line in tests)
            if not named:  # a `cargo test` without -p runs the default members of the script's workspace
                meta = self.metadata(os.path.dirname(script))
                default = {p["name"] for p in meta["packages"] if p["id"] in meta["workspace_default_members"]}
                named = crate in default and any(" -p " not in line for line in tests)
            self.assertTrue(named, f"{script} does not test {crate}")

    def workspaces(self):
        """Every directory of the repository whose Cargo.toml opens a workspace."""
        files = subprocess.run(["git", "ls-files", "Cargo.toml", "**/Cargo.toml"], cwd=ca.ROOT, check=True,
                               capture_output=True, text=True).stdout.split()
        return {os.path.dirname(f) or "." for f in files if re.search(r"(?m)^\[workspace\]", read(f))}

    def test_every_other_workspace_has_its_tests_run_too(self):
        """#969: a crate outside the root workspace (c6, coreapps, a vendored one) that no script of the gate tests."""
        steps = self.steps()
        self.assertLessEqual({"c6", "coreapps", "third_party/littlefs"}, self.workspaces())
        for ws in sorted(self.workspaces() - {"."}):
            crates = self.members_with_tests(ws)
            if not crates:
                continue
            if any(f"--manifest-path {ws}/Cargo.toml" in c and "cargo test" in c for _, c in steps.values()):
                self.assertEqual(len(crates), 1, ws)  # a run without -p: the one package of its workspace
                continue
            self.assertIn(f"./{ws}/check.sh", [c for _, c in steps.values()], f"nothing in the gate tests {ws}")
            lines = [x for x in read(f"{ws}/check.sh").splitlines() if x.lstrip().startswith("cargo test ")]
            tested = {c for x in lines for c in re.findall(r"-p (\S+)", x)}
            if any(" -p " not in x for x in lines):  # the default members
                meta = self.metadata(ws)
                tested |= {p["name"] for p in meta["packages"] if p["id"] in meta["workspace_default_members"]}
            self.assertEqual(sorted(crates - tested), [], f"tests that {ws}/check.sh does not run")

    def test_host_clippy_lints_what_is_host_tested(self):
        loop = re.search(r"(?m)^for c in (.*); do\n  if want", read("tools/gate_clippy.sh")).group(1)
        # the platform crate has lines of its own (two feature sets and the target build)
        self.assertEqual(set(loop.split()) | {"lichen-platform-esp32p4"}, set(ca.HOST_TESTED))

    def test_ci_runner_tests_what_the_gate_tests(self):
        src = read("tools/ci/run.sh")
        tiers = re.search(r"(?m)^ALL=\((.*)\)$", src).group(1).split()
        tested = set()
        for tier in tiers:
            body = re.search(rf"(?m)^t_{tier.replace('-', '_')}\(\) \{{(.*)$", src)
            self.assertIsNotNone(body, f"tier {tier} has no function")
            tested |= set(re.findall(r"-p (\S+)", body.group(1)))
        self.assertEqual(sorted(set(ca.HOST_TESTED) - tested), [])


if __name__ == "__main__":
    unittest.main()
