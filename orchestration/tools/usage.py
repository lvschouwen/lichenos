#!/usr/bin/env python3
"""Token usage per agent and model from the local Claude Code transcripts (no LLM, no log in context).

usage: usage.py [--since YYYY-MM-DD[THH:MM]] [--top N] [--by agent|model]
Reads ~/.claude/projects/<this repo>/**/*.jsonl, counts each assistant message once (by message id), and prints
input, output, cache-write and cache-read tokens plus an Opus-equivalent weight (see WEIGHT) per row.
"""
import argparse
import collections
import datetime
import json
import os
import pathlib
import re

PROJ = pathlib.Path.home() / ".claude/projects/-home-lucas-coding-why2025-badge"
# rough relative price per token class (input, output, cache write, cache read), Opus input = 1
WEIGHT = {"opus": (1, 5, 1.25, 0.1), "sonnet": (0.6, 3, 0.75, 0.06), "haiku": (0.2, 1, 0.25, 0.02)}


def family(model):
    for k in WEIGHT:
        if k in (model or ""):
            return k
    return "other"


def agent_of(path):
    m = re.match(r"agent-a?(.+?)-[0-9a-f]{16}$", path.stem)
    if m:
        return m.group(1)
    return "main:" + path.stem[:8] if "subagents" not in path.parts else path.stem


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--since", default=(datetime.date.today() - datetime.timedelta(days=1)).isoformat())
    ap.add_argument("--top", type=int, default=15)
    ap.add_argument("--by", choices=["agent", "model"], default="agent")
    a = ap.parse_args()
    since = datetime.datetime.fromisoformat(a.since).timestamp()
    rows = collections.defaultdict(lambda: [0, 0, 0, 0, 0.0, set()])
    seen = set()
    for p in PROJ.rglob("*.jsonl"):
        if p.stat().st_mtime < since:
            continue
        with open(p, errors="replace") as fh:
            for line in fh:
                if '"usage"' not in line:
                    continue
                try:
                    d = json.loads(line)
                except ValueError:
                    continue
                msg = d.get("message") or {}
                u = msg.get("usage")
                ts = d.get("timestamp", "")
                if not u or (ts and datetime.datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp() < since):
                    continue
                key = msg.get("id") or id(d)
                if key in seen:
                    continue
                seen.add(key)
                model = msg.get("model", "?")
                fam = family(model)
                vals = (u.get("input_tokens", 0), u.get("output_tokens", 0),
                        u.get("cache_creation_input_tokens", 0), u.get("cache_read_input_tokens", 0))
                r = rows[agent_of(p) if a.by == "agent" else model]
                for i, v in enumerate(vals):
                    r[i] += v
                w = WEIGHT.get(fam, WEIGHT["opus"])
                r[4] += sum(x * y for x, y in zip(vals, w))
                r[5].add(fam)
    tot = [sum(r[i] for r in rows.values()) for i in range(5)]
    print(f"since {a.since}: {len(rows)} {a.by}s  (M tokens; wt = Opus-input-equivalent)")
    print(f"{'name':28} {'models':12} {'in':>7} {'out':>7} {'c-wr':>8} {'c-rd':>9} {'wt':>8} {'wt%':>5}")
    for name, r in sorted(rows.items(), key=lambda kv: -kv[1][4])[: a.top]:
        print(f"{name[:28]:28} {','.join(sorted(r[5]))[:12]:12} {r[0]/1e6:7.2f} {r[1]/1e6:7.2f} {r[2]/1e6:8.2f} "
              f"{r[3]/1e6:9.2f} {r[4]/1e6:8.1f} {100*r[4]/max(tot[4],1):5.1f}")
    print(f"{'TOTAL':28} {'':12} {tot[0]/1e6:7.2f} {tot[1]/1e6:7.2f} {tot[2]/1e6:8.2f} {tot[3]/1e6:9.2f} {tot[4]/1e6:8.1f}")


if __name__ == "__main__":
    os.nice(5)
    main()
