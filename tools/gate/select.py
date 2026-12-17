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

ORDER = ("docs", "rust")
ALL = list(ORDER)

# First match wins. Infra before everything so a gate script or hook change always runs every gate; the code trees
# before the *.md rule so a README under a crate still builds (fail closed). A path that matches nothing runs every
# gate. #776: the v3/ prefix and the deleted legacy trees (firmware/, host_tests/, ...) still route to the rust gate,
# so a push from a base that predates the lift is judged by the full gate; nothing is dropped because a directory is
# absent.
INFRA = ("tools/*", ".claude/hooks/*", ".claude/settings*.json", ".claude/agent-wt.conf",
         "orchestration/tools/*", ".gitignore", ".gitmodules", "check.sh", "build.sh")
RUST = ("v3/*", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rustfmt.toml", "LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.txt",
        "abi/*", "apps/*", "bench/*", "boot/*", "c6/*", "fs/*", "gfx/*", "kcore/*", "kernel/*", "link/*", "orch/*", "perf/*",
        "perflab/*", "platform/*", "probe-*", "sdk/*", "ui/*", "coreapps/*")
LEGACY = ("firmware/*", "host_tests/*", "sdapps/*", "shared/*", "third_party/*", "meshcore/*", "esp_hosted/*",
          "meshcore", "esp_hosted", "sdkconfig.defaults", "dependencies.lock", ".clang-format")
# Agent definitions and skills are executable policy (tools:, hooks:, allowed-tools in the frontmatter): the docs
# gate scans them, but the review gate treats them as code (#679).
# CLAUDE.md at any level, the rules, commands and docs the agents load are instructions too (#691): reviewed, not docs.
POLICY = (".claude/agents/*", ".claude/skills/*", "CLAUDE.md", "*/CLAUDE.md", ".claude/rules/*", ".claude/commands/*",
          ".claude/docs/*")
DOCS = ("docs/*", ".claude/rules/*", ".claude/docs/*",
        "orchestration/*.md", "orchestration/*/*.md", "*.md")


CLAUDE_DOC_DIRS = (".claude/agents/", ".claude/rules/", ".claude/docs/", ".claude/skills/")


def _match(path, pats):
    # fnmatch's * crosses slashes, which is what the directory globs above want
    return any(fnmatch.fnmatchcase(path, p) for p in pats)


def classify(path):
    """Return (gates, reason) for one repo-relative path. infra and unknown list every gate."""
    if path == ".gitattributes" or path.endswith("/.gitattributes"):
        return ALL, "infra"  # can mark files binary or give them a diff driver, which would hide lines from the scan
    if path.startswith(CLAUDE_DOC_DIRS) and not path.endswith(".md"):
        return ALL, "infra"  # scripts and assets there run code or steer agents; only the markdown is docs
    for name, pats, gates in (("infra", INFRA, ALL), ("rust", RUST, ["rust"]), ("legacy", LEGACY, ["rust"]),
                              ("policy", POLICY, ["docs"]), ("docs", DOCS, ["docs"])):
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


def select(repo, base, sha):
    if not valid_base(repo, base, sha):
        return {"gates": ALL, "paths": {}, "base": None, "reason": "no valid base, every gate"}
    gates, reasons = set(), {}
    for p in touched_paths(repo, base, sha):
        g, why = classify(p)
        if why != "docs" and (p.endswith(".md") or _match(p, DOCS)):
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

    The file list comes from --name-status -z and each file is diffed on its own, so an added line that looks like a
    diff header ("++ x" shows as "+++ x") cannot switch the path; every line after the first hunk header counts.
    A rename between docs-class paths whose blob is the same object (identical oids, not just a "100 %" score, which
    git also gives a file with a changed byte) adds no line and is skipped (#776: the lift moves every doc; the lines
    were scanned in the commit that added them, and each commit is scanned on its own; a rename from a non-docs
    path into a docs path is still scanned). A changed rename is diffed with both paths, so only its
    really added lines count."""
    g = ["-c", "core.quotePath=false"]
    names = _git(repo, *g, "diff", "-M", "--raw", "--no-abbrev", "-z", parent, commit).stdout.split(b"\0")
    found = []
    i = 0
    while i < len(names) and names[i]:
        meta = names[i].decode().lstrip(":").split()  # old mode, new mode, old oid, new oid, status
        status = meta[4]
        n = 2 if status[0] in "RC" else 1
        paths = [p.decode("utf-8", "surrogateescape") for p in names[i + 1:i + 1 + n]]
        i += 1 + n
        path = paths[-1]
        if not _docs_class(path) or (status[0] == "R" and meta[2] == meta[3] and _docs_class(paths[0])):
            continue
        if not _docs_class(paths[0]):
            paths = [path]  # the source is outside the docs class: without it in the pathspec the file reads as added
        diff = _git(repo, *g, "diff", "-U0", "--no-color", "-M", "--text", "--no-textconv", "--no-ext-diff",
                    parent, commit, "--", *[":(literal)" + p for p in paths]).stdout.decode("utf-8", "replace")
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
