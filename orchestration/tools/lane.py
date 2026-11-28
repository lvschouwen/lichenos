#!/usr/bin/env python3
"""lane set <issue> key=value...   |   lane show <issue>   (records: orchestration/records.md)"""
import argparse
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import orchrec as o  # noqa: E402


def cmd_set(a):
    path = o.lane_path(a.issue)
    with o.locked(os.path.dirname(path)):
        _set_locked(a, path)
    print(path)


def _set_locked(a, path):
    rec = o.load_lane(path)
    rec.setdefault("issue", str(a.issue))
    for kv in a.pairs:
        if "=" not in kv:
            o.die("expected key=value, got %r" % kv)
        k, v = kv.split("=", 1)
        if not re.fullmatch(r"[a-z][a-z0-9_-]*", k.strip()):
            o.die("bad key %r" % k)
        rec[k.strip()] = o.clean(v)
    if "status" in rec and rec["status"] not in o.LANE_STATUS:
        o.die("status must be one of: " + " | ".join(o.LANE_STATUS))
    rec["updated"] = o.now_iso()
    o.atomic_write(path, o.render_lane(rec))


def cmd_show(a):
    path = o.lane_path(a.issue)
    if not os.path.exists(path):
        o.die("no lane record for #%s" % a.issue)
    sys.stdout.write(o.read(path))


def main(argv=None):
    p = argparse.ArgumentParser(prog="lane")
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("set")
    s.add_argument("issue")
    s.add_argument("pairs", nargs="+")
    s.set_defaults(fn=cmd_set)
    s = sub.add_parser("show")
    s.add_argument("issue")
    s.set_defaults(fn=cmd_show)
    a = p.parse_args(argv)
    a.fn(a)


if __name__ == "__main__":
    main()
