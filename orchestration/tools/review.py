#!/usr/bin/env python3
"""Review records (orchestration/records.md): append findings as they are confirmed.

  review add <issue> <reviewer> --sev high --file f:l --summary .. --fix .. [--scenario ..] [--range ..]
  review coverage <issue> [--reviewer R] [--done ..] [--remaining ..]
  review verdict <issue> <verdict...> [--reviewer R]
  review resolve <issue> <id> <fixed|verified|wontfix|deferred|open> [sha-reason-or-#issue] [--reviewer R]
      verified stores the full SHA; deferred:#N needs an open follow-up issue N (gh issue view)
  review extend <issue> --to <sha> [--reviewer R]   move the range end to a descendant once every finding is
      verified or deferred (fixed is the implementer's claim and never counts); both range forms;
      --rebased when the reviewed commits were rebased (the new end need only descend from the range base)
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


def cmd_extend(a):
    path = target(a)
    head, secs = load(path)
    new = full_sha(a.to)
    if not new:
        o.die("--to %s does not resolve to a commit here" % a.to)
    idx = next((i for i, l in enumerate(head) if l.startswith("range:")), None)
    m = re.fullmatch(r"range:\s*(\S+?)(\.\.\.?)(\S+)", head[idx].strip()) if idx is not None else None
    left, right = (full_sha(m.group(1)), full_sha(m.group(3))) if m else (None, None)
    if not left or not right:
        o.die("the record's range does not resolve to <sha>..<sha> here; it cannot be extended")
    if any(f["status"] not in ("verified", "deferred")
           for f in (o.parse_finding(l) for l in o.section(secs, "findings")) if f):
        o.die("a finding is not verified or deferred: extend the range only after the reviewer verified every "
              "finding (fixed is a claim)")
    anc = lambda x: subprocess.run(["git", "merge-base", "--is-ancestor", x, new], check=False).returncode == 0
    if not anc(right if not a.rebased else left):
        o.die("%s is not a descendant of the current range %s (a rebased branch: --rebased, base must be an ancestor)"
              % (a.to, "end" if not a.rebased else "base"))
    head[idx] = "range: %s%s%s" % (left, m.group(2), new)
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
            head[i] = "range: %s%s%s%s" % (full(m.group(1)), m.group(2), full(m.group(3)), m.group(4))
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


def open_issue(num):
    """True when GitHub says issue num is open (a deferred finding must point at live follow-up work)."""
    r = subprocess.run(["gh", "issue", "view", num, "--json", "state", "--jq", ".state"], capture_output=True,
                       text=True, check=False)
    return r.returncode == 0 and r.stdout.strip() == "OPEN"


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
    if a.status == "deferred":
        if not (a.detail and re.fullmatch(r"#\d+", a.detail)):
            o.die("deferred needs the follow-up issue as #N")
        if not open_issue(a.detail[1:]):
            o.die("follow-up issue %s is not open (or gh cannot read it); open one first" % a.detail)
    if a.status == "wontfix" and not a.detail:
        o.die("wontfix needs a reason")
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
    s.add_argument("--rebased", action="store_true",
                   help="the reviewed commits were rebased: the new end need only descend from the range base")
    s.set_defaults(fn=locked_cmd(cmd_extend))
    s = sub.add_parser("show")
    s.add_argument("issue")
    s.add_argument("--reviewer")
    s.set_defaults(fn=cmd_show)
    a = p.parse_args(argv)
    a.fn(a)


if __name__ == "__main__":
    main()
