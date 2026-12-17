# lichen-orch: the host-side coordinator

`lichen-orch` runs builds, gates, worktrees, integration and bench ownership for the agents that develop Lichen.
Judgement (architecture, reviews, what to build next) stays with Claude; everything deterministic is here. Host only:
nothing of it reaches an image.

## Shape

One binary, `orch/` (its own workspace). `lichen-orch daemon` is a systemd user service with a Unix socket; every
other word is a short-lived client that prints text or, with `--json`, one JSON document.

    agent ── lichen-orch run ──┐                    ┌─ systemd unit lichen-job-41 (cgroup: the whole process tree)
    build.sh, check.sh ────────┼─ socket ─ daemon ──┼─ systemd unit lichen-job-42
    lichen-orch status ────────┘     │              └─ systemd unit lichen-sccache
                                     └─ journal (state), jobs/<id>/ (spec, log, result)

## Decisions

1. **A job is a systemd transient unit, not a child process.** The unit's cgroup is the process tree, so "has it
   really stopped" is a kernel fact, not a pid guess, and a kill reaches every descendant. Jobs survive the client, the
   daemon and its restart. A small shim (`lichen-orch exec <id>`) is the unit's main process: it runs the command and
   writes `result.json` before it exits, so the exact exit status is known even when the daemon was down.
2. **State is an append-only journal of whole records** (one JSON line per upsert, fsynced, last one wins, compacted at
   start). One writer, the daemon. Git facts (branch, dirty, ahead) are never stored: they are read when asked.
3. **Admission is by budget, not by a lock.** Every job has a class with a reservation (memory, CPUs, temp, disk).
   A job starts when the sum of reservations fits the budget and the host itself has room (MemAvailable, memory
   pressure, free disk). Reservations are learned: the peak the unit measured, with headroom, replaces the default.
4. **Exclusion is per output.** Jobs that write the same target directory never run together; other trees do not care.
5. **CPU is shared by weight and bounded by `-j`.** A job gets its reservation as `CARGO_BUILD_JOBS`, and its unit a
   `CPUWeight` by priority in systemd's background slice, so interactive work and the host's services come first.
6. **Work is named by its content.** The key of a job is the git tree hash of the worktree as it is now (uncommitted and
   untracked files included), the command, the relevant environment and the toolchain. An equal key joins the running
   job; a green check with an equal key is answered from the journal. The tree is hashed again at the end: when it
   changed, the result vouches for nothing.
7. **The gate runs on a candidate, not in the lane.** `integrate` queues a commit. The daemon builds the candidate
   (rebased on main) in its own checkout and gates it there, so the lane keeps editing. Review, gate, hardware and release
   acceptance are separate facts; a push needs the first two, and the pre-push hook still decides.
8. **The bench lease wraps the existing claim file.** `~/badge-logs/bench.lock` stays the one authority that
   `lichen-bench` honours; the coordinator is the only one that writes agent claims into it.

## What fails safe

- No daemon: the first client starts it, from the binary main installed. Not installed on a managed host: the entry
  points refuse and name the install command. They never build unmanaged there.
- A host without the coordinator (a fresh clone): the entry points just run; there is nothing to coordinate with.
- Job gone without a result (killed, out of memory, reboot): recorded as `lost`, never as green.
- Dirty or unmerged work: no command deletes it, with or without force.
