#!/usr/bin/env python3
"""Change-aware gate selection for the pre-push hook (#666).

  select.py [select] BASE SHA   JSON {"gates": [...], "paths": {path: reason}, "base": ...}
  select.py scan BASE SHA       scan the added lines of docs-class files for private data; exit 1 on a hit

Every path touched anywhere in BASE..SHA counts: the net diff (both sides of a rename, deletes included) plus every
path of every commit, so a path a later commit reverts still selects its gate. A missing or invalid BASE selects all.
Run it with `python3 -I`; the file name shadows the stdlib `select`, which -I keeps off the path.
"""
import fnmatch
import json
import re
import subprocess
import sys

ORDER = ("docs", "v3", "v2")
ALL = list(ORDER)

# First match wins. Infra before everything so a gate script or hook change always runs every gate; v3/v2 trees
# before the *.md rule so a README under firmware/ still builds (fail closed).
INFRA = ("tools/*", ".claude/hooks/*", ".claude/settings*.json", ".claude/agent-wt.conf",
         "orchestration/tools/*", ".gitignore", ".gitmodules")
V3 = ("v3/*",)
V2 = ("firmware/*", "c6/*", "host_tests/*", "sdapps/*", "shared/*", "third_party/*", "meshcore/*", "esp_hosted/*",
      "meshcore", "esp_hosted")
# Agent definitions and skills are executable policy (tools:, hooks:, allowed-tools in the frontmatter): the docs
# gate scans them, but the review gate treats them as code (#679).
POLICY = (".claude/agents/*", ".claude/skills/*")
DOCS = ("docs/*", ".claude/rules/*", ".claude/docs/*",
        "orchestration/*.md", "orchestration/*/*.md", "*.md", "AUTHORS", "THANKS", "COPYING")


CLAUDE_DOC_DIRS = (".claude/agents/", ".claude/rules/", ".claude/docs/", ".claude/skills/")


def _match(path, pats):
    # fnmatch's * crosses slashes, which is what the directory globs above want
    return any(fnmatch.fnmatchcase(path, p) for p in pats)


def classify(path):
    """Return (gates, reason) for one repo-relative path. infra and unknown list every gate; select() drops the
    ones whose tree is absent from the pushed sha."""
    if path == ".gitattributes" or path.endswith("/.gitattributes"):
        return ALL, "infra"  # can mark files binary or give them a diff driver, which would hide lines from the scan
    if path.startswith(CLAUDE_DOC_DIRS) and not path.endswith(".md"):
        return ALL, "infra"  # scripts and assets there run code or steer agents; only the markdown is docs
    for name, pats, gates in (("infra", INFRA, ALL), ("v3", V3, ["v3"]), ("v2", V2, ["v2"]), ("policy", POLICY, ["docs"]),
                              ("docs", DOCS, ["docs"])):
        if _match(path, pats):
            return gates, name
    return ALL, "unknown"


def _git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], capture_output=True, check=False)


def valid_base(repo, base, sha):
    if not base or not re.fullmatch(r"[0-9a-fA-F]{4,64}", base) or set(base) == {"0"}:
        return False
    for ref in (base, sha):
        if _git(repo, "rev-parse", "-q", "--verify", ref + "^{commit}").returncode != 0:
            return False
    return True


def touched_paths(repo, base, sha):
    paths = set()
    # plumbing with --ignore-submodules=none: diff.ignoreSubmodules and submodule.<n>.ignore cannot hide a pointer move
    out = _git(repo, "diff-tree", "-r", "--name-status", "-M", "-z", "--ignore-submodules=none", "--no-ext-diff",
               "--no-textconv", base, sha).stdout.split(b"\0")
    i = 0
    while i < len(out) and out[i]:
        status = out[i].decode()
        n = 2 if status[0] in "RC" else 1
        paths.update(p.decode("utf-8", "surrogateescape") for p in out[i + 1:i + 1 + n])
        i += 1 + n
    # per-commit, no rename detection: both sides of a rename show up; -m lists merge commits against each parent
    log = _git(repo, "log", "-m", "--no-renames", "--ignore-submodules=none", "--no-ext-diff", "--name-only", "--format=", "-z", f"{base}..{sha}").stdout
    paths.update(p.decode("utf-8", "surrogateescape") for p in log.split(b"\0") if p)
    return sorted(paths)


def available_gates(repo, sha):
    """Gates that can run for the pushed sha: docs always; v3 and v2 only when their entry point is in the tree
    (main has no v3/, so an infra push there must not demand ./v3/check.sh)."""
    gates = ["docs"]
    for gate, entry in (("v3", "v3/check.sh"), ("v2", "firmware/build.sh")):
        # ls-tree: exit 0 with no output is a missing path; a git error says nothing, so the gate stays selected
        r = _git(repo, "ls-tree", "--name-only", sha, "--", entry)
        if r.returncode != 0 or r.stdout.strip():
            gates.append(gate)
    return gates


def select(repo, base, sha):
    avail = available_gates(repo, sha)
    if not valid_base(repo, base, sha):
        return {"gates": avail, "paths": {}, "base": None, "reason": "no valid base, every available gate"}
    gates, reasons = set(), {}
    for p in touched_paths(repo, base, sha):
        g, why = classify(p)
        if why in ("infra", "unknown"):
            g = [x for x in g if x in avail]
        elif why != "docs" and (p.endswith(".md") or _match(p, DOCS)):
            g = g + ["docs"]  # a doc inside a code tree still gets the private-data scan
        gates.update(g)
        reasons[p] = why
    return {"gates": [g for g in ORDER if g in gates], "paths": reasons, "base": base}


IPV4 = re.compile(r"(?<![\d.])(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)(?!\d|\.\d)")
MAC = re.compile(r"(?<![0-9A-Fa-f:-])(?:[0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}(?![0-9A-Fa-f:-])")
HOST = re.compile(r"\b[A-Za-z0-9][A-Za-z0-9-]*\.(?:local|lan|home|internal|localdomain|home\.arpa)\b")
# Not private: loopback, unspecified, masks, the documentation ranges
IP_OK = re.compile(r"^(?:127\.|0\.0\.0\.0$|255\.|192\.0\.2\.|198\.51\.100\.|203\.0\.113\.)")
MARK = "gate-ok"  # a line carrying this is a deliberate example


def scan_line(line):
    hits = [("ipv4", m.group()) for m in IPV4.finditer(line) if not IP_OK.match(m.group())]
    hits += [("mac", m.group()) for m in MAC.finditer(line)]
    hits += [("host", m.group()) for m in HOST.finditer(line)]
    return hits


EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"


def _docs_class(path):
    return classify(path)[1] in ("docs", "policy") or path.endswith(".md")


def _commit_scan(repo, commit, parent):
    """Added lines of docs-class files in one commit against one parent.

    The file list comes from --name-only -z and each file is diffed on its own, so an added line that looks like a
    diff header ("++ x" shows as "+++ x") cannot switch the path; every line after the first hunk header counts."""
    g = ["-c", "core.quotePath=false"]
    names = _git(repo, *g, "diff", "--no-renames", "--name-only", "-z", parent, commit).stdout.split(b"\0")
    found = []
    for raw in names:
        if not raw:
            continue
        path = raw.decode("utf-8", "surrogateescape")
        if not _docs_class(path):
            continue
        diff = _git(repo, *g, "diff", "-U0", "--no-color", "--no-renames", "--text", "--no-textconv",
                    "--no-ext-diff", parent, commit, "--",
                    ":(literal)" + path).stdout.decode("utf-8", "replace")
        in_hunk = False
        for line in diff.splitlines():
            if line.startswith("@@"):
                in_hunk = True
            elif in_hunk and line.startswith("+") and MARK not in line:
                found += [(path, kind, val) for kind, val in scan_line(line[1:])]
    return found


def scan(repo, base, sha):
    """Added doc lines of every commit in BASE..SHA: data added in one commit and removed in the next was still
    pushed. Returns None for an invalid base (the caller fails)."""
    if not valid_base(repo, base, sha):
        return None
    found = []
    for commit in _git(repo, "rev-list", "--reverse", f"{base}..{sha}").stdout.decode().split():
        parents = _git(repo, "rev-list", "--parents", "-n", "1", commit).stdout.decode().split()[1:]
        for parent in parents or [EMPTY_TREE]:
            found += _commit_scan(repo, commit, parent)
    return sorted(set(found))


def main(argv):
    cmd = "select"
    if argv and argv[0] in ("select", "scan"):
        cmd, argv = argv[0], argv[1:]
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    base, sha = argv
    repo = _git(".", "rev-parse", "--show-toplevel").stdout.decode().strip() or "."
    if cmd == "scan":
        hits = scan(repo, base, sha)
        if hits is None:
            print("scan: invalid base, cannot scan the range", file=sys.stderr)
            return 1
        for path, kind, val in hits:
            print(f"private data ({kind}) in added line of {path}: {val}", file=sys.stderr)
        return 1 if hits else 0
    json.dump(select(repo, base, sha), sys.stdout, indent=1, sort_keys=True)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
