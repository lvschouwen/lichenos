#!/usr/bin/env python3
"""Run independent gate steps side by side (#865). Reads the steps from stdin, one a line, tab separated:

    label <TAB> labels it waits for, comma separated, or - <TAB> shell command

    par.py [-j N] < steps        N: how many at once (default $CARGO_BUILD_JOBS, else the number of CPUs)

A step starts when all it waits for are green and a place is free, in the order of the input. Its output is held back
and printed whole when it ends, so a log still reads step by step. The first failure ends every running step (its whole
process group), prints what failed last, and the exit status is 1. Every step gets a TMPDIR of its own inside ours and
must leave it empty (#820).
"""
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def parse(text):
    steps = []
    for n, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        f = line.split("\t")
        if len(f) != 3 or not all(x.strip() for x in f):
            raise ValueError("line %d: want label<TAB>after<TAB>command" % n)
        label, after, cmd = (x.strip() for x in f)
        deps = [] if after == "-" else after.split(",")
        known = [s[0] for s in steps]
        if label in known:
            raise ValueError("line %d: %s is there twice" % (n, label))
        # only backwards: that also rules a cycle out
        for d in deps:
            if d not in known:
                raise ValueError("line %d: %s waits for %s, which is not above it" % (n, label, d))
        steps.append((label, deps, cmd))
    if not steps:
        raise ValueError("no steps")
    return steps


class Step:
    def __init__(self, label, cmd, base):
        self.label, self.start = label, time.monotonic()
        self.tmp = tempfile.mkdtemp(prefix="step.", dir=base)
        self.out = tempfile.TemporaryFile(dir=base)
        self.proc = subprocess.Popen(["bash", "-euo", "pipefail", "-c", cmd], stdin=subprocess.DEVNULL, stdout=self.out,
                                     stderr=subprocess.STDOUT, start_new_session=True, env={**os.environ, "TMPDIR": self.tmp})

    def kill_group(self):
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def finish(self, rc):
        """-> (ok, text)"""
        self.kill_group()  # what a step left in the background must not write into the next one's files
        left = os.listdir(self.tmp)
        self.out.seek(0)
        text = self.out.read().decode(errors="replace").rstrip("\n")
        if rc == 0 and left:
            rc, text = 1, text + "\ntest temp files leaked into TMPDIR (#820): " + " ".join(sorted(left))
        word = "" if rc == 0 else ", FAILED (exit %d)" % rc
        head = "\n== %s (%.1f s%s)" % (self.label, time.monotonic() - self.start, word)
        self.clean()
        return rc == 0, head + ("\n" + text if text else "")

    def kill(self):
        self.kill_group()
        self.proc.wait()
        self.clean()

    def clean(self):
        self.out.close()
        for root, dirs, _ in os.walk(self.tmp):
            for d in dirs:
                os.chmod(os.path.join(root, d), 0o700)
        shutil.rmtree(self.tmp, ignore_errors=True)


def run(steps, places, out=sys.stdout):
    waiting, running, green = list(steps), [], set()
    base = tempfile.mkdtemp(prefix="par.")
    try:
        while waiting or running:
            for s in [s for s in waiting if set(s[1]) <= green]:
                if len(running) >= places:
                    break
                waiting.remove(s)
                running.append(Step(s[0], s[2], base))
            done = [r for r in running if r.proc.poll() is not None]
            for r in done:
                running.remove(r)
                ok, text = r.finish(r.proc.returncode)
                if not ok:
                    names = ", ".join(x.label for x in running)
                    print("\n== stopped because of the failure below: %s" % names if names else "", file=out)
                    print(text, file=out, flush=True)
                    return 1
                print(text, file=out, flush=True)
                green.add(r.label)
            if not done:
                time.sleep(0.05)
        return 0
    finally:
        for r in running:
            r.kill()
        shutil.rmtree(base, ignore_errors=True)


def main(argv):
    places = os.environ.get("CARGO_BUILD_JOBS") or str(os.cpu_count() or 2)
    if len(argv) == 2 and argv[0] == "-j":
        places = argv[1]
    elif argv:
        print(__doc__, file=sys.stderr)
        return 2
    if not places.isdigit() or int(places) < 1:
        print("par.py: the number of steps at once must be above 0, not %r" % places, file=sys.stderr)
        return 2
    for sig in (signal.SIGTERM, signal.SIGHUP):  # through the finally above: no step outlives the gate's lock
        signal.signal(sig, lambda n, _: sys.exit(128 + n))
    try:
        steps = parse(sys.stdin.read())
    except ValueError as e:
        print("par.py: %s" % e, file=sys.stderr)
        return 2
    return run(steps, int(places))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
