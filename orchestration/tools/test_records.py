#!/usr/bin/env python3
"""Tests for lane.py, review.py and recover.py against temp dirs and temp git repos with worktrees."""
import os
import re
import subprocess
import sys
import tempfile
import unittest

# A pre-push hook exports GIT_DIR and friends, and `git -C` does not override them: clear them so the temp repos
# below can never be the real one (#671).
for _v in list(os.environ):
    if _v in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
              "GIT_COMMON_DIR", "GIT_PREFIX", "GIT_QUARANTINE_PATH", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT") \
            or _v.startswith(("GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_")):
        del os.environ[_v]
# nor the developer's global settings: they may sign every commit with a real key
os.environ["GIT_CONFIG_GLOBAL"] = os.devnull

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import orchrec as o  # noqa: E402

ENV_GIT = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
           "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid"}


def run(args, cwd=None, env=None):
    e = dict(os.environ, **ENV_GIT)
    e.update(env or {})
    r = subprocess.run(args, cwd=cwd, env=e, capture_output=True, text=True)
    if r.returncode != 0:
        raise AssertionError("%s failed: %s%s" % (args, r.stdout, r.stderr))
    return r.stdout.strip()


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = os.path.realpath(self.tmp.name)
        self.orch = os.path.join(self.root, "orch")
        self.bench = os.path.join(self.root, "bench")
        os.makedirs(self.bench)
        self.repo = os.path.join(self.root, "repo")
        os.makedirs(os.path.join(self.repo, ".claude", "worktrees", ".claims"))
        self.git("init", "-q", "-b", "main")
        self.commit("base", "a.txt")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.env = {"LICHEN_ORCH_DIR": self.orch, "LICHEN_BENCH_DIR": self.bench, "LICHEN_LOCK_DIR": self.orch,
                    "PATH": "/usr/bin:/bin"}

    def git(self, *a, cwd=None):
        return run(["git", "-C", cwd or self.repo] + list(a))

    def commit(self, msg, fname, cwd=None, text=None):
        cwd = cwd or self.repo
        with open(os.path.join(cwd, fname), "a") as f:
            f.write(text or msg + "\n")
        self.git("add", fname, cwd=cwd)
        self.git("commit", "-q", "-m", msg, cwd=cwd)
        return self.git("rev-parse", "--short=8", "HEAD", cwd=cwd)

    def slot(self, name, branch):
        path = os.path.join(self.repo, ".claude", "worktrees", name)
        self.git("worktree", "add", "-q", "-b", branch, path, "main")
        with open(os.path.join(self.repo, ".claude", "worktrees", ".claims", name), "w") as f:
            f.write("%s\n2026-11-28T10:00:00+01:00\n" % branch)
        return path

    def lane(self, issue, **kv):
        run([sys.executable, os.path.join(HERE, "lane.py"), "set", str(issue)]
            + ["%s=%s" % (k, v) for k, v in kv.items()], env=self.env)

    def lane_raw(self, issue, text):
        os.makedirs(os.path.join(self.orch, "lanes"), exist_ok=True)
        with open(os.path.join(self.orch, "lanes", "%s.md" % issue), "w") as f:
            f.write(text)

    def review(self, *a):
        return run([sys.executable, os.path.join(HERE, "review.py")] + list(a), cwd=self.repo, env=self.env)

    def recover(self):
        return run(["bash", os.path.join(HERE, "recover.sh"), "--repo", self.repo], env=self.env)


class LaneAndReviewTools(Base):
    def test_lane_set_rewrites_stamps_and_keeps_extra_keys(self):
        self.lane(7, owner="impl-7 (opus)", status="implementing", next="write tests", color="blue")
        self.lane(7, status="wip-checkpoint", checkpoint="abc1234")
        rec = o.parse_lane(o.read(o.lane_path(7, self.orch)))
        self.assertEqual(rec["owner"], "impl-7 (opus)")
        self.assertEqual(rec["status"], "wip-checkpoint")
        self.assertEqual(rec["color"], "blue")
        self.assertRegex(rec["updated"], r"^\d{4}-\d\d-\d\dT")
        leftovers = [n for n in os.listdir(os.path.join(self.orch, "lanes")) if n.startswith(".tmp-")]
        self.assertEqual(leftovers, [])

    def test_lane_rejects_unknown_status(self):
        with self.assertRaises(AssertionError):
            self.lane(7, status="done-ish")

    def test_review_add_assigns_ids_and_stays_parseable(self):
        a = ["add", "9", "rev-9", "--file", "x.c:1", "--summary", "s", "--fix", "f", "--range", "origin/main...main"]
        self.assertEqual(self.review(*a, "--sev", "high", "--range", "origin/main...main"), "H1")
        self.assertEqual(self.review(*a, "--sev", "high"), "H2")
        self.assertEqual(self.review(*a, "--sev", "medium", "--scenario", "boom"), "M1")
        r = o.parse_review(o.read(o.review_path(9, "rev-9", self.orch)))
        self.assertEqual([f["id"] for f in r["findings"]], ["H1", "H2", "M1"])
        self.assertEqual(r["verdict"], "pending")
        sha = self.git("rev-parse", "main")
        self.assertEqual(r["meta"]["range"], sha + "..." + sha)  # stored as full SHAs

    def test_resolve_coverage_verdict(self):
        a = ["add", "9", "rev-9", "--sev", "high", "--file", "x.c:1", "--summary", "s", "--fix", "f", "--range", "main...main"]
        self.review(*a)
        self.review("coverage", "9", "--done", "x.c", "--remaining", "y.c")
        self.review("verdict", "9", "ok-after:", "H1")
        r = o.parse_review(o.read(o.review_path(9, "rev-9", self.orch)))
        self.assertFalse(o.verdict_ok(r))
        self.review("resolve", "9", "H1", "fixed", "deadbee")
        r = o.parse_review(o.read(o.review_path(9, "rev-9", self.orch)))
        self.assertEqual(r["findings"][0]["status"], "fixed")
        self.assertEqual(r["coverage"], {"done": "x.c", "remaining": "y.c"})
        self.assertTrue(o.verdict_ok(r))

    def test_live_format_is_read_and_unknown_sections_survive(self):
        live = ("issue: 659\nrange: origin/v3...c668a736  (bb268d0d..c668a736)\nreviewer: review-659 (x)\n"
                "started: 2026-11-28\n## findings\n"
                "- [H1] severity=high status=open file=a.rs:1 | d | scenario: s | fix: f\n"
                "## phase 2 (not defects)\n- later\n## coverage\n- done: all\n- remaining: none\n"
                "## verdict\nok-after: H1\n")
        os.makedirs(os.path.join(self.orch, "reviews"))
        path = o.review_path(659, "review-659", self.orch)
        with open(path, "w") as f:
            f.write(live)
        r = o.parse_review(live)
        self.assertEqual(o.range_end(r["meta"]["range"]), "c668a736")
        self.review("resolve", "659", "H1", "fixed", "abcdef1")
        text = o.read(path)
        self.assertIn("## phase 2 (not defects)\n- later", text)
        self.assertIn("status=fixed:abcdef1 file=a.rs:1", text)


class Hardening(Base):
    ARGS = ["--sev", "low", "--file", "x", "--summary", "s", "--fix", "f", "--range", "main...main"]

    def test_path_traversal_is_refused(self):
        for a in (["add", "../../evil", "r"], ["add", "9", "../../evil"], ["add", "9", "a/b"], ["add", "9", ".."]):
            with self.assertRaises(AssertionError):
                self.review(*a, *self.ARGS)
        with self.assertRaises(AssertionError):
            self.lane("../x", status="implementing")
        self.assertEqual([n for n in os.listdir(self.root) if n.endswith(".md")], [])
        rd = os.path.join(self.orch, "reviews")
        self.assertEqual([n for n in os.listdir(rd) if n != ".lock"] if os.path.isdir(rd) else [], [])

    def test_concurrent_adds_lose_nothing(self):
        procs = [subprocess.Popen([sys.executable, os.path.join(HERE, "review.py"), "add", "9", "rev-9",
                                   "--sev", "high", "--file", "x:%d" % i, "--summary", "s", "--fix", "f",
                                   "--range", "main...main"],
                                  env=dict(os.environ, **self.env)) for i in range(8)]
        for p in procs:
            self.assertEqual(p.wait(), 0)
        r = o.parse_review(o.read(o.review_path(9, "rev-9", self.orch)))
        self.assertEqual(sorted(f["id"] for f in r["findings"]), sorted("H%d" % i for i in range(1, 9)))

    def test_new_record_never_gets_range_unknown(self):
        a = ["add", "9", "rev-9", "--sev", "low", "--file", "x", "--summary", "s", "--fix", "f"]
        with self.assertRaises(AssertionError):
            self.review(*a)  # no --range and no lane record
        self.assertFalse(os.path.exists(o.review_path(9, "rev-9", self.orch)))
        self.git("commit", "-q", "--allow-empty", "-m", "second")
        base, tip = self.git("rev-parse", "HEAD~1").strip(), self.git("rev-parse", "HEAD").strip()
        self.lane(9, base=base, checkpoint=tip)
        self.review(*a)  # the lane's base...checkpoint resolve in this repo
        rec = o.read(o.review_path(9, "rev-9", self.orch))
        self.assertIn("range: %s...%s" % (base, tip), rec)
        self.assertNotIn("unknown", rec)

    def test_verified_accepts_a_rebased_twin_and_refuses_changed_code(self):
        base = self.git("rev-parse", "HEAD")
        first = self.commit("fix: a (#9)", "x.txt")
        self.review("add", "9", "rev-9", "--sev", "high", "--file", "x.c:1", "--summary", "s", "--fix", "f",
                    "--range", base + ".." + first)
        fix = self.commit("fix: review fix (#9)", "y.txt")
        self.git("checkout", "-q", "-b", "moved", base)
        self.commit("moved", "m.txt")
        self.git("cherry-pick", first, fix)
        twin = self.git("rev-parse", "HEAD")
        self.review("resolve", "9", "H1", "verified", twin)
        rec = o.read(o.review_path(9, "rev-9", self.orch))
        self.assertIn("verified:" + twin, rec)
        self.assertIn("rebased: %s <- %s" % (twin, self.git("rev-parse", fix)), rec)
        self.git("checkout", "-q", "-b", "changed", base)
        self.commit("moved too", "m2.txt")  # else the cherry-pick recreates `first` itself
        self.git("cherry-pick", first)
        other = self.commit("fix: other (#9)", "z.txt")
        with self.assertRaises(AssertionError):
            self.review("resolve", "9", "H1", "verified", self.git("rev-parse", other))

    def test_resolve_reason_with_backslash(self):
        self.review("add", "9", "rev-9", *self.ARGS)
        self.review("resolve", "9", "L1", "wontfix", "keep \\1 as is")
        self.assertIn("status=wontfix:keep-\\1-as-is", o.read(o.review_path(9, "rev-9", self.orch)))


class Recover(Base):
    def test_recover_does_not_touch_the_index(self):
        wt = self.slot("wt-9", "feat/9-x")
        os.utime(os.path.join(wt, "a.txt"), (1, 1))  # stat-dirty: a plain git status would rewrite the index
        index = self.git("rev-parse", "--path-format=absolute", "--git-path", "index", cwd=wt)
        before = os.stat(index).st_mtime_ns
        self.recover()
        self.assertEqual(os.stat(index).st_mtime_ns, before)

    def test_dirty_slot_is_preserved(self):
        wt = self.slot("wt-1", "feat/1-x")
        tip = self.commit("feat: x (#1)", "x.txt", cwd=wt)
        with open(os.path.join(wt, "a.txt"), "a") as f:
            f.write("edit\n")
        with open(os.path.join(wt, "new.txt"), "w") as f:
            f.write("u\n")
        self.lane(1, owner="impl-1", slot=wt, branch="feat/1-x", checkpoint=tip, status="ready-for-review",
                  next="review")
        out = self.recover()
        self.assertIn("dirty 1, untracked 1", out)
        self.assertIn("PRESERVE", out)
        self.assertIn("FLAG: slot dirty (1 files) but record says ready-for-review", out)
        self.assertIn("preserve %s: 1 dirty, 1 untracked" % wt, out)

    def test_wip_commit_listed_and_blocks_merge_ready(self):
        wt = self.slot("wt-2", "feat/2-x")
        wip = self.commit("wip(x): half (#2)", "x.txt", cwd=wt)
        self.lane(2, slot=wt, branch="feat/2-x", checkpoint=wip, status="ready-to-merge", next="merge")
        os.makedirs(os.path.join(self.orch, "reviews"), exist_ok=True)
        self.review("add", "2", "rev-2", "--sev", "low", "--file", "x:1", "--summary", "s", "--fix", "f",
                    "--range", "main...main")
        self.review("verdict", "2", "ok-to-merge")
        out = self.recover()
        self.assertIn("wip commits: " + wip, out)
        self.assertIn("#2 not ready: wip commits " + wip, out)
        self.assertNotIn("merge #2", out)

    def test_ready_to_merge_needs_no_open_review_and_no_wip(self):
        wt = self.slot("wt-3", "feat/3-x")
        tip = self.commit("feat: x (#3)", "x.txt", cwd=wt)
        self.lane(3, slot=wt, branch="feat/3-x", checkpoint=tip, status="ready-to-merge", next="merge")
        self.assertIn("merge #3 (feat/3-x)", self.recover())  # no review needed (#807)
        self.review("add", "3", "rev-3", "--sev", "low", "--file", "x:1", "--summary", "s", "--fix", "f", "--range", "main...main")
        self.assertIn("#3 not ready: an open review (pending or not ok)", self.recover())
        self.review("verdict", "3", "ok-to-merge")
        out = self.recover()
        self.assertIn("== READY TO MERGE ==\n#3 feat/3-x (tip %s)" % tip, out)
        self.assertIn("merge #3 (feat/3-x)", out)

    def test_stale_lane_record_is_flagged(self):
        wt = self.slot("wt-4", "feat/4-x")
        old = self.commit("feat: one (#4)", "x.txt", cwd=wt)
        self.commit("feat: two (#4)", "x.txt", cwd=wt)
        self.lane_raw(4, "issue: 4\nowner: impl-4\nslot: %s\nbranch: feat/4-x\ncheckpoint: %s\n"
                         "status: implementing\nnext: go on\nupdated: 2020-01-01T00:00:00+00:00\n" % (wt, old))
        out = self.recover()
        self.assertIn("FLAG: checkpoint %s behind branch tip" % old, out)
        self.assertIn("FLAG: record older than branch tip", out)

    def test_bare_slot_name_resolves_like_a_path(self):
        wt = self.slot("wt-4", "feat/4-bare")
        tip = self.commit("feat: x (#4)", "x.txt", cwd=wt)
        with open(os.path.join(wt, "a.txt"), "a") as f:
            f.write("edit\n")
        self.lane(4, slot="wt-4", branch="feat/4-bare", checkpoint=tip, status="ready-for-review", next="n")
        out = self.recover()
        # only the flag: the live section names the directories of whatever runs on this host, "rustmissing" too (#865)
        self.assertNotRegex(out, r"FLAG: slot \S+ missing")
        self.assertIn("FLAG: slot dirty (1 files) but record says ready-for-review", out)
        self.lane(4, slot="wt-99")
        self.assertIn("FLAG: slot %s missing" % os.path.join(self.repo, ".claude", "worktrees", "wt-99"),
                      self.recover())

    def test_missing_branch_and_foreign_checkpoint(self):
        self.lane_raw(5, "issue: 5\nbranch: feat/5-gone\ncheckpoint: deadbeef\nstatus: implementing\n"
                         "next: n\nupdated: 2026-11-28T10:00:00+00:00\n")
        self.assertIn("FLAG: branch feat/5-gone missing", self.recover())
        wt = self.slot("wt-5", "feat/5-x")
        self.commit("feat: x (#5)", "x.txt", cwd=wt)
        self.lane_raw(5, "issue: 5\nbranch: feat/5-x\nslot: %s\ncheckpoint: deadbeef\nstatus: implementing\n"
                         "next: n\nupdated: 2099-01-01T00:00:00+00:00\n" % wt)
        self.assertIn("FLAG: checkpoint deadbeef not on branch feat/5-x", self.recover())

    def test_half_finished_review_becomes_delta_range(self):
        wt = self.slot("wt-6", "feat/6-x")
        first = self.commit("feat: one (#6)", "x.txt", cwd=wt)
        self.lane(6, slot=wt, branch="feat/6-x", checkpoint=first, status="ready-for-review",
                  review="6-rev-6 open", next="await review")
        self.review("add", "6", "rev-6", "--sev", "high", "--file", "x.txt:1", "--summary", "s",
                    "--fix", "f", "--range", "origin/main...%s" % first)
        self.review("coverage", "6", "--done", "x.txt", "--remaining", "y.txt, z.txt")
        out = self.recover()
        self.assertIn("remaining: y.txt, z.txt", out)
        self.assertNotIn("delta range", out)
        second = self.commit("fix: two (#6)", "x.txt", cwd=wt)
        out = self.recover()
        self.assertIn("delta range: %s..%s" % (first, second), out)
        self.assertIn("resume review 6-rev-6: remaining y.txt, z.txt; delta %s..%s" % (first, second), out)

    def test_builds_section_lists_lock_holder_and_owner_gone(self):
        # a live process inside the slot clears the owner-gone note; a held heavy lock is reported with its record
        import time
        slot = self.slot("wt-8", "feat/8-y")
        self.lane(8, owner="impl-8", slot="wt-8", branch="feat/8-y", status="implementing", next="go")
        env = dict(self.env, LICHEN_LOCK_DIR=self.orch)
        out = run(["bash", os.path.join(HERE, "recover.sh"), "--repo", self.repo], env=env)
        self.assertIn("OWNER-GONE?", out)
        self.assertIn("heavy lock: free", out)
        sleeper = subprocess.Popen(["sleep", "30"], cwd=slot)
        # --no-fork: the kill below ends the holder itself; a child left behind keeps the output pipe of this suite open
        lock = os.path.join(self.orch, "heavy.lock")
        locker = subprocess.Popen(["flock", "--no-fork", lock, "sleep", "30"])
        with open(os.path.join(self.orch, "heavy.info"), "w") as f:
            f.write("pid=1\nstart=2\ntree=/x\ncmd=build.sh t\nepoch=3\n")
        try:
            end = time.monotonic() + 20
            while subprocess.run(["flock", "-n", lock, "true"]).returncode == 0:
                self.assertLess(time.monotonic(), end, "flock never took the lock")
                time.sleep(0.05)
            out = run(["bash", os.path.join(HERE, "recover.sh"), "--repo", self.repo], env=env)
        finally:
            sleeper.kill(); locker.kill(); sleeper.wait(); locker.wait()
        self.assertNotIn("OWNER-GONE?", out)
        self.assertIn("heavy lock: held (pid=1 start=2 tree=/x cmd=build.sh t", out)

    def test_interrupted_agent_resumes_from_wip_checkpoint(self):
        wt = self.slot("wt-7", "feat/7-x")
        wip = self.commit("wip(x): parser done (#7)", "x.txt", cwd=wt)
        self.lane(7, owner="impl-7", slot=wt, branch="feat/7-x", checkpoint=wip, status="wip-checkpoint",
                  next="write the tests for the parser")
        with open(os.path.join(wt, "x.txt"), "a") as f:
            f.write("half a line\n")
        out = self.recover()
        self.assertIn("wip commits: " + wip, out)
        self.assertIn("preserve %s (1 dirty, 0 untracked), then resume #7 from checkpoint %s: "
                      "write the tests for the parser" % (wt, wip), out)
        self.assertNotIn("FLAG", out)

    def test_bench_lock_and_jobs_hook(self):
        out = self.recover()
        self.assertIn("lock: none", out)
        self.assertIn("jobs: not available", out)
        with open(os.path.join(self.bench, o_lock()), "w") as f:
            f.write("holder: main\n")
        out = self.recover()
        self.assertIn("lock held: holder: main", out)
        self.assertIn("bench is claimed", out)

    def test_read_only_and_deterministic(self):
        wt = self.slot("wt-8", "feat/8-x")
        wip = self.commit("wip(x): a (#8)", "x.txt", cwd=wt)
        self.lane(8, slot=wt, branch="feat/8-x", checkpoint=wip, status="wip-checkpoint", next="n")
        self.review("add", "8", "rev-8", "--sev", "low", "--file", "x:1", "--summary", "s", "--fix", "f", "--range", "main...main")
        before = self.git("status", "--porcelain", cwd=wt), self.git("worktree", "list")
        # the BUILDS (live) section reads this host's processes and their ages (#887): live by design, never compared
        # neither is the owner-gone note of a lane, which looks for processes inside the slot
        live = re.compile(r"== BUILDS \(live\) ==.*?(?=\n== |\Z)|\n  OWNER-GONE\?[^\n]*", re.S)
        a, b = self.recover(), self.recover()
        self.assertEqual(live.sub("", a), live.sub("", b))
        self.assertEqual(before, (self.git("status", "--porcelain", cwd=wt), self.git("worktree", "list")))
        self.assertTrue(a.rstrip().splitlines()[-1].startswith(("1. ", "2. ", "3. ", "4. ")))

    def test_empty_state(self):
        out = self.recover()
        self.assertIn("(no lane records)", out)
        self.assertIn("1. nothing pending", out)


def o_lock():
    return "bench" + ".lock"


class PublishReview(Base):
    def test_prints_command_without_posting(self):
        self.review("add", "12", "rev-12", "--sev", "low", "--file", "x:1", "--summary", "s", "--fix", "f", "--range", "main...main")
        path = o.review_path(12, "rev-12", self.orch)
        out = run(["bash", os.path.join(HERE, "publish-review.sh"), path], env=self.env)
        self.assertEqual(out, "gh issue comment 12 -R lvschouwen/lichenos --body-file %s" % path)


if __name__ == "__main__":
    unittest.main()
