#!/usr/bin/env python3
"""Review gate of the pre-push for main and v3 (#679, relaxed by #807).

  review_check.py BASE SHA

Independent reviews are the exception (only on a concrete risk to a product invariant), so a commit does not need one.
What the gate still holds, for every commit in BASE..SHA (without a valid BASE: the commits no remote has) that touches
anything beyond docs (paths whose select.classify reason is "docs"; a merge counts by what it changes against an
automatic re-merge, git show --remerge-diff; an octopus merge is refused):
- it names an issue in its subject ("(#N)");
- when a review did happen, its verdict holds: every review record of each issue the commit names must be ok
  (orchrec.verdict_ok, the rule recover.py uses for "ready to merge"). A pending or not-ok record blocks the issue
  until review.py records it ok. Fail closed: no orchrec.py in the pushed tree or an unparsable record refuses.

A blocked issue also passes when yard has approved the pushed range itself (#905): `yard integrate approved BASE SHA
--project lichenos --json` exits 0 (yard's reviews are bound to the change by patch id, so they survive a rebase). Exit 1
(not approved), exit 2 (error), a missing yard binary, a timeout or any other failure counts as a refusal: fail closed.

The owner override is LICHEN_REVIEW_OVERRIDE=<reason> in the environment of the push: it lets the push through and
appends the commits it waived to $LICHEN_ORCH_DIR/gate-overrides.log; when that line cannot be written the push is
refused. Run with `python3 -I`; the file name is looked up beside select.py.
"""
import importlib.util
import json
import os
import re
import subprocess
import sys
import getpass
from datetime import datetime

# loading select.py and orchrec.py by path must not leave __pycache__ dirs: the gate wants a clean tree
sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def git(repo, *args):
    return subprocess.run(["git", "-C", repo, "-c", "core.quotePath=false", *args], capture_output=True, text=True,
                          errors="replace", check=False)


def commits(repo, base, sha, select):
    if select.valid_base(repo, base, sha):
        r = git(repo, "rev-list", "--reverse", f"{base}..{sha}")
    else:
        # only the gated branches count as already pushed: a commit on some other remote-tracking ref was never reviewed
        r = git(repo, "rev-list", "--reverse", sha, "--not", "--remotes=origin/main", "--remotes=origin/v3")
    if r.returncode != 0:
        raise RuntimeError("git rev-list failed: " + r.stderr.strip())
    return r.stdout.split()


def commit_info(repo, commit, select):
    """(subject, parents, non-docs paths) of one commit. An octopus merge (more than two parents) is refused: git does not
    remerge it, so nothing could be said about what it adds. A merge is diffed with --remerge-diff: the paths where the
    merge differs from an automatic re-merge (conflict resolutions, code added in the merge itself, a side's change
    dropped), so a merge cannot carry code that no review saw; what merges cleanly is in the parents' own commits."""
    r = git(repo, "show", "-s", "--format=%P%x00%s", commit)
    if r.returncode != 0:
        raise RuntimeError("git show failed: " + r.stderr.strip())
    parents, _, subject = r.stdout.rstrip("\n").partition("\0")
    parents = parents.split()
    # plumbing with --ignore-submodules=none: diff.ignoreSubmodules and submodule.<n>.ignore cannot hide a pointer move
    flags = ["-r", "--no-renames", "--name-only", "-z", "--no-commit-id", "--ignore-submodules=none", "--no-ext-diff",
             "--no-textconv"]
    if len(parents) > 2:
        raise RuntimeError(f"{commit[:12]} is an octopus merge, which the review gate cannot diff; merge pairwise")
    if len(parents) > 1:
        # --remerge-diff (git >= 2.36): the merge against a fresh automatic re-merge, so conflict resolutions, code
        # added in the merge and a side's reviewed change silently dropped all show (--cc hid the last)
        d = git(repo, "show", "--remerge-diff", "--format=", "--name-only", "-z", "--no-renames", "--ignore-submodules=none",
                "--no-ext-diff", "--no-textconv", commit)
    else:
        d = git(repo, "diff-tree", "--root", *flags, commit)
    if d.returncode != 0:
        raise RuntimeError("git diff failed: " + d.stderr.strip())
    paths = [p for p in d.stdout.split("\0") if p]
    # only paths the gate classifies as docs are exempt: select._docs_class also takes any .md under tools/ or .claude/
    return subject, parents, [p for p in paths if select.classify(p)[1] != "docs"]


def issues_of(subject):
    return sorted(set(re.findall(r"#(\d+)", subject)), key=int)


def load_all(orchrec, orch):
    """Every review record in the state dir that is not ok: {issue: [why]}. An unreadable record counts as not ok,
    for its own issue only."""
    d = os.path.join(orch, "reviews")
    bad = {}
    for n in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        m = re.fullmatch(r"(\d+)-.+\.md", n)
        if not m:
            continue
        try:
            rev = orchrec.parse_review(orchrec.read(os.path.join(d, n)))
        except Exception as e:  # unparsable record: fail closed
            bad.setdefault(m.group(1), []).append((f"{n} is unreadable ({e})", True))
            continue
        if not orchrec.verdict_ok(rev):
            # an explicit rejection is cleared only by review.py; yard may clear a stale record (pending, open findings)
            hard = rev["verdict"].lower().startswith(("not-ok", "not ok", "changes"))
            bad.setdefault(m.group(1), []).append((f"{n}: verdict '{rev['verdict']}' is not ok", hard))
    return bad


YARD_TIMEOUT_S = 30


def yard_approved(repo, base, sha):
    """True only when `yard integrate approved` exits 0 for the pushed range; every other outcome is a refusal."""
    try:
        r = subprocess.run(["yard", "integrate", "approved", base, sha, "--project", "lichenos", "--json"], cwd=repo,
                           capture_output=True, text=True, timeout=YARD_TIMEOUT_S, check=False)
    except (OSError, subprocess.SubprocessError):
        return False
    if r.returncode != 0:
        return False
    try:
        out = json.loads(r.stdout)
    except ValueError:
        return False
    # exit 0 with no review is a vacuous approval (no rule covers the range): it clears nothing
    return isinstance(out, dict) and out.get("approved") is True and isinstance(out.get("reviews"), list) \
        and len(out["reviews"]) > 0


def log_override(orch, reason, waived, sha, ref):
    os.makedirs(orch, exist_ok=True)
    who = getpass.getuser()
    line = "%s\tuser=%s\tref=%s\tsha=%s\treason=%s\twaived=%s\n" % (
        datetime.now().astimezone().isoformat(timespec="seconds"), who, ref or "?", sha[:12],
        reason.replace("\n", " ").replace("\t", " "), "; ".join(waived))
    fd = os.open(os.path.join(orch, "gate-overrides.log"), os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(fd, line.encode())
    finally:
        os.close(fd)


def main(argv):
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    base, sha = argv
    repo = git(".", "rev-parse", "--show-toplevel").stdout.strip() or "."
    select = _load("gate_select", os.path.join(HERE, "select.py"))
    try:
        sha = git(repo, "rev-parse", "--verify", sha + "^{commit}").stdout.strip() or sha
        needed = {}  # issue -> commits that need it; None = commits without an issue
        for c in commits(repo, base, sha, select):
            subject, _, code = commit_info(repo, c, select)
            if not code:
                continue
            for issue in issues_of(subject) or [None]:
                needed.setdefault(issue, []).append((c, f"{c[:12]} {subject}", set(issues_of(subject))))
    except RuntimeError as e:
        print(f"review gate: {e}; failing closed", file=sys.stderr)
        return 1
    if not needed:
        print("review gate: no code commit in the range, nothing to review")
        return 0

    problems = []
    # beside the running copy: prepush.sh runs the BASE commit's copy of this gate, so the pushed tree cannot rewrite
    # the rules it is judged by (tools/gate/ and orchestration/tools/ sit at the same depth in every tree)
    orchrec_path = os.path.join(HERE, "..", "..", "orchestration", "tools", "orchrec.py")
    orch = os.environ.get("LICHEN_ORCH_DIR") or os.path.expanduser("~/.local/state/lichen-orch")
    orchrec = None
    if os.path.isfile(orchrec_path):
        orchrec = _load("orchrec", orchrec_path)
        orch = orchrec.state_dir()
    bad = load_all(orchrec, orch) if orchrec is not None else {}
    approved = []  # yard's verdict for the pushed range, asked at most once and only when a record blocks
    for issue, cs in sorted(needed.items(), key=lambda kv: (kv[0] is None, int(kv[0] or 0))):
        titles = [t for _, t, _ in cs]
        if issue is None:
            problems.append(("(no issue)", "a code commit without an issue in its subject", titles))
        elif orchrec is None:
            problems.append((f"#{issue}", "orchestration/tools/orchrec.py is missing in this tree, reviews cannot be read",
                             titles))
        elif issue in bad:  # a review happened and its verdict does not let the issue through (yet)
            if not any(h for _, h in bad[issue]) and not approved:
                approved.append(yard_approved(repo, base, sha))
            if approved and approved[0] and not any(h for _, h in bad[issue]):
                print(f"review gate: #{issue}: {bad[issue][0][0]}, but yard approved {base[:12]}..{sha[:12]}", file=sys.stderr)
                continue
            problems.append((f"#{issue}", bad[issue][0][0], titles))
    if not problems:
        print("review gate: every code commit names an issue and no open review blocks it ("
              + ", ".join(f"#{i}" for i in needed if i) + ")")
        return 0

    for who, why, cs in problems:
        print(f"review gate: {who}: {why}", file=sys.stderr)
        for c in cs:
            print(f"    {c}", file=sys.stderr)
    reason = (os.environ.get("LICHEN_REVIEW_OVERRIDE") or "").strip()
    if not reason:
        print("review gate: refused. Name the issue in the subject, close the open review (orchestration/tools/review.py)"
              " or, as the owner, push with LICHEN_REVIEW_OVERRIDE='<reason>' (logged to gate-overrides.log in the state dir).", file=sys.stderr)
        return 1
    try:
        log_override(orch, reason, [f"{who}: {why}" for who, why, _ in problems], sha, os.environ.get("AGENT_PREPUSH_REF", ""))
    except OSError as e:
        print(f"review gate: override requested but the log line could not be written ({e}); refused", file=sys.stderr)
        return 1
    print(f"review gate: OVERRIDDEN by the owner ({reason}); logged in {orch}/gate-overrides.log", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
