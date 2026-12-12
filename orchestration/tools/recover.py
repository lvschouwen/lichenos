#!/usr/bin/env python3
"""Deterministic, read-only startup report: worktrees, lane and review records reconciled against git.

Never deletes, resets or cleans anything. Apart from the BUILDS section and the owner-gone lane flags
(live /proc state, #887), the output depends only on git, the record dir and the bench dir, never on the
clock, so two runs over unchanged state are byte-identical.
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
from datetime import datetime

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import builds  # noqa: E402
import orchrec as o  # noqa: E402

BENCH_LOCK = "bench" + ".lock"
WIP_RE = re.compile(r"^wip(\(|:)")
HEX_RE = re.compile(r"^[0-9a-f]{7,40}$")


def git(repo, *args):
    r = subprocess.run(["git", "--no-optional-locks", "-C", repo] + list(args), capture_output=True, text=True)
    return r.returncode, r.stdout.strip()


def rev(repo, ref, short=True):
    rc, out = git(repo, "rev-parse", "--verify", "-q", ref + "^{commit}")
    if rc != 0 or not out:
        return ""
    return git(repo, "rev-parse", "--short=8", out)[1] if short else out


def is_ancestor(repo, a, b):
    return git(repo, "merge-base", "--is-ancestor", a, b)[0] == 0


def pick_base(repo, head, bases):
    """The base remote ref this branch forked from: the one whose merge-base with HEAD is newest."""
    best, best_mb = "", ""
    for b in bases:
        rc, mb = git(repo, "merge-base", b, head)
        if rc != 0 or not mb:
            continue
        if not best or (mb != best_mb and is_ancestor(repo, best_mb, mb)):
            best, best_mb = b, mb
    return best


def worktrees(repo):
    _, out = git(repo, "worktree", "list", "--porcelain")
    items, cur = [], None
    for line in out.splitlines() + [""]:
        if not line:
            if cur and not cur.get("bare"):
                items.append(cur)
            cur = None
            continue
        key, _, val = line.partition(" ")
        if key == "worktree":
            cur = {"path": val}
        elif cur is not None:
            cur[key] = val or True
    return items


def wip_commits(repo, base, tip):
    _, out = git(repo, "log", "--format=%h %s", "--abbrev=8", base + ".." + tip)
    res = []
    for l in out.splitlines():
        sha, _, subj = l.partition(" ")
        if WIP_RE.match(subj):
            res.append(sha)
    return res


def describe_wt(wt, bases, main_path):
    path = wt["path"]
    info = {"path": path, "main": path == main_path, "head": "", "dirty": 0, "untracked": 0,
            "base": "", "ahead": 0, "behind": 0, "wip": [], "claim": "",
            "branch": wt.get("branch", "").replace("refs/heads/", "") or "(detached)"}
    if not os.path.isdir(path):
        info["missing"] = True
        return info
    info["head"] = rev(path, "HEAD")
    _, st = git(path, "status", "--porcelain")
    for l in st.splitlines():
        if l.startswith("??"):
            info["untracked"] += 1
        elif l:
            info["dirty"] += 1
    info["base"] = pick_base(path, "HEAD", bases)
    if info["base"]:
        rc, lr = git(path, "rev-list", "--left-right", "--count", info["base"] + "...HEAD")
        if rc == 0:
            info["behind"], info["ahead"] = (int(x) for x in lr.split())
        info["wip"] = wip_commits(path, info["base"], "HEAD")
    claim = os.path.join(main_path, ".claude", "worktrees", ".claims", os.path.basename(path))
    if os.path.isfile(claim):
        info["claim"] = " ".join(o.read(claim).split())
    return info


def unfinished(info):
    return bool(info["dirty"] or info["untracked"] or info["wip"])


def report_worktrees(infos, out):
    out.append("== WORKTREES ==")
    for i in infos:
        tag = " (main checkout)" if i["main"] else ""
        if i.get("missing"):
            out.append("%s%s: directory missing (prunable)" % (i["path"], tag))
            continue
        line = "%s%s: %s @ %s, dirty %d, untracked %d" % (
            i["path"], tag, i["branch"], i["head"], i["dirty"], i["untracked"])
        if i["base"]:
            line += ", %d ahead / %d behind %s" % (i["ahead"], i["behind"], i["base"])
        out.append(line)
        if i["wip"]:
            out.append("  wip commits: " + " ".join(i["wip"]))
        if i["claim"]:
            out.append("  claim: " + i["claim"])
        if not i["main"] and unfinished(i):
            out.append("  PRESERVE: unfinished work, do not reset or clean this slot")


def parse_ts(s):
    try:
        d = datetime.fromisoformat(s.strip())
    except ValueError:
        return None
    return d if d.tzinfo else d.astimezone()


def load_dir(orch, sub, loader):
    d = os.path.join(orch, sub)
    if not os.path.isdir(d):
        return []
    return [(n[:-3], loader(o.read(os.path.join(d, n)))) for n in sorted(os.listdir(d)) if n.endswith(".md")]


def resolve_slot(slot, main_path):
    """A record may hold the bare slot name (wt-4) or the absolute path."""
    if slot and not os.path.isabs(slot):
        return os.path.join(main_path, ".claude", "worktrees", slot)
    return slot


def reconcile_lane(repo, rec, by_branch, by_path, main_path):
    """-> (flags, facts); facts feed the report and the next actions."""
    flags, facts = [], {"tip": "", "wip": []}
    status, branch = rec.get("status", "?"), rec.get("branch", "")
    slot = resolve_slot(rec.get("slot", ""), main_path)
    if status == "merged":
        return flags, facts
    ref = "refs/heads/" + branch
    tip = rev(repo, ref) if branch else ""
    facts["tip"] = tip
    if not tip:
        flags.append("branch %s missing" % (branch or "(none recorded)"))
    wt = by_branch.get(branch) or by_path.get(slot)
    if slot and not os.path.isdir(slot):
        flags.append("slot %s missing" % slot)
    if wt and wt["dirty"] and status in ("ready-for-review", "ready-to-merge"):
        flags.append("slot dirty (%d files) but record says %s" % (wt["dirty"], status))
    cp = rec.get("checkpoint", "")
    if tip and HEX_RE.match(cp):
        full = rev(repo, cp, short=False)
        if not full or not is_ancestor(repo, full, ref):
            flags.append("checkpoint %s not on branch %s" % (cp, branch))
        elif rev(repo, cp) != tip:
            flags.append("checkpoint %s behind branch tip %s" % (cp, tip))
    if tip:
        _, cd = git(repo, "log", "-1", "--format=%cI", ref)
        upd, cdt = parse_ts(rec.get("updated", "")), parse_ts(cd)
        if upd and cdt and upd < cdt:
            flags.append("record older than branch tip (%s)" % tip)
    if wt:
        facts["wip"] = wt["wip"]
    return flags, facts


def lane_action(issue, rec, wt):
    where = (wt or {}).get("path") or rec.get("slot", "?")
    cp, nxt = rec.get("checkpoint", "?"), rec.get("next", "?")
    if wt and wt["dirty"] + wt["untracked"]:
        return (0, "preserve %s (%d dirty, %d untracked), then resume #%s from checkpoint %s: %s" % (
            where, wt["dirty"], wt["untracked"], issue, cp, nxt))
    return (0, "resume #%s in %s from checkpoint %s: %s" % (issue, where, cp, nxt))


def report_lanes(repo, orch, infos, out, actions):
    by_branch = {w["branch"]: w for w in infos if not w.get("missing")}
    by_path = {w["path"]: w for w in infos}
    main_path = next((w["path"] for w in infos if w["main"]), repo)
    out.append("== LANES ==")
    result = {}
    ls = load_dir(orch, "lanes", o.parse_lane)
    if not ls:
        out.append("(no lane records)")
    for issue, rec in ls:
        flags, facts = reconcile_lane(repo, rec, by_branch, by_path, main_path)
        result[issue] = (rec, facts)
        status = rec.get("status", "?")
        out.append("#%s %s [%s] branch %s tip %s checkpoint %s" % (
            issue, rec.get("owner", "?"), status, rec.get("branch", "?"), facts["tip"] or "-",
            rec.get("checkpoint", "?")))
        out.append("  next: " + rec.get("next", "?"))
        for fl in flags:
            out.append("  FLAG: " + fl)
            actions.append((2, "reconcile #%s: %s" % (issue, fl)))
        wt = by_branch.get(rec.get("branch", ""))
        if status in builds.ACTIVE and builds.owner_gone(resolve_slot(rec.get("slot", ""), main_path)):
            out.append("  OWNER-GONE? no process runs in the slot (an in-process agent has none)")
        if status in ("implementing", "wip-checkpoint", "review-fixes"):
            actions.append(lane_action(issue, rec, wt))
        elif status == "blocked":
            actions.append((2, "unblock #%s: %s" % (issue, rec.get("blockers", "?"))))
        elif status == "ready-for-review" and rec.get("review", "none") == "none":
            actions.append((1, "start review of #%s (%s)" % (issue, rec.get("branch", "?"))))
    return result


def delta_range(repo, rng, tip):
    end = o.range_end(rng)
    if not tip or not end:
        return ""
    e = rev(repo, end)
    if not e or e == tip:
        return ""
    if is_ancestor(repo, rev(repo, end, short=False), rev(repo, tip, short=False)):
        return "%s..%s" % (e, tip)
    return "%s..%s (range end is not an ancestor of the tip, branch rewritten: review the full range)" % (e, tip)


def report_reviews(repo, orch, lane_res, out, actions):
    out.append("== REVIEWS ==")
    rs = load_dir(orch, "reviews", o.parse_review)
    if not rs:
        out.append("(no review records)")
    verdicts = {}
    for name, r in rs:
        issue = r["meta"].get("issue", name.split("-", 1)[0])
        verdicts.setdefault(issue, []).append(o.verdict_ok(r))
        op = [f for f in r["findings"] if not o.is_closed(f)]
        out.append("%s.md: verdict %s, %d findings (%d open)" % (name, r["verdict"], len(r["findings"]), len(op)))
        if r["verdict"].startswith("pending"):
            rem = r["coverage"]["remaining"] or "unknown"
            out.append("  remaining: " + rem)
            tip = lane_res[issue][1]["tip"] if issue in lane_res else ""
            delta = delta_range(repo, r["meta"].get("range", ""), tip)
            if delta:
                out.append("  delta range: " + delta)
            actions.append((1, "resume review %s: remaining %s%s" % (name, rem, "; delta " + delta if delta else "")))
        elif not verdicts[issue][-1]:
            actions.append((1, "fix findings of review %s (%s): %d open" % (name, r["verdict"], len(op))))
    return verdicts


def report_ready(lane_res, verdicts, out, actions):
    out.append("== READY TO MERGE ==")
    ready = []
    for issue, (rec, facts) in sorted(lane_res.items()):
        if rec.get("status") != "ready-to-merge":
            continue
        if facts["wip"]:
            out.append("#%s not ready: wip commits %s" % (issue, " ".join(facts["wip"])))
        elif not all(verdicts.get(issue, [])):  # reviews are optional (#807); one that ran must be ok
            out.append("#%s not ready: an open review (pending or not ok)" % issue)
        else:
            ready.append(issue)
    for issue in ready:
        rec, facts = lane_res[issue]
        out.append("#%s %s (tip %s)" % (issue, rec.get("branch", "?"), facts["tip"]))
        actions.append((3, "merge #%s (%s) after rebase and the gate" % (issue, rec.get("branch", "?"))))
    if not ready:
        out.append("(none)")


def report_bench(bench_dir, out, actions):
    out.append("== BENCH ==")
    lock = os.path.join(bench_dir, BENCH_LOCK)
    if os.path.isfile(lock):
        body = [l.strip() for l in o.read(lock).strip().splitlines()[:10]]
        out.append("lock held: " + (" | ".join(body) or "(empty)"))
        actions.append((4, "bench is claimed: wait for the holder before any badge work"))
    else:
        out.append("lock: none")
    exe = shutil.which("lichen-bench")
    if exe:
        try:
            r = subprocess.run([exe, "job", "list"], capture_output=True, text=True, timeout=20)
        except (subprocess.TimeoutExpired, OSError):
            r = None
        if r is not None and r.returncode == 0:
            lines = sorted(l for l in r.stdout.strip().splitlines() if l.strip())
            out.append("jobs: " + ("\n  ".join(lines) or "(none)"))
            return
    out.append("jobs: not available (lichen-bench job list, #668)")


def build_report(repo, orch, bench_dir, bases):
    wts = worktrees(repo)
    main_path = wts[0]["path"] if wts else repo
    infos = sorted((describe_wt(w, bases, main_path) for w in wts), key=lambda i: i["path"])
    out, actions = [], []
    report_worktrees(infos, out)
    for i in infos:
        if not i["main"] and not i.get("missing") and unfinished(i):
            actions.append((0, "preserve %s: %d dirty, %d untracked, wip %s" % (
                i["path"], i["dirty"], i["untracked"], " ".join(i["wip"]) or "none")))
    lane_res = report_lanes(repo, orch, infos, out, actions)
    # a lane record already says what to do with its slot: drop the generic line for it
    actions[:] = [a for a in actions if not any(
        a[1].startswith("preserve %s:" % i["path"]) and
        any(b[1].startswith("preserve %s (" % i["path"]) for b in actions) for i in infos)]
    verdicts = report_reviews(repo, orch, lane_res, out, actions)
    report_ready(lane_res, verdicts, out, actions)
    report_bench(bench_dir, out, actions)
    builds.report(orch, out, actions)
    out.append("== NEXT ACTIONS ==")
    ordered = sorted(set(actions))
    if not ordered:
        out.append("1. nothing pending: pick the critical path from the open issues")
    for n, (_, text) in enumerate(ordered, 1):
        out.append("%d. %s" % (n, text))
    return "\n".join(out) + "\n"


def main(argv=None):
    p = argparse.ArgumentParser(prog="recover")
    p.add_argument("--repo", default=".")
    p.add_argument("--bases", default="origin/v3,origin/main")
    a = p.parse_args(argv)
    bench = os.environ.get("LICHEN_BENCH_DIR") or os.path.expanduser("~/badge-logs")
    sys.stdout.write(build_report(os.path.abspath(a.repo), o.state_dir(), bench, a.bases.split(",")))


if __name__ == "__main__":
    main()
