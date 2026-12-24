#!/usr/bin/env python3
"""Run independent gate steps side by side (#865). Reads the steps from stdin, one a line, tab separated:

    label <TAB> labels it waits for, comma separated, or - <TAB> shell command

    par.py [-j N] < steps        N: how many at once (default $CARGO_BUILD_JOBS, else the number of CPUs)

With a jobserver in MAKEFLAGS or CARGO_MAKEFLAGS (--jobserver-auth=fifo:PATH, which yard hands every job, #918) the width
is not fixed at the start: a step beyond the first takes one byte from the fifo when it starts and gives that exact byte
back when it ends (also on failure and on kill), so the gate follows the CPUs the host has to spare while it runs. -j then
only caps; $CARGO_BUILD_JOBS is ignored. Without a jobserver nothing changes.

A step starts when all it waits for are green and a place is free, in the order of the input. Its output is held back
and printed whole when it ends, so a log still reads step by step. The first failure ends every running step (its whole
process group), prints what failed last, and the exit status is 1. Every step gets a TMPDIR of its own inside ours and
must leave it empty (#820).
"""
import os
import re
import select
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


class Jobserver:
    """A GNU make fifo jobserver client. The fifo holds one byte per token beyond the implicit one every job owns.

    Deadlock rule: par.py holds the job's implicit token for its first running step and one fifo byte per further
    step, and never blocks while holding anything it does not use. A step's token is the implicit token of the
    cargo or make inside it (the way a recipe's token is its sub-make's), and that cargo takes its extra jobs from
    the same fifo. So every running step can always make progress with the token it holds; the fifo only decides how
    many more run. No oversubscription beyond what jobserver clients already allow."""

    def __init__(self, path):
        self.fd = os.open(path, os.O_RDWR | os.O_NONBLOCK)  # read-write: never blocks on open, never sees EOF

    @staticmethod
    def from_env(env=os.environ):
        for var in ("MAKEFLAGS", "CARGO_MAKEFLAGS"):
            m = re.findall(r"--jobserver-auth=fifo:(\S+)", env.get(var, ""))
            if m:
                try:
                    return Jobserver(m[-1])
                except OSError as e:
                    print("par.py: jobserver %s unusable (%s), using a fixed width" % (m[-1], e), file=sys.stderr)
        return None

    def take(self):
        """-> one byte, or None when no token is free right now"""
        try:
            return os.read(self.fd, 1) or None
        except BlockingIOError:
            return None

    def give(self, b):
        os.write(self.fd, b)

    def close(self):
        os.close(self.fd)


class Step:
    def __init__(self, label, cmd, base):
        self.label, self.start = label, time.monotonic()
        self.token = None  # the fifo byte this step holds; None for the implicit token or without a jobserver
        self.pidfd = None
        self.tmp = tempfile.mkdtemp(prefix="step.", dir=base)
        self.out = tempfile.TemporaryFile(dir=base)
        self.proc = subprocess.Popen(["bash", "-euo", "pipefail", "-c", cmd], stdin=subprocess.DEVNULL, stdout=self.out,
                                     stderr=subprocess.STDOUT, start_new_session=True, env={**os.environ, "TMPDIR": self.tmp})
        try:
            self.pidfd = os.pidfd_open(self.proc.pid)
        except (AttributeError, OSError):
            pass  # the wait then wakes on a timer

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
        if self.pidfd is not None:
            os.close(self.pidfd)
            self.pidfd = None
        self.out.close()
        for root, dirs, _ in os.walk(self.tmp):
            for d in dirs:
                os.chmod(os.path.join(root, d), 0o700)
        shutil.rmtree(self.tmp, ignore_errors=True)


def run(steps, places, out=sys.stdout, jobs=None):
    waiting, running, green = list(steps), [], set()
    implicit_free = True  # the job's own token, free while no running step uses it
    base = tempfile.mkdtemp(prefix="par.")

    def release(r):
        nonlocal implicit_free
        if r.token is not None:
            jobs.give(r.token)
            r.token = None
        elif jobs:
            implicit_free = True

    try:
        while waiting or running:
            blocked = False
            for s in [s for s in waiting if set(s[1]) <= green]:
                if len(running) >= places:
                    break
                token = None
                if jobs and not implicit_free:
                    token = jobs.take()
                    if token is None:
                        blocked = True
                        break
                waiting.remove(s)
                r = Step(s[0], s[2], base)
                r.token = token
                if jobs and token is None:
                    implicit_free = False
                running.append(r)
            done = [r for r in running if r.proc.poll() is not None]
            for r in done:
                running.remove(r)
                release(r)
                ok, text = r.finish(r.proc.returncode)
                if not ok:
                    names = ", ".join(x.label for x in running)
                    print("\n== stopped because of the failure below: %s" % names if names else "", file=out)
                    print(text, file=out, flush=True)
                    return 1
                print(text, file=out, flush=True)
                green.add(r.label)
            if not done:
                # wake on a child exit (pidfd) or, when a step waits for a token, on bytes in the fifo
                fds = [r.pidfd for r in running if r.pidfd is not None]
                timer = 0.05 if len(fds) < len(running) else 1.0
                if blocked:
                    fds.append(jobs.fd)
                select.select(fds, [], [], timer)
                if blocked:
                    time.sleep(0.01)  # another reader may have won the byte: no spin while it is contended
        return 0
    finally:
        for r in running:
            r.kill()
            release(r)
        shutil.rmtree(base, ignore_errors=True)


def start_sccache(env=os.environ):
    """The sccache server keeps the TMPDIR of whoever starts it. Started by a step, it loses that folder when the step
    ends, and every later build of the run fails with "Failed to create temp dir" (#839). So it starts here, before the
    first step, on a folder that stays. When it runs already, or there is no sccache, this does nothing."""
    tmp = os.path.join(env.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache"), "sccache-tmp")
    try:
        os.makedirs(tmp, exist_ok=True)
        subprocess.run(["sccache", "--start-server"], env={**env, "TMPDIR": tmp}, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        pass  # a build without the server says so itself


def main(argv):
    jobs = Jobserver.from_env()
    places = None if jobs else os.environ.get("CARGO_BUILD_JOBS") or str(os.cpu_count() or 2)
    if len(argv) == 2 and argv[0] == "-j":
        places = argv[1]
    elif argv:
        print(__doc__, file=sys.stderr)
        return 2
    if places is not None and (not places.isdigit() or int(places) < 1):
        print("par.py: the number of steps at once must be above 0, not %r" % places, file=sys.stderr)
        return 2
    for sig in (signal.SIGTERM, signal.SIGHUP):  # through the finally above: no step outlives the gate's lock
        signal.signal(sig, lambda n, _: sys.exit(128 + n))
    try:
        steps = parse(sys.stdin.read())
    except ValueError as e:
        print("par.py: %s" % e, file=sys.stderr)
        return 2
    start_sccache()
    return run(steps, int(places) if places else len(steps), jobs=jobs)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
