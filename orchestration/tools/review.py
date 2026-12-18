#!/usr/bin/env python3
"""Review records (orchestration/records.md): append findings as they are confirmed.

  review add <issue> <reviewer> --sev high --file f:l --summary .. --fix .. [--scenario ..] [--range ..]
  review coverage <issue> [--reviewer R] [--done ..] [--remaining ..]
  review verdict <issue> <verdict...> [--reviewer R]
  review resolve <issue> <id> <fixed|verified|wontfix|deferred|open> [sha-reason-or-#issue] [--reviewer R]
      verified stores the full SHA; deferred:#N needs an open follow-up issue N (gh issue view)
  review extend <issue> --to <sha> [--reviewer R]   move the range end to a descendant once every finding is
      verified, deferred or wontfix (fixed is the implementer's claim and never counts, a wontfix or deferred critical or high is open);
      both range forms and a trailing note; refuses new commits that name an issue the record does not list
  review also <issue> #N [#N ...] [--reviewer R]   the reviewer names the other issues whose commits the range holds
      and was read (the `also:` line; the gate lets this record cover only commits of its own issue and these)
  review normalize [issue]   rewrite short SHAs (range ends, fixed:/verified:) of existing records to full SHAs
  review show <issue> [--reviewer R]
"""
import argparse
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import orchrec as o  # noqa: E402


def target(a):
    if getattr(a, "reviewer", None):
        path = o.review_path(a.issue, a.reviewer)
        if not os.path.exists(path):
            o.die("no review record " + path)
        return path
    files = o.review_files(a.issue)
    if len(files) != 1:
        o.die("%d review records for #%s, pass --reviewer" % (len(files), a.issue))
    return files[0]


def load(path):
    return o.parse_sections(o.read(path))


def save(path, head, secs):
    o.atomic_write(path, o.render_sections(head, secs))


def full_sha(ref):
    """The full commit SHA of a ref in the current repo, or None."""
    if ref.startswith("-"):
        return None
    r = subprocess.run(["git", "rev-parse", "--verify", "--quiet", "--end-of-options", ref + "^{commit}"],
                       capture_output=True, text=True, check=False)
    return r.stdout.strip() if r.returncode == 0 and re.fullmatch(r"[0-9a-f]{40}", r.stdout.strip()) else None


def resolve_range(spec):
    """'A..B' or 'A...B' with both ends resolved to full SHAs. The pre-push review gate matches commits against the
    stored range and accepts only SHAs: a branch name would move with later commits, origin/<b> would go empty."""
    m = re.fullmatch(r"(.+?)(\.\.\.?)(.+)", spec.strip())
    left, right = (full_sha(m.group(1)), full_sha(m.group(3))) if m else (None, None)
    if not left or not right:
        o.die("range '%s' must be <base>..<tip> or <base>...<tip> with both ends resolving to commits here" % spec)
    return "%s%s%s" % (left, m.group(2), right)


def new_range(a):
    """The range of a new record: --range, else the lane record's base...checkpoint (printed), else refuse."""
    if a.range:
        return resolve_range(a.range)
    lane = o.load_lane(o.lane_path(a.issue))
    base, tip = lane.get("base", ""), lane.get("checkpoint", "")
    if base and tip and full_sha(base) and full_sha(tip):
        rng = resolve_range("%s...%s" % (base, tip))
        print("range: %s (from the lane record of #%s)" % (rng, a.issue), file=sys.stderr)
        return rng
    o.die("no --range given and the lane record of #%s has no base and checkpoint that resolve here; "
          "pass --range <base>...<tip>" % a.issue)


def also_of(head):
    return {m for l in head if l.startswith("also:") for m in re.findall(r"#(\d+)", l)}


def patch_id(sha):
    """`git patch-id --stable` of one commit, or None (a merge, an empty commit or a git failure never match)."""
    show = subprocess.run(["git", "show", "--no-ext-diff", "--no-textconv", "--format=", sha], capture_output=True,
                          check=False)
    if show.returncode != 0:
        return None
    pid = subprocess.run(["git", "patch-id", "--stable"], input=show.stdout, capture_output=True, check=False)
    words = pid.stdout.split()
    return words[0].decode() if pid.returncode == 0 and words else None


def rebased_twin(head, secs, rl, sha):
    """The commit of the record that `sha` is a rebased copy of (same stable patch id), or None (#905). Candidates are
    the commits of the recorded range, of the earlier verified SHAs, and those after the range end that a ref or reflog still holds; a
    differing patch id never matches, so changed code still needs a delta review with a fresh --range."""
    _, left, _, right, _ = rl
    ends = {right}
    for l in o.section(secs, "findings"):
        f = o.parse_finding(l)
        m = re.fullmatch(r"verified:([0-9a-f]{40})", f["status"]) if f else None
        if m:
            ends.add(m.group(1))
    want = patch_id(sha)
    if not want:
        return None
    cands = [["%s..%s" % (left, end)] for end in sorted(ends)]
    # what came after the range end before the rebase lives on in refs and reflogs only
    # an identical patch id means the same diff, so nothing unread passes (extend's left bound is the same case)
    cands.append(["--reflog", "--all", "--ancestry-path", "--not", right])
    for spec in cands:
        for c in subprocess.run(["git", "rev-list", "--no-merges", *spec], capture_output=True, text=True,
                                check=False).stdout.split():
            if patch_id(c) == want:
                return c
    return None


def note_rebased(head, new, old):
    head.append("rebased: %s <- %s" % (new, old))


def cmd_extend(a):
    path = target(a)
    head, secs = load(path)
    new = full_sha(a.to)
    if not new:
        o.die("--to %s does not resolve to a commit here" % a.to)
    rl = range_line(head)
    if not rl:
        o.die("the record's range is not <sha>..<sha> (hex ends) that resolve here; it cannot be extended")
    idx, left, op, right, note = rl
    if any(not o.is_closed(f) or f["status"] not in ("verified", "deferred", "wontfix")
           for f in (o.parse_finding(l) for l in o.section(secs, "findings")) if f):
        o.die("a finding is not verified, deferred or wontfix (a wontfix or deferred critical or high counts as open): extend the range "
              "only after the reviewer verified every finding (fixed is a claim)")
    if new == right:
        pass
    elif subprocess.run(["git", "merge-base", "--is-ancestor", right, new], check=False).returncode == 0:
        pass
    elif patch_id(new) and patch_id(new) == patch_id(right):  # the range end itself, rebased (#905)
        note_rebased(head, new, right)
    else:
        o.die("%s is not a descendant of the current range end; a rebase that changed code gets a delta review with "
              "a fresh --range" % a.to)
    own = {str(a.issue)} | also_of(head)
    subjects = subprocess.run(["git", "log", "--format=%h %s", "%s..%s" % (right, new)], capture_output=True,
                              text=True, check=False).stdout.splitlines()
    foreign = [l for l in subjects if set(re.findall(r"#(\d+)", l)) - own]
    if foreign:
        o.die("the new commits name issues the record does not list (the reviewer adds them with `review.py also`):\n  "
              + "\n  ".join(foreign[:10]))
    head[idx] = "range: %s%s%s%s" % (left, op, new, note)
    save(path, head, secs)


def cmd_also(a):
    path = target(a)
    head, secs = load(path)
    nums = sorted({re.fullmatch(r"#?(\d+)", t).group(1) for t in a.issues if re.fullmatch(r"#?(\d+)", t)}, key=int)
    if len(nums) != len(a.issues):
        o.die("issues must be given as #N")
    line = "also: " + " ".join("#" + n for n in nums)
    idx = next((i for i, l in enumerate(head) if l.startswith("also:")), None)
    if idx is None:
        idx = next((i for i, l in enumerate(head) if l.startswith("range:")), len(head) - 1) + 1
        head.insert(idx, line)
    else:
        head[idx] = line
    save(path, head, secs)


def normalize_record(path):
    """Full SHAs for the range ends and the fixed:/verified: details of one record; returns the unresolved tokens."""
    head, secs = load(path)
    bad = []

    def full(tok):
        f = full_sha(tok)
        if not f:
            bad.append(tok)
        return f or tok

    for i, l in enumerate(head):
        m = re.fullmatch(r"range:\s*(\S+?)(\.\.\.?)(\S+)(.*)", l.strip())
        if m:
            ends = [hex_ref(m.group(1)), hex_ref(m.group(3))]
            if all(ends):
                head[i] = "range: %s%s%s%s" % (ends[0], m.group(2), ends[1], m.group(4))
            else:  # a branch or remote-tracking name is never frozen at its current tip
                bad.extend(t for t, e in ((m.group(1), ends[0]), (m.group(3), ends[1])) if not e)
    finds = o.section(secs, "findings")
    for i, l in enumerate(finds):
        f = o.parse_finding(l)
        if f and f["status"] in ("fixed", "verified") and f["detail"] and not f["detail"].startswith("#"):
            finds[i] = re.sub(r"status=(fixed|verified)[: ][0-9a-f]{7,40}",
                              lambda _m: "status=%s:%s" % (f["status"], full(f["detail"])), l, count=1)
    save(path, head, secs)
    return bad


def cmd_normalize(a):
    d = os.path.join(o.state_dir(), "reviews")
    files = o.review_files(a.issue) if a.issue else sorted(
        os.path.join(d, n) for n in os.listdir(d) if n.endswith(".md")) if os.path.isdir(d) else []
    for path in files:
        bad = normalize_record(path)
        print("%s%s" % (os.path.basename(path), ("  unresolved: " + " ".join(bad)) if bad else ""))


def cmd_add(a):
    path = o.review_path(a.issue, a.reviewer)
    if os.path.exists(path):
        head, secs = load(path)
    else:
        head = ["issue: %s" % a.issue, "range: %s" % new_range(a),
                "reviewer: %s" % a.reviewer, "started: %s" % o.now_iso()]
        secs = []
    letter = o.SEVERITIES[a.sev]
    finds = o.section(secs, "findings")
    ids = [int(m.group(1)) for l in finds for m in [re.match(r"^- \[%s(\d+)\]" % letter, l)] if m]
    fid = "%s%d" % (letter, max(ids, default=0) + 1)
    line = "- [%s] severity=%s status=open file=%s | %s" % (fid, a.sev, o.clean(a.file), o.clean(a.summary))
    if a.scenario:
        line += " | scenario: " + o.clean(a.scenario)
    line += " | fix: " + o.clean(a.fix)
    finds.append(line)
    cov = o.section(secs, "coverage")
    if not cov:
        cov.extend(["- done: nothing recorded yet", "- remaining: not recorded"])
    if not o.section(secs, "verdict"):
        o.section(secs, "verdict").append("pending")
    save(path, head, secs)
    print(fid)


def cmd_coverage(a):
    path = target(a)
    head, secs = load(path)
    cov = o.section(secs, "coverage")
    cur = {"done": "", "remaining": ""}
    for l in cov:
        m = re.match(r"^- (done|remaining):\s*(.*)$", l)
        if m:
            cur[m.group(1)] = m.group(2)
    if a.done is not None:
        cur["done"] = o.clean(a.done)
    if a.remaining is not None:
        cur["remaining"] = o.clean(a.remaining)
    cov[:] = ["- done: " + cur["done"], "- remaining: " + cur["remaining"]]
    save(path, head, secs)


def cmd_verdict(a):
    path = target(a)
    head, secs = load(path)
    o.section(secs, "verdict")[:] = [o.clean(" ".join(a.text))]
    save(path, head, secs)


EPIC = "642"  # the first-light epic: never a valid deferral target


def hex_ref(tok):
    """Full SHA of a hex token only: a branch name would freeze at its current tip (#686 L3)."""
    return full_sha(tok) if re.fullmatch(r"[0-9a-f]{7,40}", tok) else None


def range_line(head):
    """(index, left, op, right, note) of the range: line with both ends resolved from hex tokens, or None."""
    for i, l in enumerate(head):
        m = re.fullmatch(r"range:\s*(\S+?)(\.\.\.?)(\S+)(.*)", l.strip())
        if m:
            left, right = hex_ref(m.group(1)), hex_ref(m.group(3))
            return (i, left, m.group(2), right, m.group(4)) if left and right else None
    return None


def open_issue(num):
    """True when GitHub says issue num is open (a deferred finding must point at live follow-up work)."""
    r = subprocess.run(["gh", "issue", "view", num, "--json", "state", "--jq", ".state"], capture_output=True,
                       text=True, check=False)
    return r.returncode == 0 and r.stdout.strip() == "OPEN"


def verified_refusal(rl, sha, twin=None):
    """Why a verified SHA cannot count, or None: it must be one non-merge commit inside the range or after its end
    (a fix elsewhere gets a delta review with a fresh --range; a merge brings in commits nobody read)."""
    _, left, _, right, _ = rl
    parents = subprocess.run(["git", "rev-list", "--parents", "-n", "1", sha], capture_output=True, text=True,
                             check=False).stdout.split()
    if len(parents) > 2:
        return "%s is a merge commit" % sha[:12]
    inside = subprocess.run(["git", "rev-list", "%s..%s" % (left, right)], capture_output=True, text=True,
                            check=False).stdout.split()
    after = subprocess.run(["git", "merge-base", "--is-ancestor", right, sha], check=False).returncode == 0
    if sha not in inside and not after and not twin:
        return "%s lies neither in the record's range nor after its end" % sha[:12]
    return None


def cmd_resolve(a):
    path = target(a)
    head, secs = load(path)
    if a.status not in o.FINDING_STATUS:
        o.die("status must be one of: " + " | ".join(o.FINDING_STATUS))
    if a.status in ("fixed", "verified") and not (a.detail and re.fullmatch(r"[0-9a-f]{7,40}", a.detail)):
        o.die("%s needs a commit sha" % a.status)
    if a.status in ("fixed", "verified"):
        full = full_sha(a.detail)
        if not full and a.status == "verified":
            o.die("verified needs a sha that resolves to a commit here (the gate counts only full SHAs)")
        a.detail = full or a.detail
    if a.status == "verified":
        rl = range_line(head)
        twin = rebased_twin(head, secs, rl, a.detail) if rl else None
        why = verified_refusal(rl, a.detail, twin) if rl else "the record's range does not resolve to <sha>..<sha> here"
        if why:
            o.die("verified: " + why)
        if twin and twin != a.detail:
            note_rebased(head, a.detail, twin)
    if a.status == "deferred":
        if not (a.detail and re.fullmatch(r"#\d+", a.detail)):
            o.die("deferred needs the follow-up issue as #N")
        if a.detail[1:] in (str(a.issue), EPIC):
            o.die("deferred must point at a follow-up issue, not the record's own issue or the epic")
        sev = next((f["severity"] for f in (o.parse_finding(l) for l in o.section(secs, "findings"))
                    if f and f["id"] == a.id), "")
        if sev in ("critical", "high"):
            o.die("a critical or high finding cannot be deferred: fix it or the verdict is not ok")
        if not open_issue(a.detail[1:]):
            o.die("follow-up issue %s is not open (or gh cannot read it); open one first" % a.detail)
    if a.status == "wontfix" and not a.detail:
        o.die("wontfix needs a reason")
    if a.status == "wontfix" and any(f and f["id"] == a.id and f["severity"] in ("critical", "high")
                                     for f in (o.parse_finding(l) for l in o.section(secs, "findings"))):
        o.die("a critical or high finding cannot be waved off as wontfix: fix it or the verdict is not ok")
    token = a.status
    if a.detail and a.status != "open":
        token += ":" + re.sub(r"\s+", "-", o.clean(a.detail))
    finds = o.section(secs, "findings")
    for i, l in enumerate(finds):
        f = o.parse_finding(l)
        if f and f["id"] == a.id:
            finds[i] = re.sub(r"status=\S+", lambda _m: "status=" + token, l, count=1)
            save(path, head, secs)
            return
    o.die("no finding " + a.id)


def cmd_show(a):
    sys.stdout.write(o.read(target(a)))


def locked_cmd(fn):
    """Hold the record lock over the whole read-modify-write, not just the final rename."""
    def run(a):
        with o.locked(os.path.join(o.state_dir(), "reviews")):
            return fn(a)
    return run


def main(argv=None):
    p = argparse.ArgumentParser(prog="review")
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("add")
    s.add_argument("issue")
    s.add_argument("reviewer")
    s.add_argument("--sev", required=True, choices=sorted(o.SEVERITIES))
    s.add_argument("--file", required=True)
    s.add_argument("--summary", required=True)
    s.add_argument("--fix", required=True)
    s.add_argument("--scenario")
    s.add_argument("--range")
    s.set_defaults(fn=locked_cmd(cmd_add))
    s = sub.add_parser("coverage")
    s.add_argument("issue")
    s.add_argument("--reviewer")
    s.add_argument("--done")
    s.add_argument("--remaining")
    s.set_defaults(fn=locked_cmd(cmd_coverage))
    s = sub.add_parser("verdict")
    s.add_argument("issue")
    s.add_argument("text", nargs="+")
    s.add_argument("--reviewer")
    s.set_defaults(fn=locked_cmd(cmd_verdict))
    s = sub.add_parser("resolve")
    s.add_argument("issue")
    s.add_argument("id")
    s.add_argument("status")
    s.add_argument("detail", nargs="?")
    s.add_argument("--reviewer")
    s.set_defaults(fn=locked_cmd(cmd_resolve))
    s = sub.add_parser("normalize")
    s.add_argument("issue", nargs="?")
    s.set_defaults(fn=locked_cmd(cmd_normalize))
    s = sub.add_parser("extend")
    s.add_argument("issue")
    s.add_argument("--to", required=True)
    s.add_argument("--reviewer")
    s.set_defaults(fn=locked_cmd(cmd_extend))
    s = sub.add_parser("also")
    s.add_argument("issue")
    s.add_argument("issues", nargs="+")
    s.add_argument("--reviewer")
    s.set_defaults(fn=locked_cmd(cmd_also))
    s = sub.add_parser("show")
    s.add_argument("issue")
    s.add_argument("--reviewer")
    s.set_defaults(fn=cmd_show)
    a = p.parse_args(argv)
    a.fn(a)


if __name__ == "__main__":
    main()
