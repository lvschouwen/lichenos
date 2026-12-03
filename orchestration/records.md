# Orchestration records (format v1)

Durable state outside any session. It survives /clear, a killed agent and a lost session. Main mirrors
finished records to the GitHub issue (`orchestration/tools/publish-review.sh`); the state dir holds the live copy.
This file is the source of truth for the format; the README in the state dir points here.

State dir: `$LICHEN_ORCH_DIR`, default `~/.local/state/lichen-orch`, with `lanes/`, `reviews/` and `jobs/`.
Records are plain `key: value` text. All writes go through `orchestration/tools/` (tmp + rename under a lock):
never edit a record by hand while an agent runs.

## lanes/<issue>.md
One per issue, rewritten by the implementer at every checkpoint (`lane.py set <issue> key=value...`, which stamps `updated`).

    issue: 664
    owner: impl-664 (opus)
    slot: /path/to/.claude/worktrees/wt-7
    branch: fix/664-reap-all-views
    base: a91b5a25
    checkpoint: <sha of the latest commit, wip or final>
    status: implementing | wip-checkpoint | ready-for-review | review-fixes | ready-to-merge | merged | blocked
    tests: <last check result + log path, or "not run">
    review: none | <reviews/ file name> <open|done>
    blockers: none | <text>
    next: <the next executable action, one line>
    updated: <ISO time with offset>

Unknown keys are kept. `merged` lanes are not reconciled.

## reviews/<issue>-<reviewer>.md
One per reviewer, appended as each finding is confirmed, never only at the end (`review.py add|coverage|verdict|resolve`).

    issue: 615
    range: origin/v3...cdec124e  (or base..tip shas; the text after the last `..` is the range end)
    reviewer: review-615b (rust-reviewer, opus)
    started: <ISO time>
    ## findings
    - [H1] severity=high status=open file=path:line | <defect> | scenario: <failure> | fix: <correction>
    ## coverage
    - done: <files/areas reviewed>
    - remaining: <files/areas not yet reviewed>
    ## verdict
    pending | ok-to-merge | ok-after: H1,M2 | not-ok: <why>

- Ids: severity letter (C, H, M, L) plus the next number for that letter.
- Status token (no spaces): `open`, `fixed:<sha>`, `verified:<sha>`, `wontfix:<reason-with-dashes>`, `deferred:#N`. The older `fixed <sha>` is read too.
  `review.py resolve` stores `verified` and `fixed` as full SHAs (`review.py normalize` converts old records once). `deferred:#N` is the
  reviewer's decision to move a finding to follow-up issue N; resolve checks that N is open (`gh issue view`). `fixed` is the implementer's
  claim: it closes a finding for the verdict but never makes a commit count as reviewed (#679 M7).
- Other `## ` sections (for example "phase 2") are free text and survive rewrites.
- A review is ok when the verdict is `ok-to-merge`, or `ok-after: ids` and every listed id is fixed, verified, wontfix or deferred.
- `review.py extend <issue> --to <sha>` moves the range end (two-dot or three-dot, kept) once every finding is `verified` or `deferred`.
- Coverage rule of the pre-push gate (#686): a code commit is covered when it lies in the `range:` of any ok record (whatever issue the
  record or the commit names, because the reviewer read every commit in the range), or is named by a `verified:` finding, or has the
  patch-id of such a commit. A pending or not-ok record of the commit's own issue still blocks it. Docs-only commits need nothing.
- A review with verdict `pending` is resumed as a delta: `<range end>..<branch tip>` when the branch moved.

## Commits
`wip(<scope>): ... (#N)` is a recoverable checkpoint: not reviewed, never merge-ready (the gate refuses wip subjects on main and v3).
Squash or reword it before `ready-for-review`. An agent commits a wip checkpoint whenever it has working progress, then runs
`lane.py set <issue> checkpoint=<sha> status=wip-checkpoint next=...`.

## Reviewers without write access
A reviewer that cannot run `review.py` (the global read-only reviewers such as rust-reviewer) sends each finding to
team-lead with SendMessage the moment it is confirmed (severity, file:line, defect, scenario, fix), and the coverage
and verdict at the end. Main records them with `review.py add|coverage|verdict`. `lichen-reviewer` is allowed to call
`review.py` itself and does.

## Recovery
`orchestration/tools/recover.sh` prints a deterministic, read-only report (worktrees, lanes reconciled against git, pending
reviews with their delta range, merge-ready lanes, bench lock and jobs, numbered next actions). It never deletes or resets
anything; a slot with unfinished work is marked PRESERVE.
