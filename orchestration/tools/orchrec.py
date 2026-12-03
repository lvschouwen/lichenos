"""Shared reader/writer for the Lichen orchestration records (format v1, see orchestration/records.md).

Stdlib only. Every write is tmp + rename under an advisory lock, so a session killed mid-write leaves
the old file intact.
"""
import contextlib
import fcntl
import os
import re
import sys
import tempfile
from datetime import datetime

LANE_KEYS = ["issue", "owner", "slot", "branch", "base", "checkpoint", "status", "tests",
             "review", "blockers", "next", "updated"]
LANE_STATUS = ["implementing", "wip-checkpoint", "ready-for-review", "review-fixes",
               "ready-to-merge", "merged", "blocked"]
SEVERITIES = {"critical": "C", "high": "H", "medium": "M", "low": "L"}
FINDING_STATUS = ["open", "fixed", "wontfix", "verified", "deferred"]
CLOSED = ("fixed", "wontfix", "verified", "deferred")


def die(msg):
    print("error: " + msg, file=sys.stderr)
    sys.exit(2)


def state_dir():
    return os.environ.get("LICHEN_ORCH_DIR") or os.path.expanduser("~/.local/state/lichen-orch")


def now_iso():
    return datetime.now().astimezone().isoformat(timespec="seconds")


def clean(value):
    value = str(value)
    if "\n" in value or "\r" in value:
        die("values are one line")
    return value.strip()


_HELD = set()


@contextlib.contextmanager
def locked(d):
    """Exclusive lock on the record dir; re-entrant in one process so load+save can share it."""
    if d in _HELD:
        yield
        return
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, ".lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        _HELD.add(d)
        try:
            yield
        finally:
            _HELD.discard(d)


def atomic_write(path, text):
    d = os.path.dirname(path)
    with locked(d):
        fd, tmp = tempfile.mkstemp(prefix=".tmp-", dir=d)
        try:
            with os.fdopen(fd, "w") as f:
                f.write(text)
                f.flush()
                os.fsync(f.fileno())
            os.replace(tmp, path)
        except BaseException:
            if os.path.exists(tmp):
                os.unlink(tmp)
            raise


def read(path):
    with open(path) as f:
        return f.read()


# ---- lanes -------------------------------------------------------------------------------------

def check_issue(issue):
    if not re.fullmatch(r"[0-9]+", str(issue)):
        die("bad issue %r (digits only)" % (issue,))
    return str(issue)


def check_reviewer(name):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", str(name)) or ".." in str(name):
        die("bad reviewer name %r" % (name,))
    return str(name)


def lane_path(issue, base=None):
    check_issue(issue)
    return os.path.join(base or state_dir(), "lanes", "%s.md" % issue)


def parse_lane(text):
    rec = {}
    for line in text.splitlines():
        m = re.match(r"^([a-z][a-z0-9_-]*):\s?(.*)$", line)
        if m and m.group(1) not in rec:
            rec[m.group(1)] = m.group(2).strip()
    return rec


def render_lane(rec):
    keys = [k for k in LANE_KEYS if k in rec] + sorted(k for k in rec if k not in LANE_KEYS)
    return "".join("%s: %s\n" % (k, rec[k]) for k in keys)


def load_lane(path):
    return parse_lane(read(path)) if os.path.exists(path) else {}


# ---- reviews -----------------------------------------------------------------------------------

def review_files(issue, base=None):
    check_issue(issue)
    d = os.path.join(base or state_dir(), "reviews")
    if not os.path.isdir(d):
        return []
    return sorted(os.path.join(d, n) for n in os.listdir(d)
                  if n.endswith(".md") and n.split("-", 1)[0] == str(issue))


def review_path(issue, reviewer, base=None):
    check_issue(issue)
    check_reviewer(reviewer)
    return os.path.join(base or state_dir(), "reviews", "%s-%s.md" % (issue, reviewer))


def parse_sections(text):
    """-> (header_lines, [(title, lines)]); unknown sections are kept so a rewrite loses nothing."""
    head, secs = [], []
    for line in text.splitlines():
        if line.startswith("## "):
            secs.append((line[3:].strip(), []))
        elif secs:
            secs[-1][1].append(line)
        else:
            head.append(line)
    return head, secs


def render_sections(head, secs):
    out = list(head)
    for title, lines in secs:
        out.append("## " + title)
        out.extend(lines)
    return "\n".join(out) + "\n"


def section(secs, name, create=True):
    for t, lines in secs:
        if t == name:
            return lines
    if not create:
        return None
    lines = []
    secs.append((name, lines))
    return lines


FINDING_RE = re.compile(r"^- \[([A-Za-z]+\d+)\]\s*(.*)$")


def parse_finding(line):
    m = FINDING_RE.match(line)
    if not m:
        return None
    rest = m.group(2)
    sev = re.search(r"severity=(\S+)", rest)
    st = re.search(r"status=(\w+)(?:[: ](#\d+|[0-9a-f]{7,40}))?", rest)
    fl = re.search(r"file=(\S+)", rest)
    return {"id": m.group(1), "severity": sev.group(1) if sev else "?",
            "status": st.group(1) if st else "open", "detail": st.group(2) if st and st.group(2) else "",
            "file": fl.group(1) if fl else "", "line": line}


def parse_review(text):
    head, secs = parse_sections(text)
    meta = parse_lane("\n".join(head))
    finds = [f for f in (parse_finding(l) for l in (section(secs, "findings", False) or [])) if f]
    cov = {"done": "", "remaining": ""}
    for l in section(secs, "coverage", False) or []:
        m = re.match(r"^- (done|remaining):\s*(.*)$", l)
        if m:
            cov[m.group(1)] = m.group(2).strip()
    vlines = [l.strip() for l in (section(secs, "verdict", False) or []) if l.strip()]
    return {"meta": meta, "findings": finds, "coverage": cov,
            "verdict": vlines[0] if vlines else "pending"}


def is_closed(f):
    """A finding is closed when fixed, verified, wontfix or deferred; a wontfix or deferred critical or high one stays
    open, so a record edit cannot wave a serious finding off (#686)."""
    return f["status"] in CLOSED and not (f["status"] in ("deferred", "wontfix") and f["severity"] in ("critical", "high"))


def verdict_ok(rev):
    """ok-to-merge, or ok-after whose listed findings are all closed."""
    v = rev["verdict"]
    if v.startswith("ok-to-merge"):
        return True
    if v.startswith("ok-after"):
        ids = [x.strip() for x in v.split(":", 1)[1].split(",") if x.strip()] if ":" in v else []
        by_id = {f["id"]: f for f in rev["findings"]}
        return all(i in by_id and is_closed(by_id[i]) for i in ids)
    return False


def range_end(rng):
    parts = (rng or "").split()
    if not parts:
        return ""
    return re.split(r"\.\.\.?", parts[0])[-1]
