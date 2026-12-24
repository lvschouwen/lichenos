#!/usr/bin/env python3
"""Summarise a v3 bench log (the UART output of a load-ram run) into a table and a verdict (#611).

    v3_bench_report.py <log> [--require ID ...] [--no-default-require]
    v3_bench_report.py --prod <log>
    v3_bench_report.py --prod-apps <log>

The log is the protocol of v3/kcore/src/check.rs: a banner `lichen-v3 <build id> platform <p> ...`, lines
`CHECK <id> <PASS|FAIL|INFO> <detail>`, `BEGIN <id>` before risky steps, and a last line `END <reason>`. ROM and esptool
noise, CRLF and ANSI escapes are ignored. Exit codes (stable, for wrappers):
  0  END seen with reason ok, no FAIL, banner seen, every required id present and not FAIL
  1  anything else: no END (a hang or crash: the last BEGIN is named), END not ok, a FAIL, a missing required id
  2  the log is unreadable or usage is wrong
Default required ids: boot.hart image.layout c6.strap c6.en l2.cache l2.fit. A banner naming a check half adds that
half's own ids (HALF_REQUIRED): check-a timer.ticks psram.init, check-b proc.run iso.summary hostile.summary (#623),
check-c life.boot life.group life.heap life.heap_kill life.heap_fault life.heap_cap life.shm life.heap_sd life.stop
(#777, #750, #792, #755) and sound.end sound.rate sound.pads sound.late sound.cycles (#874).

--prod judges a run of the prod kernel (#711: the flash holds the OS and core apps only, none exist yet): no END, it
runs until the host resets it; its bring-up prints CHECK rows (l2, c6, disp) and none of them may FAIL. Clean (exit 0)
when the banner says `prod`, `kernel ready` names PROD_APPS (0) apps, no CHECK row fails and no stop, fault, panic or
refusal line appears. Idle core 1 is the verdict, not a gap.

--prod-apps judges a run of a prod kernel that carries the test apps (health-bench, gfx-bench; #659, `--follow`): no
CHECK rows and no END, it runs until the host
resets it. Clean (exit 0) when the banner says `prod`, `kernel ready` names at least PROD_MIN_APPS apps (#659 W2 A:
eight resident workers and the rogue, all from PSRAM), the rogue ends with `exit 0` and is reaped after that, at least
PROD_MIN_RESIDENT distinct workers each print at least PROD_MIN_AFTER lines after the rogue's end and none ends, and
no stop, fault, panic or refusal line appears.
"""
import re
import sys
from dataclasses import dataclass, field

DEFAULT_REQUIRED = ["boot.hart", "image.layout", "c6.strap", "c6.en", "l2.cache", "l2.fit"]
# The check image's halves (#659 phase 2) share their preamble rows: a half named in the banner must also show some of
# its own, or a half that skipped them all would pass on the preamble alone (review-659-2a L1).
HALF = re.compile(r"lichen-v3 \S+ platform \S+ abi \S+ (check-a|check-b|check-c)\b")
HALF_REQUIRED = {"check-a": ["timer.ticks", "psram.init"], "check-b": ["proc.run", "iso.summary", "hostile.summary"],
                 "check-c": ["life.boot", "life.group", "life.heap", "life.heap_kill", "life.heap_fault", "life.heap_cap",
                             "life.shm", "life.heap_sd", "life.stop", "sound.end", "sound.rate", "sound.pads", "sound.late",
                             "sound.cycles"]}
# the record prefix of #779, `[<s>.<us>] <cpu> `, anchored at the line start and stripped once (boot_core::logstamp)
STAMP = re.compile(r"^\[ *\d+\.\d{6}\] (?:p4\.[01]|c6) +")
ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
BANNER = re.compile(r"lichen-v3 (\S+) platform (\S+)")
CHECK = re.compile(r"^CHECK (\S+) (PASS|FAIL|INFO)(?: (.*))?$")
BEGIN = re.compile(r"^BEGIN (\S+)")
END = re.compile(r"^END(?: (.*))?$")
PROD_BANNER = re.compile(r"lichen-v3 (\S+) platform (\S+) abi \S+ prod$")
READY = re.compile(r"^kernel ready: (\d+) apps")
APP_END = re.compile(r"^kernel: app (\S+) ended: (.*) at tick (\d+)$")
APP_LINE = re.compile(r"^\[c1 (\S+)\] ")
REAPED = re.compile(r"^kernel: app (\S+) reaped(?:, PSRAM in use (\d+) KB in (\d+) blocks)?")
LOADED = re.compile(r"^kernel: (\d+) apps in PSRAM, (\d+) KB in (\d+) blocks$")
FATAL = re.compile(r"KERNEL (STOP|FAULT|PANIC)|NESTED FAULT|^core1: exit|^kernel: core 1 stopped|^kernel: app .* refused")
HEALTHY = re.compile(r"^kernel: healthy for (\d+) s")
DEGRADED_BOOT = re.compile(r"^apps: none \(")
PROD_MIN_AFTER = 2
PROD_MIN_APPS = 9
PROD_APPS = 0  # core apps in the flash image (#711): none until home, settings, status and the updater exist
PROD_MIN_RESIDENT = 8
WORKER = re.compile(r"^worker\d*$")


@dataclass
class Report:
    build_id: str = ""
    platform: str = ""
    half: str = ""  # check-a or check-b from the banner; empty for a full check image
    checks: list = field(default_factory=list)  # (id, verdict, detail)
    last_begin: str = ""
    began_unfinished: bool = False
    end: "str | None" = None


def parse(text: str) -> Report:
    r = Report()
    for raw in text.replace("\r", "\n").split("\n"):
        line = STAMP.sub("", ANSI.sub("", raw).strip(), count=1)
        if m := BANNER.search(line):
            r.build_id, r.platform = m.group(1), m.group(2)
            h = HALF.search(line)
            r.half = h.group(1) if h else ""
        elif m := CHECK.match(line):
            r.checks.append((m.group(1), m.group(2), m.group(3) or ""))
        elif m := BEGIN.match(line):
            r.last_begin = m.group(1)
        elif m := END.match(line):
            if r.end is None:  # the first END is the run's; later text is the host resetting into v2
                r.end = (m.group(1) or "").strip()
    return r


def verdict(r: Report, required: list) -> list:
    """Problems, empty when the run is clean."""
    problems = []
    if not r.build_id:
        problems.append("no banner")
    if r.end is None:
        hint = f" (last BEGIN: {r.last_begin})" if r.last_begin else ""
        problems.append(f"no END: the run hung or crashed{hint}")
    elif r.end != "ok":
        problems.append(f"END {r.end}")
    seen = {}
    for cid, v, _ in r.checks:
        seen[cid] = "FAIL" if seen.get(cid) == "FAIL" or v == "FAIL" else v
    for cid, v, detail in r.checks:
        if v == "FAIL":
            problems.append(f"FAIL {cid}: {detail}")
    for cid in required + [c for c in HALF_REQUIRED.get(r.half, []) if c not in required]:
        if cid not in seen:
            problems.append(f"missing {cid}")
    return problems


@dataclass
class ProdReport:
    build_id: str = ""
    ready: "int | None" = None
    ends: list = field(default_factory=list)  # (app, how, line number)
    lines: list = field(default_factory=list)  # (app, line number)
    reaped: list = field(default_factory=list)  # (app, line number)
    reap_mem: list = field(default_factory=list)  # (app, KB, blocks) the reap line reports in use after it, or None
    loaded: "tuple | None" = None  # (apps, KB, blocks) at boot
    fatal: list = field(default_factory=list)
    degraded: list = field(default_factory=list)  # `apps: none (<reason>)` lines: the degraded-boot gate fired (#682)
    healthy: list = field(default_factory=list)  # `kernel: healthy for N s ...` lines
    failed: list = field(default_factory=list)  # `CHECK <id> FAIL ...` rows of the bring-up


def parse_prod(text: str) -> ProdReport:
    r = ProdReport()
    for n, raw in enumerate(text.replace("\r", "\n").split("\n")):
        line = STAMP.sub("", ANSI.sub("", raw).strip(), count=1)
        if m := PROD_BANNER.search(line):
            r.build_id = m.group(1)
        elif m := READY.match(line):
            r.ready = int(m.group(1))
        elif m := APP_END.match(line):
            r.ends.append((m.group(1), m.group(2), n))
        elif m := APP_LINE.match(line):
            r.lines.append((m.group(1), n))
        elif m := REAPED.match(line):
            r.reaped.append((m.group(1), n))
            mem = (int(m.group(2)), int(m.group(3))) if m.group(2) else None
            r.reap_mem.append((m.group(1), mem))
        elif m := LOADED.match(line):
            r.loaded = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
        if DEGRADED_BOOT.match(line):
            r.degraded.append(line)
        if HEALTHY.match(line):
            r.healthy.append(line)
        if FATAL.search(line):
            r.fatal.append(line)
        if (m := CHECK.match(line)) and m.group(2) == "FAIL":
            r.failed.append(line)
    return r


def verdict_prod_idle(r: ProdReport) -> list:
    """Problems of a prod run (#711), empty when it is clean: the banner, `kernel ready` with PROD_APPS apps, no
    failed CHECK row, no stop line, and no app output or app end (nothing is embedded that could print one)."""
    problems = []
    if not r.build_id:
        problems.append("no prod banner")
    if r.ready is None:
        problems.append("no 'kernel ready'")
    elif r.ready != PROD_APPS:
        problems.append(f"kernel ready with {r.ready} apps (want {PROD_APPS})")
    problems.extend(f"check failed: {f}" for f in r.failed)
    problems.extend(f"stop line: {f}" for f in r.fatal)
    # A degraded boot also prints zero apps: only a boot that reached its health window undegraded is a prod boot.
    problems.extend(f"degraded boot: {d}" for d in r.degraded)
    if not r.healthy:
        problems.append("no 'kernel: healthy for N s' line (log cut short before the health window)")
    problems.extend(f"degraded confirm: {h}" for h in r.healthy if "(degraded" in h)
    problems.extend(f"app {app} ended: {how}" for app, how, _ in r.ends)
    apps = sorted({a for a, _ in r.lines})
    if apps:
        problems.append(f"app output from {', '.join(apps)} (prod embeds no test app)")
    return problems


def verdict_prod(r: ProdReport) -> list:
    """Problems of a run of a prod kernel with the test apps, empty when it is clean: the workers run for good, the
    rogue pings, exits 0, is reaped."""
    problems = []
    if not r.build_id:
        problems.append("no prod banner")
    if r.ready is None:
        problems.append("no 'kernel ready'")
    elif r.ready < PROD_MIN_APPS:
        problems.append(f"kernel ready with {r.ready} apps (want {PROD_MIN_APPS})")
    problems.extend(f"stop line: {f}" for f in r.fatal)
    rogue = [e for e in r.ends if e[0] == "rogue"]
    if not rogue:
        problems.append("rogue never ended")
    elif rogue[0][1] != "exit 0":
        problems.append(f"rogue ended: {rogue[0][1]}")
    problems.extend(f"{app} ended: {how}" for app, how, _ in r.ends if WORKER.match(app))
    after = rogue[0][2] if rogue else -1
    if rogue and not any(app == "rogue" and n > after for app, n in r.reaped):
        problems.append("rogue never reaped")
    elif rogue:
        # review-659-2c-hook L1: the reap gives back one app's share (every app has the same quota and blocks).
        mem = next((mm for app, mm in r.reap_mem if app == "rogue"), None)
        if r.loaded is None or mem is None:
            problems.append("rogue reap without PSRAM figures")
        else:
            apps, kb, blocks = r.loaded
            want = (kb - kb // apps, blocks - blocks // apps) if apps else (0, 0)
            if mem != want:
                problems.append(f"rogue reap left {mem[0]} KB in {mem[1]} blocks (want {want[0]} KB in {want[1]})")
    workers = sorted({a for a, _ in r.lines if WORKER.match(a)})
    alive = [w for w in workers if sum(1 for a, n in r.lines if a == w and n > after) >= PROD_MIN_AFTER]
    if len(alive) < PROD_MIN_RESIDENT:
        problems.append(
            f"{len(alive)} workers printed {PROD_MIN_AFTER} lines after the rogue's end (want {PROD_MIN_RESIDENT})"
        )
    return problems


# The diagnostic console's reply grammar (#660, v3/kcore/src/console.rs; lichen-bench --send (#674) mirrors it).
# A command's reply is: one or more record lines `tag key=value ...` (fields separated by one space, the keys exactly
# the ones below in this order), then exactly one terminator, `ok` or `err reason=<token>`. An error reply has no
# record lines. SCHEMA maps a command to its record tags in order of first appearance; the first tag is the head line
# and comes once, the rest repeat (`pool`, `memproc`, `proc`, `fault`).
SCHEMA = {
    "ver": {"ver": ["kernel", "stage", "build"]},
    "boot": {"boot": ["slot", "reset", "count", "apps", "degraded"]},
    "up": {"up": ["ms"]},
    "clk": {"clk": ["cpu_hz", "psram_hz"], "heat": ["sensor", "mc", "peak_mc", "rise_mc"]},
    "ipc": {
        "ipc": ["sent", "recv", "dropped", "syscalls"],
        "idle": ["core", "kcycles", "tick", "bell", "other", "held", "masked"],
    },
    "wdt": {"wdt": ["enabled", "timeout_ms", "feeds", "since_feed_ms"]},
    "help": {"help": ["cmds"]},
    "mem": {
        "mem": ["pools", "procs"],
        "ecc": ["errors", "addr", "bit"],
        "pool": ["name", "total", "used", "peak"],
        "memproc": ["pid", "name", "used"],
    },
    "ps": {"ps": ["count"], "proc": ["pid", "name", "state", "cycles"]},
    "faults": {"faults": ["count"], "fault": ["idx", "pid", "cause", "pc", "tval", "cycle"]},
    "run": {"run": ["app", "state"]},
    "kill": {"kill": ["pid", "state"]},
}
KV = re.compile(r"^(\w+)=(\S*)$")


def _record(line: str, schema: dict):
    """(tag, {key: value}) when `line` is a record of `schema` with exactly its keys in order, else None."""
    words = line.split(" ")
    keys = schema.get(words[0])
    if keys is None or len(words) != len(keys) + 1:
        return None
    fields = {}
    for w, k in zip(words[1:], keys):
        m = KV.match(w)
        if not m or m.group(1) != k:
            return None
        fields[k] = m.group(2)
    return words[0], fields


def parse_console(text: str, sent: list) -> list:
    """Replies to the commands `sent` (command words, in the order they were typed). Returns one (cmd, records,
    status) per command: records is a list of (tag, {key: value}), status is "ok", "err:<reason>" or "missing" (no
    terminator seen). Only lines that match the current command's schema count; log lines, app output and echoes
    between them are ignored. The head record must come first and once; `ok` before it is not accepted."""
    out, i, cur = [], 0, []
    for raw in text.replace("\r", "\n").split("\n"):
        if i >= len(sent):
            break
        line = ANSI.sub("", raw).strip()
        schema = SCHEMA.get(sent[i], {})
        head = next(iter(schema), None)
        rec = _record(line, schema)
        status = None
        if rec and (cur or rec[0] == head) and not (rec[0] == head and cur):
            cur.append(rec)
        elif line == "ok" and cur:
            status = "ok"
        elif not cur and re.fullmatch(r"err reason=\w+", line):
            status = "err:" + line[11:]
        if status:
            out.append((sent[i], cur, status))
            i, cur = i + 1, []
    out.extend((c, [], "missing") for c in sent[len(out):])
    return out


def render_prod(r: ProdReport, problems: list) -> str:
    out = [f"build {r.build_id or '?'}  prod  apps {r.ready if r.ready is not None else '?'}"]
    out.extend(f"  end {app}: {how}" for app, how, _ in r.ends)
    out.extend(f"  reaped {app}" for app, _ in r.reaped)
    for app in sorted({a for a, _ in r.lines}):
        out.append(f"  lines {app}: {sum(1 for a, _ in r.lines if a == app)}")
    out.append("RESULT: " + ("PASS" if not problems else "FAIL"))
    out.extend(f"  - {p}" for p in problems)
    return "\n".join(out)


def render(r: Report, problems: list) -> str:
    out = [f"build {r.build_id or '?'}  platform {r.platform or '?'}  END {r.end if r.end is not None else '(none)'}"]
    width = max([len(c[0]) for c in r.checks] + [2])
    for cid, v, detail in r.checks:
        out.append(f"  {cid:<{width}}  {v}  {detail}")
    out.append("RESULT: " + ("PASS" if not problems else "FAIL"))
    out.extend(f"  - {p}" for p in problems)
    return "\n".join(out)


def main(argv: list) -> int:
    args = argv[1:]
    required, use_default, path, prod, apps = [], True, None, False, False
    i = 0
    while i < len(args):
        if args[i] == "--require" and i + 1 < len(args):
            required.append(args[i + 1])
            i += 2
        elif args[i] == "--prod":
            prod = True
            i += 1
        elif args[i] == "--prod-apps":
            prod, apps = True, True
            i += 1
        elif args[i] == "--no-default-require":
            use_default = False
            i += 1
        elif path is None and not args[i].startswith("--"):
            path = args[i]
            i += 1
        else:
            print(__doc__, file=sys.stderr)
            return 2
    if path is None:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        text = open(path, encoding="utf-8", errors="replace").read()
    except OSError as e:
        print(f"v3_bench_report: {e}", file=sys.stderr)
        return 2
    if prod:
        pr = parse_prod(text)
        problems = (verdict_prod if apps else verdict_prod_idle)(pr)
        print(render_prod(pr, problems))
        return 1 if problems else 0
    r = parse(text)
    problems = verdict(r, (DEFAULT_REQUIRED if use_default else []) + required)
    print(render(r, problems))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
