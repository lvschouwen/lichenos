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
One per reviewer, written by main from the reviewer's reports (`review.py add|coverage|verdict|resolve`).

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
  `review.py resolve` stores `verified` as a full SHA that must resolve and descend from the record's range base, and `fixed` as a full SHA when
  it resolves (a short one is kept otherwise; `fixed` never counts as coverage). `review.py normalize` converts old records once; it only
  touches hex tokens, a branch name in a range is reported as unresolved, never frozen. `deferred:#N` is the reviewer's decision to move a
  finding to follow-up issue N: N must be open (`gh issue view`), not the record's own issue and not the #642 epic, and never for a
  critical or high finding; `wontfix` is refused for those too (a wontfix or deferred critical or high is read as open).
- Other `## ` sections (for example "phase 2") are free text and survive rewrites.
- A review is ok when the verdict is `ok-to-merge`, or `ok-after: ids` and every listed id is fixed, verified, wontfix or deferred (a wontfix or deferred critical or high does not count).
- `review.py extend <issue> --to <sha>` moves the range end (two-dot or three-dot, a trailing note is kept) once every finding is `verified`, `deferred` or
  `wontfix` (open and fixed still refuse). The new end must descend from the old one: a rebase that changed code gets a delta review with a fresh `--range`, there is no
  override flag. It also refuses new commits that name an issue other than the record's own and the ones its `also:` line lists.
- `also: #N #M` (header line, written with `review.py also <issue> #N ...`): the other issues whose commits the range holds and
  the reviewer read. Coverage rule of the pre-push gate (#686): a code commit is covered by an ok record when it lies in the record's `range:`
  (or is named by one of its `verified:` findings, or has the patch-id of such a commit) and every issue the commit names is the record's own
  or listed in its `also:`. A pending or not-ok record of the commit's own issue still blocks it. Docs-only commits need nothing.
- A review with verdict `pending` is resumed as a delta: `<range end>..<branch tip>` when the branch moved.

## Commits
`wip(<scope>): ... (#N)` is a recoverable checkpoint: not reviewed, never merge-ready (the gate refuses wip subjects on main and v3).
Squash or reword it before `ready-for-review`. An agent commits a wip checkpoint whenever it has working progress, then runs
`lane.py set <issue> checkpoint=<sha> status=wip-checkpoint next=...`.

## Who writes a review record
Main does (owner 2026-12-22); every reviewer is read-only, `lichen-reviewer` included, and a hook refuses its `review.py`
writes. The reviewer sends each critical or high finding to team-lead with SendMessage the moment it is confirmed
(severity, file:line, defect, scenario, fix), and all findings, the coverage and the verdict at the end. Main records them
with `review.py add|coverage|verdict` under the reviewer's name, without changing the verdict. The yard approval stays
the reviewer's own.

## Recovery
`orchestration/tools/recover.sh` prints a deterministic, read-only report (worktrees, lanes reconciled against git, pending
reviews with their delta range, merge-ready lanes, bench lock and jobs, numbered next actions). It never deletes or resets
anything; a slot with unfinished work is marked PRESERVE.
