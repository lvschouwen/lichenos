#!/usr/bin/env python3
"""Review records (orchestration/records.md): append findings as they are confirmed.

  review add <issue> <reviewer> --sev high --file f:l --summary .. --fix .. [--scenario ..] [--range ..]
  review coverage <issue> [--reviewer R] [--done ..] [--remaining ..]
  review verdict <issue> <verdict...> [--reviewer R]
  review resolve <issue> <id> <fixed|verified|wontfix|open> [sha-or-reason] [--reviewer R]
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


def resolves(ref):
    r = subprocess.run(["git", "rev-parse", "--verify", "--quiet", ref + "^{commit}"], capture_output=True, check=False)
    return r.returncode == 0


def new_range(a):
    """The range of a new record. The pre-push review gate matches commits against it, so 'unknown' would cover
    nothing: take --range, else the lane record's base...checkpoint when both resolve (printed), else refuse."""
    if a.range:
        return a.range
    lane = o.load_lane(o.lane_path(a.issue))
    base, tip = lane.get("base", ""), lane.get("checkpoint", "")
    if base and tip and resolves(base) and resolves(tip):
        print("range: %s...%s (from the lane record of #%s)" % (base, tip, a.issue), file=sys.stderr)
        return "%s...%s" % (base, tip)
    o.die("no --range given and the lane record of #%s has no base and checkpoint that resolve here; "
          "pass --range <base>...<tip>" % a.issue)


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


def cmd_resolve(a):
    path = target(a)
    head, secs = load(path)
    if a.status not in o.FINDING_STATUS:
        o.die("status must be one of: " + " | ".join(o.FINDING_STATUS))
    if a.status in ("fixed", "verified") and not (a.detail and re.fullmatch(r"[0-9a-f]{7,40}", a.detail)):
        o.die("%s needs a commit sha" % a.status)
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
    s = sub.add_parser("show")
    s.add_argument("issue")
    s.add_argument("--reviewer")
    s.set_defaults(fn=cmd_show)
    a = p.parse_args(argv)
    a.fn(a)


if __name__ == "__main__":
    main()
