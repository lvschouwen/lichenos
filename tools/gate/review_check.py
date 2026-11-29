#!/usr/bin/env python3
"""Review requirement of the pre-push gate for main and v3 (#679).

  review_check.py BASE SHA

Every non-merge commit in BASE..SHA (without a valid BASE: the commits no remote has) that touches anything beyond
docs needs an issue in its subject ("(#N)") and a review record for that issue in $LICHEN_ORCH_DIR/reviews with an
ok verdict: at least one record, all of them ok (orchrec.verdict_ok, the rule recover.py uses for "ready to merge").
A range of docs-only commits needs nothing. Fail closed: no readable records, no orchrec.py in the pushed tree, or
an unparsable record refuses the push.

The owner override is LICHEN_REVIEW_OVERRIDE=<reason> in the environment of the push: it lets the push through and
appends the commits it waived to $LICHEN_ORCH_DIR/gate-overrides.log; when that line cannot be written the push is
refused. Run with `python3 -I`; the file name is looked up beside select.py.
"""
import importlib.util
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
        r = git(repo, "rev-list", "--reverse", sha, "--not", "--remotes")
    if r.returncode != 0:
        raise RuntimeError("git rev-list failed: " + r.stderr.strip())
    return r.stdout.split()


def commit_info(repo, commit, select):
    """(subject, parents, non-docs paths) of one commit."""
    r = git(repo, "show", "-s", "--format=%P%x00%s", commit)
    if r.returncode != 0:
        raise RuntimeError("git show failed: " + r.stderr.strip())
    parents, _, subject = r.stdout.rstrip("\n").partition("\0")
    parents = parents.split()
    if len(parents) > 1:
        return subject, parents, []  # a merge: its commits are in the range themselves
    parent = parents[0] if parents else select.EMPTY_TREE
    d = git(repo, "diff", "--no-renames", "--name-only", "-z", parent, commit)
    if d.returncode != 0:
        raise RuntimeError("git diff failed: " + d.stderr.strip())
    paths = [p for p in d.stdout.split("\0") if p]
    return subject, parents, [p for p in paths if not select._docs_class(p)]


def issues_of(subject):
    return sorted(set(re.findall(r"#(\d+)", subject)), key=int)


def review_ok(orchrec, orch, issue):
    files = orchrec.review_files(issue, base=orch)
    if not files:
        return False, "no review record"
    for path in files:
        try:
            rev = orchrec.parse_review(orchrec.read(path))
        except Exception as e:  # unparsable record: fail closed
            return False, f"{os.path.basename(path)} is unreadable ({e})"
        if not orchrec.verdict_ok(rev):
            return False, f"{os.path.basename(path)}: verdict '{rev['verdict']}' is not ok"
    return True, ""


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
                needed.setdefault(issue, []).append(f"{c[:12]} {subject}")
    except RuntimeError as e:
        print(f"review gate: {e}; failing closed", file=sys.stderr)
        return 1
    if not needed:
        print("review gate: no code commit in the range, nothing to review")
        return 0

    problems = []
    orchrec_path = os.path.join(repo, "orchestration", "tools", "orchrec.py")
    orch = os.environ.get("LICHEN_ORCH_DIR") or os.path.expanduser("~/.local/state/lichen-orch")
    orchrec = None
    if os.path.isfile(orchrec_path):
        orchrec = _load("orchrec", orchrec_path)
        orch = orchrec.state_dir()
    for issue, cs in sorted(needed.items(), key=lambda kv: (kv[0] is None, int(kv[0] or 0))):
        if issue is None:
            problems.append(("(no issue)", "a code commit without an issue in its subject", cs))
        elif orchrec is None:
            problems.append((f"#{issue}", "orchestration/tools/orchrec.py is missing in this tree, reviews cannot be read", cs))
        else:
            ok, why = review_ok(orchrec, orch, issue)
            if not ok:
                problems.append((f"#{issue}", why, cs))
    if not problems:
        print("review gate: every code commit has an ok review (" + ", ".join(f"#{i}" for i in needed if i) + ")")
        return 0

    for who, why, cs in problems:
        print(f"review gate: {who}: {why}", file=sys.stderr)
        for c in cs:
            print(f"    {c}", file=sys.stderr)
    reason = (os.environ.get("LICHEN_REVIEW_OVERRIDE") or "").strip()
    if not reason:
        print("review gate: refused. Get an ok review record (orchestration/tools/review.py) or, as the owner, push with "
              "LICHEN_REVIEW_OVERRIDE='<reason>' (logged to gate-overrides.log in the state dir).", file=sys.stderr)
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
