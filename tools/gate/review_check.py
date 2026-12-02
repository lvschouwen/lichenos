#!/usr/bin/env python3
"""Review requirement of the pre-push gate for main and v3 (#679).

  review_check.py BASE SHA

Every commit in BASE..SHA (without a valid BASE: the commits no remote has) that touches anything beyond docs
(paths whose select.classify reason is "docs"; a merge counts by what it adds beyond its parents, git diff-tree --cc) needs an issue in its subject ("(#N)") and a review record for that issue in $LICHEN_ORCH_DIR/reviews with an
ok verdict: at least one record, all of them ok (orchrec.verdict_ok, the rule recover.py uses for "ready to merge"), and the commit must lie in the
"range:" of one of those records (full SHAs only, <sha40>..<sha40> or <sha40>...<sha40>, as review.py stores it), or
be a commit a finding of a record names as fixed:/verified:, by SHA or by patch-id (a rebase or a cherry-pick keeps
coverage); a later commit is not covered.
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
        # only the gated branches count as already pushed: a commit on some other remote-tracking ref was never reviewed
        r = git(repo, "rev-list", "--reverse", sha, "--not", "--remotes=origin/main", "--remotes=origin/v3")
    if r.returncode != 0:
        raise RuntimeError("git rev-list failed: " + r.stderr.strip())
    return r.stdout.split()


def commit_info(repo, commit, select):
    """(subject, parents, non-docs paths) of one commit. A merge is diffed with --cc: the paths whose merged content
    differs from every parent (conflict resolutions and code added in the merge itself), so a merge cannot carry
    code that no review saw; what it takes unchanged from a parent is in that parent's own commits."""
    r = git(repo, "show", "-s", "--format=%P%x00%s", commit)
    if r.returncode != 0:
        raise RuntimeError("git show failed: " + r.stderr.strip())
    parents, _, subject = r.stdout.rstrip("\n").partition("\0")
    parents = parents.split()
    # plumbing with --ignore-submodules=none: diff.ignoreSubmodules and submodule.<n>.ignore cannot hide a pointer move
    flags = ["-r", "--no-renames", "--name-only", "-z", "--no-commit-id", "--ignore-submodules=none", "--no-ext-diff",
             "--no-textconv"]
    if len(parents) > 1:
        d = git(repo, "diff-tree", "--cc", *flags, commit)
    else:
        d = git(repo, "diff-tree", "--root", *flags, commit)
    if d.returncode != 0:
        raise RuntimeError("git diff failed: " + d.stderr.strip())
    paths = [p for p in d.stdout.split("\0") if p]
    # only paths the gate classifies as docs are exempt: select._docs_class also takes any .md under tools/ or .claude/
    return subject, parents, [p for p in paths if select.classify(p)[1] != "docs"]


def patch_id(repo, commit):
    """Stable patch-id of one commit (survives a rebase); None for a merge or when git cannot compute it."""
    # --binary and --full-index so a binary-only change has content in the id; --verbatim so whitespace counts
    show = subprocess.run(["git", "-C", repo, "show", "--no-ext-diff", "--no-textconv", "--binary", "--full-index",
                           "--format=", "-p", commit], capture_output=True, check=False)
    if show.returncode != 0 or not show.stdout:
        return None
    r = subprocess.run(["git", "-C", repo, "patch-id", "--verbatim"], input=show.stdout, capture_output=True,
                       check=False)
    out = r.stdout.decode().split()
    return out[0] if r.returncode == 0 and out else None


RANGE_RE = re.compile(r"^([0-9a-f]{40})(\.\.\.?)([0-9a-f]{40})$")


def range_commits(repo, rng):
    """Commits named by a review record's range. Only full SHAs count (review.py resolves them when it creates the
    record): a branch name would grow with later commits, a remote-tracking left side goes empty once the base moves,
    and an option-like word must never reach git. Anything else covers nothing."""
    parts = (rng or "").split()
    m = RANGE_RE.match(parts[0]) if parts else None
    if not m:
        return []
    r = git(repo, "rev-list", "--max-count=2000", "--end-of-options", f"{m.group(1)}..{m.group(3)}")
    return r.stdout.split() if r.returncode == 0 else []


def covered(repo, commit, records, cache):
    """True when some record covers the commit by SHA or by patch-id (a rebased or cherry-picked commit keeps its
    coverage). records = [(range, [shas named by fixed:/verified: findings])]."""
    sets = [set(range_commits(repo, rng)) | set(fixes) for rng, fixes in records]
    if any(commit in s for s in sets):
        return True
    members = set().union(*sets) if sets else set()
    if not members:
        return False
    if "ids" not in cache:
        cache["ids"] = {}
    ids = cache["ids"]
    for m in members:
        if m not in ids:
            ids[m] = patch_id(repo, m)
    mine = patch_id(repo, commit)
    return mine is not None and mine in {v for v in ids.values() if v}


def issues_of(subject):
    return sorted(set(re.findall(r"#(\d+)", subject)), key=int)


def review_ok(orchrec, orch, issue):
    files = orchrec.review_files(issue, base=orch)
    if not files:
        return False, "no review record", []
    ranges = []
    for path in files:
        try:
            rev = orchrec.parse_review(orchrec.read(path))
        except Exception as e:  # unparsable record: fail closed
            return False, f"{os.path.basename(path)} is unreadable ({e})", []
        if not orchrec.verdict_ok(rev):
            return False, f"{os.path.basename(path)}: verdict '{rev['verdict']}' is not ok", []
        fixes = [f["detail"] for f in rev["findings"] if f["status"] in ("fixed", "verified")
                 and re.fullmatch(r"[0-9a-f]{40}", f["detail"] or "")]
        ranges.append((rev["meta"].get("range", ""), fixes))
    return True, "", ranges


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
                needed.setdefault(issue, []).append((c, f"{c[:12]} {subject}"))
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
    for issue, cs in sorted(needed.items(), key=lambda kv: (kv[0] is None, int(kv[0] or 0))):
        if issue is None:
            problems.append(("(no issue)", "a code commit without an issue in its subject", [t for _, t in cs]))
        elif orchrec is None:
            problems.append((f"#{issue}", "orchestration/tools/orchrec.py is missing in this tree, reviews cannot be read",
                             [t for _, t in cs]))
        else:
            ok, why, ranges = review_ok(orchrec, orch, issue)
            if not ok:
                problems.append((f"#{issue}", why, [t for _, t in cs]))
                continue
            cache = {}
            gap = [t for c, t in cs if not covered(repo, c, ranges, cache)]
            if gap:
                problems.append((f"#{issue}", "commits not covered by the range of any ok review record", gap))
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
