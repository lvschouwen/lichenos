#!/usr/bin/env python3
"""Tests for select.py (#666). Run: python3 -I tools/gate/test_select.py (select.py shadows the stdlib name, so
it is loaded by path; -m unittest would need the cwd on sys.path, which -I removes)."""
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest

# A pre-push hook exports GIT_DIR and friends, and `git -C` does not override them: without this the tests would
# rewrite the repository that is being pushed (#671). Cleared for this process and everything it spawns.
for _v in list(os.environ):
    if _v in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
              "GIT_COMMON_DIR", "GIT_PREFIX", "GIT_QUARANTINE_PATH", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT") \
            or _v.startswith(("GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_")):
        del os.environ[_v]

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("gate_select", os.path.join(HERE, "select.py"))
gs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gs)


class Repo:
    def __init__(self, tmp):
        self.d = tmp
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "t@example.invalid")
        self.git("config", "user.name", "t")
        self.write("README.md", "x\n")
        self.commit("base")

    def git(self, *a):
        return subprocess.run(["git", "-C", self.d, *a], check=True, capture_output=True, text=True).stdout.strip()

    def write(self, path, text="x\n"):
        full = os.path.join(self.d, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(text)

    def commit(self, msg):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", msg)
        return self.git("rev-parse", "HEAD")

    def sel(self, base, sha="HEAD"):
        return gs.select(self.d, base, self.git("rev-parse", sha))


ALL = ["docs", "rust"]


class SelectTest(unittest.TestCase):
    def setUp(self):
        self._t = tempfile.TemporaryDirectory()
        self.r = Repo(self._t.name)
        self.base = self.r.git("rev-parse", "HEAD")

    def tearDown(self):
        self._t.cleanup()

    def gates(self, *paths):
        for p in paths:
            self.r.write(p)
        self.r.commit("c")
        return self.r.sel(self.base)["gates"]

    def test_docs_only(self):
        self.assertEqual(self.gates("docs/a.txt", "NOTES.md", ".claude/rules/x.md"), ["docs"])

    def test_rust_trees(self):
        for p in ("kernel/src/a.rs", "boot/main.rs", "Cargo.toml", "NOTICE", "LICENSE", "coreapps/home/src/main.rs", "sdk/lichen-sdk/src/a.rs", "probe-p4/src/a.rs", "orch/src/a.rs"):
            with self.subTest(p):
                self.assertEqual(gs.classify(p), (["rust"], "rust"))

    def test_v3_prefix_and_legacy_paths_route_to_rust(self):
        # a base that predates the lift still has v3/; deleted legacy trees must not select nothing (#776)
        for p in ("v3/kernel/src/a.rs", "firmware/main/a.c", "c6/b.c", "host_tests/t.c", "sdapps/x/y.c", "shared/lora/a.c",
                  "meshcore", "third_party/x/y.c", "dependencies.lock", "sdkconfig.defaults"):
            with self.subTest(p):
                self.assertEqual(gs.classify(p)[0], ["rust"], p)
        self.assertEqual(self.gates("firmware/a.c", "v3/b.rs"), ["rust"])

    def test_mixed_in_fixed_order(self):
        self.assertEqual(self.gates("firmware/a.c", "kernel/b.rs", "docs/c.md"), ALL)

    def test_infra_is_all(self):
        for p in ("tools/x.sh", "tools/gate/select.py", ".claude/hooks/g.sh", ".claude/settings.json",
                  ".claude/agent-wt.conf", ".gitignore", ".gitmodules", "orchestration/tools/m.sh", "check.sh", "build.sh"):
            with self.subTest(p):
                self.assertEqual(gs.classify(p), (ALL, "infra"))

    def test_unknown_is_all(self):
        self.assertEqual(self.gates("Makefile.weird"), ALL)

    def test_no_gate_dropped_for_a_missing_entry_point(self):
        # the old selector dropped gates whose entry point was absent; that was fail-open (#776)
        self.assertFalse(hasattr(gs, "available_gates"))
        self.assertEqual(self.gates("tools/x.sh"), ALL)  # this repo has no check.sh, the gate itself fails closed

    def test_md_inside_code_tree_builds(self):
        self.assertEqual(self.gates("kernel/README.md"), ALL)

    def test_skill_scripts_are_infra_markdown_is_docs(self):
        self.assertEqual(gs.classify(".claude/skills/x/run.sh"), (ALL, "infra"))
        self.assertEqual(gs.classify(".claude/skills/x/SKILL.md"), (["docs"], "policy"))
        for p in (".claude/agents/x.json", ".claude/rules/x.sh", ".claude/docs/x.py"):
            self.assertEqual(gs.classify(p), (ALL, "infra"), p)
        self.assertEqual(gs.classify(".claude/agents/x.md"), (["docs"], "policy"))  # frontmatter is policy, reviewed
        self.assertEqual(gs.classify(".claude/rules/x.md"), (["docs"], "policy"))  # loaded by agents (#691)

    def test_agent_loaded_markdown_is_policy_not_docs(self):
        for p in ("CLAUDE.md", "orchestration/CLAUDE.md", "docs/sub/CLAUDE.md", ".claude/rules/build-gates.md",
                  ".claude/commands/x.md", ".claude/docs/issues.md"):
            self.assertEqual(gs.classify(p), (["docs"], "policy"), p)
        self.assertEqual(gs.classify("docs/abi.md"), (["docs"], "docs"))
        self.assertEqual(gs.classify("README.md"), (["docs"], "docs"))

    def test_submodule_bump_counts_despite_ignore_config(self):
        with tempfile.TemporaryDirectory() as t:
            sub = os.path.join(t, "sub")
            os.makedirs(sub)
            Repo(sub)
            self.r.git("-c", "protocol.file.allow=always", "submodule", "add", "-q", sub, "meshcore")
            mid = self.r.commit("add sub")
            subprocess.run(["git", "-C", sub, "commit", "-q", "--allow-empty", "-m", "n"], check=True)
            self.r.git("-C", "meshcore", "-c", "protocol.file.allow=always", "pull", "-q", "origin", "main")
            self.r.git("config", "submodule.meshcore.ignore", "all")
            self.r.git("config", "diff.ignoreSubmodules", "all")
            self.r.commit("bump")
            self.assertIn("meshcore", self.r.sel(mid)["paths"])
            self.assertIn("rust", self.r.sel(mid)["gates"])

    def test_delete_counts(self):
        self.r.write("firmware/a.c")
        mid = self.r.commit("add")
        self.r.git("rm", "-q", "firmware/a.c")
        self.r.commit("rm")
        self.assertEqual(self.r.sel(mid)["gates"], ["rust"])

    def test_rename_counts_both_sides(self):
        self.r.write("v3/a.rs", "same content\n" * 20)
        mid = self.r.commit("add")
        os.makedirs(os.path.join(self.r.d, "kernel"), exist_ok=True)
        self.r.git("mv", "v3/a.rs", "kernel/a.rs")
        self.r.commit("mv")
        res = self.r.sel(mid)
        self.assertEqual(res["gates"], ["rust"])
        self.assertEqual(set(res["paths"]), {"v3/a.rs", "kernel/a.rs"})

    def test_later_commit_reverts_path(self):
        self.r.write("firmware/a.c")
        self.r.commit("add")
        self.r.git("rm", "-q", "firmware/a.c")
        self.r.commit("revert")
        self.r.write("docs/x.md")
        self.r.commit("docs")
        # net diff is docs only; the range still touched firmware/
        self.assertEqual(self.r.git("diff", "--name-only", self.base, "HEAD"), "docs/x.md")
        self.assertEqual(self.r.sel(self.base)["gates"], ALL)

    def test_merge_commit_files(self):
        self.r.git("checkout", "-q", "-b", "side")
        self.r.write("kernel/a.rs")
        self.r.commit("side")
        self.r.git("checkout", "-q", "main")
        self.r.write("docs/m.md")
        self.r.commit("main")
        self.r.git("merge", "-q", "--no-ff", "-m", "merge", "side")
        self.assertEqual(self.r.sel(self.base)["gates"], ALL)

    def test_invalid_bases_select_all(self):
        self.r.write("docs/a.md")
        self.r.commit("c")
        for b in ("", "0" * 40, "deadbeef" * 5, "not-a-sha", None):
            with self.subTest(b):
                res = self.r.sel(b)
                self.assertEqual(res["gates"], ALL)
                self.assertIsNone(res["base"])

    def test_empty_range_selects_nothing(self):
        self.assertEqual(self.r.sel(self.base)["gates"], [])


class ScanTest(unittest.TestCase):
    def test_line_hits(self):
        self.assertEqual([k for k, _ in gs.scan_line("host 10.1.2.3 and 192.168.0.9")], ["ipv4", "ipv4"])
        self.assertEqual([k for k, _ in gs.scan_line("mac aa:bb:cc:dd:ee:ff")], ["mac"])
        self.assertEqual([k for k, _ in gs.scan_line("see printer.local or nas.home.arpa")], ["host", "host"])

    def test_line_clean(self):
        for line in ("127.0.0.1 and 0.0.0.0 and 255.255.255.0", "203.0.113.7", "version 1.2.3", "esp-idf 6.1.0.0.1",
                     "a:b:c:d:e:f", "file.locale"):
            with self.subTest(line):
                self.assertEqual(gs.scan_line(line), [])

    def test_scan_only_added_doc_lines(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            base = r.git("rev-parse", "HEAD")
            r.write("docs/a.md", "gateway 10.0.0.1\n")
            r.write("firmware/a.c", "// 10.0.0.2\n")
            r.write("docs/b.md", "example 10.0.0.3 gate-ok\n")
            r.commit("c")
            hits = gs.scan(t, base, r.git("rev-parse", "HEAD"))
            self.assertEqual([(p, v) for p, _, v in hits], [("docs/a.md", "10.0.0.1")])
            # removed again in the next commit: only that commit's range is clean, the history is not
            r.write("docs/a.md", "clean\n")
            r.commit("c2")
            tip = r.git("rev-parse", "HEAD")
            self.assertEqual(gs.scan(t, r.git("rev-parse", "HEAD~1"), tip), [])
            self.assertEqual([(p, v) for p, _, v in gs.scan(t, base, tip)], [("docs/a.md", "10.0.0.1")])

    def test_added_then_reverted_in_range_is_caught(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            base = r.git("rev-parse", "HEAD")
            r.write("docs/a.md", "host 10.9.8.7\n")
            r.commit("add")
            r.git("rm", "-q", "docs/a.md")
            r.commit("remove")
            self.assertEqual(r.git("diff", "--name-only", base, "HEAD"), "")
            self.assertEqual([v for _, _, v in gs.scan(t, base, r.git("rev-parse", "HEAD"))], ["10.9.8.7"])

    def test_header_lookalike_line_does_not_hide_later_lines(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            base = r.git("rev-parse", "HEAD")
            r.write("docs/a.md", "++ 10.1.2.3\nsecond 10.4.5.6\n")
            r.commit("c")
            vals = [v for _, _, v in gs.scan(t, base, r.git("rev-parse", "HEAD"))]
            self.assertEqual(vals, ["10.1.2.3", "10.4.5.6"])

    def test_non_ascii_path_is_scanned(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            base = r.git("rev-parse", "HEAD")
            r.write("docs/n\u00f6te \"x\".md", "gw 10.2.3.4\n")
            r.commit("c")
            hits = gs.scan(t, base, r.git("rev-parse", "HEAD"))
            self.assertEqual([(p, v) for p, _, v in hits], [("docs/n\u00f6te \"x\".md", "10.2.3.4")])

    def test_gitattributes_cannot_hide_lines(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            r.write(".gitattributes", "*.md binary\n*.txt diff=hide\n")
            r.git("config", "diff.hide.textconv", "true")  # a textconv that prints nothing
            r.write("docs/w.txt", "seed\n")  # not docs-class by extension, but docs/** is
            base = r.commit("attrs")
            r.write("docs/a.md", "host 10.7.7.7\n")
            r.write("docs/b.txt", "host 10.8.8.8\n")
            r.commit("c")
            vals = sorted(v for _, _, v in gs.scan(t, base, r.git("rev-parse", "HEAD")))
            self.assertEqual(vals, ["10.7.7.7", "10.8.8.8"])
        self.assertEqual(gs.classify(".gitattributes"), (ALL, "infra"))
        self.assertEqual(gs.classify("docs/.gitattributes"), (ALL, "infra"))

    def test_pure_doc_rename_adds_no_line_but_an_edit_or_a_non_doc_source_does(self):
        # #776: the lift moves every doc; a 100 % rename between docs paths adds no line to scan
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            r.write("docs/a.md", "metric syscall.local rows\n" * 5)
            r.write("notes.txt", "host 10.1.1.1\n" * 5)
            base = r.commit("seed")
            r.git("mv", "docs/a.md", "docs/b.md")
            r.commit("mv")
            self.assertEqual(gs.scan(t, base, r.git("rev-parse", "HEAD")), [])
            r.git("mv", "docs/b.md", "docs/c.md")
            r.write("docs/c.md", "metric syscall.local rows\n" * 5 + "gateway 10.2.2.2\n")
            r.commit("mv and edit")
            vals = [v for _, _, v in gs.scan(t, r.git("rev-parse", "HEAD~1"), r.git("rev-parse", "HEAD"))]
            self.assertEqual(vals, ["10.2.2.2"])
            # a rename with a changed line is still scanned (the skip needs equal blob oids, not just a high score)
            r.write("docs/big.md", "metric line\n" * 40000)
            r.commit("big")
            r.git("mv", "docs/big.md", "docs/big2.md")
            r.write("docs/big2.md", "metric line\n" * 39999 + "gateway 10.3.3.3\n")
            r.commit("rename with a changed line")
            self.assertEqual(r.git("diff", "-M", "--raw", "HEAD~1", "HEAD").split()[4][0], "R")  # git scores it R099 here; the skip rule tests the blob oids, not the score
            vals = [v for _, _, v in gs.scan(t, r.git("rev-parse", "HEAD~1"), r.git("rev-parse", "HEAD"))]
            self.assertEqual(vals, ["10.3.3.3"])
            r.git("mv", "notes.txt", "docs/notes.md")  # a non-doc source moved into a docs path is scanned
            r.commit("mv into docs")
            vals = [v for _, _, v in gs.scan(t, r.git("rev-parse", "HEAD~1"), r.git("rev-parse", "HEAD"))]
            self.assertEqual(vals, ["10.1.1.1"])

    def test_r100_rename_with_a_different_blob_is_scanned(self):
        # rev-776 L5: git may score a rename R100 while the blob differs (mocked here, git did not produce it); the skip
        # must compare the blob oids, not the score
        raw = b":100644 100644 " + b"a" * 40 + b" " + b"b" * 40 + b" R100\0docs/a.md\0docs/b.md\0"
        diff = b"@@ -1 +1 @@\n+gateway 10.5.5.5\n"

        def fake_git(repo, *args):
            if "--raw" in args:
                out = raw
            elif "--name-status" in args:  # what the pre-oid scan asked for: the score alone
                out = b"R100\0docs/a.md\0docs/b.md\0"
            else:
                out = diff
            return subprocess.CompletedProcess(args, 0, stdout=out, stderr=b"")

        real = gs._git
        gs._git = fake_git
        try:
            self.assertEqual([v for _, _, v in gs._commit_scan("x", "c", "p")], ["10.5.5.5"])
            raw = raw.replace(b"b" * 40, b"a" * 40)  # the same blob: a pure move, nothing to scan
            self.assertEqual(gs._commit_scan("x", "c", "p"), [])
        finally:
            gs._git = real

    def test_invalid_base_fails(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            self.assertIsNone(gs.scan(t, "0" * 40, r.git("rev-parse", "HEAD")))
            p = subprocess.run([sys.executable, "-I", os.path.join(HERE, "select.py"), "scan", "deadbeef", "HEAD"],
                               cwd=t, capture_output=True, text=True)
            self.assertEqual(p.returncode, 1)


class CliTest(unittest.TestCase):
    def test_cli_json_and_exit(self):
        with tempfile.TemporaryDirectory() as t:
            r = Repo(t)
            base = r.git("rev-parse", "HEAD")
            r.write("docs/a.md", "gateway 10.0.0.1\n")
            r.commit("c")
            run = lambda *a: subprocess.run([sys.executable, "-I", os.path.join(HERE, "select.py"), *a],
                                            cwd=t, capture_output=True, text=True)
            p = run("select", base, "HEAD")
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertIn('"gates": [\n  "docs"', p.stdout)
            self.assertEqual(run("scan", base, "HEAD").returncode, 1)
            self.assertEqual(run("bogus").returncode, 2)


if __name__ == "__main__":
    unittest.main()
