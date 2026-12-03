#!/usr/bin/env python3
"""Review requirement of the pre-push gate for main and v3 (#679).

  review_check.py BASE SHA

Every commit in BASE..SHA (without a valid BASE: the commits no remote has) that touches anything beyond docs
(paths whose select.classify reason is "docs"; a merge counts by what it changes against an automatic re-merge, git show --remerge-diff; an octopus merge is refused) needs an issue in its subject ("(#N)") and must be covered by an ok review record
(orchrec.verdict_ok, the rule recover.py uses for "ready to merge"): the commit lies in the "range:" of an ok record
(full SHAs only, <sha40>..<sha40> or <sha40>...<sha40>, as review.py stores it), or is a commit a finding of that record
names as verified: (by SHA or by patch-id, so a rebase or a cherry-pick keeps coverage; fixed: never counts). A record
covers only commits of its own issue and of the issues its reviewer listed in an "also: #N #M" header line (review.py
also): a commit naming any other issue is not covered by it, since the reviewer did not say they read it (#686).
A record of the commit's own issue that is pending or not ok still blocks it. A later commit is not covered.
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


def covered(repo, commit, issues, sets, cache):
    """True when some ok record covers the commit by SHA or by patch-id (a rebased or cherry-picked commit keeps its
    coverage). sets = [(SHAs of the range plus verified: SHAs, issues the record may cover)]; a record whose issues
    do not include every issue the commit names covers nothing of it."""
    usable = [m for m, allowed in sets if issues <= allowed]
    if any(commit in m for m in usable):
        return True
    members = set().union(*usable) if usable else set()
    if not members:
        return False
    ids = cache.setdefault("ids", {})
    for m in members:
        if m not in ids:
            ids[m] = patch_id(repo, m)
    mine = patch_id(repo, commit)
    return mine is not None and mine in {v for v in ids.values() if v}


def issues_of(subject):
    return sorted(set(re.findall(r"#(\d+)", subject)), key=int)


def load_all(orchrec, orch):
    """Every review record in the state dir: {issue: [(ok, why, cover)]}, cover = (range, [verified SHAs]).
    A record that cannot be read counts as not ok, for its own issue only."""
    d = os.path.join(orch, "reviews")
    recs = {}
    for n in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        m = re.fullmatch(r"(\d+)-.+\.md", n)
        if not m:
            continue
        try:
            rev = orchrec.parse_review(orchrec.read(os.path.join(d, n)))
        except Exception as e:  # unparsable record: fail closed
            recs.setdefault(m.group(1), []).append((False, f"{n} is unreadable ({e})", None))
            continue
        if not orchrec.verdict_ok(rev):
            recs.setdefault(m.group(1), []).append((False, f"{n}: verdict '{rev['verdict']}' is not ok", None))
            continue
        # only the reviewer's verified: counts; fixed: is the implementer's own claim (#679 M7)
        fixes = [f["detail"] for f in rev["findings"] if f["status"] == "verified"
                 and re.fullmatch(r"[0-9a-f]{40}", f["detail"] or "")]
        also = set(re.findall(r"#(\d+)", rev["meta"].get("also", "")))
        recs.setdefault(m.group(1), []).append((True, "", (rev["meta"].get("range", ""), fixes, {m.group(1)} | also)))
    return recs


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
    recs = load_all(orchrec, orch) if orchrec is not None else {}
    sets = [(set(range_commits(repo, rng)) | set(fixes), allowed) for ok_recs in recs.values()
            for ok, _, cover in ok_recs if ok for rng, fixes, allowed in [cover]]
    cache = {}
    for issue, cs in sorted(needed.items(), key=lambda kv: (kv[0] is None, int(kv[0] or 0))):
        if issue is None:
            problems.append(("(no issue)", "a code commit without an issue in its subject", [t for _, t, _ in cs]))
        elif orchrec is None:
            problems.append((f"#{issue}", "orchestration/tools/orchrec.py is missing in this tree, reviews cannot be read",
                             [t for _, t, _ in cs]))
        else:
            own = recs.get(issue, [])
            bad = [why for ok, why, _ in own if not ok]
            if bad:  # a pending or not-ok record of the commit's own issue blocks it
                problems.append((f"#{issue}", bad[0], [t for _, t, _ in cs]))
                continue
            # a record covers commits of its own issue and of the issues its reviewer listed with also: (#686)
            gap = [t for c, t, iss in cs if not covered(repo, c, iss, sets, cache)]
            if gap:
                problems.append((f"#{issue}", "commits not covered by the range of any ok review record" if own
                                 else "no review record", gap))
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
