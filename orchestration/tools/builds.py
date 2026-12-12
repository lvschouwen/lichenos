"""Live build state for recover.py (#887): running check/build processes, the heavy-build lock holder, and the
active lane records whose slot has no live process. Read-only; unlike the rest of the report it depends on the clock
(ages) and on /proc."""
import fcntl
import os
import time

SCRIPTS = {"check.sh", "build.sh", "prepush.sh"}
ACTIVE = ("implementing", "wip-checkpoint", "review-fixes")


def lock_dir(state_dir):
    return os.environ.get("LICHEN_LOCK_DIR") or state_dir


def _boot_time():
    with open("/proc/stat") as f:
        for line in f:
            if line.startswith("btime "):
                return int(line.split()[1])
    return 0


def _age(pid, btime):
    """Seconds since the process started, -1 when unknown."""
    try:
        with open("/proc/%d/stat" % pid) as f:
            start = int(f.read().rsplit(") ", 1)[1].split()[19])
    except (OSError, ValueError, IndexError):
        return -1
    return int(time.time() - (btime + start / os.sysconf("SC_CLK_TCK")))


def processes():
    """[(pid, cwd, age_s, command)] of the check and build scripts that run now (this process excluded)."""
    found, btime = [], _boot_time()
    for name in os.listdir("/proc"):
        if not name.isdigit() or int(name) == os.getpid():
            continue
        try:
            with open("/proc/%s/cmdline" % name, "rb") as f:
                argv = [a.decode(errors="replace") for a in f.read().split(b"\0") if a]
            cwd = os.readlink("/proc/%s/cwd" % name)
        except OSError:
            continue
        if not argv:
            continue
        base = os.path.basename(argv[0])
        script = os.path.basename(argv[1]) if len(argv) > 1 and base in ("bash", "sh") else ""
        if base == "agent-check" or script in SCRIPTS or script == "agent-check":
            found.append((int(name), cwd, _age(int(name), btime), " ".join(argv)[:120]))
    return sorted(found)


def lock_holder(ldir):
    """(held, info text): held when another process has the lock file locked."""
    path = os.path.join(ldir, "heavy.lock")
    info = ""
    try:
        with open(os.path.join(ldir, "heavy.info")) as f:
            info = " ".join(f.read().split("\n")[:5])
    except OSError:
        pass
    try:
        with open(path, "a") as f:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                return True, info
    except OSError:
        return False, ""
    return False, ""


def has_process_in(path, procs_cwds):
    prefix = path.rstrip("/") + "/"
    return any(c == path or c.startswith(prefix) for c in procs_cwds)


def all_cwds():
    out = []
    for name in os.listdir("/proc"):
        if name.isdigit():
            try:
                out.append(os.readlink("/proc/%s/cwd" % name))
            except OSError:
                pass
    return out


def report(state_dir, out, actions):
    out.append("== BUILDS (live) ==")
    procs = processes()
    if not procs:
        out.append("running check/build processes: none")
    for pid, cwd, age, cmd in procs:
        out.append("pid %d  %s s  %s  %s" % (pid, age, cwd, cmd))
    held, info = lock_holder(lock_dir(state_dir))
    if held:
        out.append("heavy lock: held (%s)" % (info or "no holder record"))
        actions.append((4, "a heavy build holds the host lock: wait, or run only light commands"))
    else:
        out.append("heavy lock: free")


def owner_gone(slot):
    """True when an active lane's slot exists but nothing runs inside it (the owner may be an in-process agent)."""
    return bool(slot) and os.path.isdir(slot) and not has_process_in(slot, all_cwds())
