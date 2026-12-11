# Research pipeline (permanent workflow, owner directive 2026-12-11)

Research runs continuously beside implementation, several waves ahead. It never takes an implementation worktree, a heavy build or the badge. Deferred implementation does not mean deferred research. Research readiness is not implementation priority: a researched item is not promoted into the current wave without a decision on #724.

## Agents
- Short-lived, read-only, `general-purpose` (no worktree, no repo writes, scratch notes in the scratchpad). Haiku for inventories and source exploration, Sonnet for technical and dependency research, Opus only for a concrete risk or a failed attempt. Effort `low`/`medium`.
- Bounded parallel batches (about 5 at a time, besides the persistent teammates). When one finishes, main starts the next topic from the queue.
- Brief (under 2 k chars): the topic, issue numbers, what is already decided or being built (skip it), the 700-word return shape.
- No private data in a public repo's issues: no IPs, hosts, SSIDs, tokens.

## What an agent does
Reads the issues, decisions, source and docs first; skips settled research; prefers maintained, appropriately licensed upstream code over a custom build (licence allowlist: `tools/check_licences.py`; no_std; memory; security). Returns: recommendation, proposed interface, issue-sized slices in dependency order, resource estimate, acceptance criteria, evidence and upstream references, open uncertainties, missing issues, and a separate list of GENUINE OWNER DECISIONS (product, licence, irreversible).

## What main does with it
1. Update the existing issue (comment with the summary and references) and create the missing issues the findings justify. Label `research-ready` (state, not priority).
2. Maintain the rolling queue on the tracking issue: implementation-ready slices in order, so a freed worktree starts at once.
3. Ask the owner only for the genuine decisions, as multiple choice with a recommendation.
4. Sweep the whole backlog (open, deferred, post-Core, future apps), not only the current wave, and look for platform capabilities that several apps share and for architecture that would restrict later functionality.

## Budget (owner 2026-12-11)
Directional effort split: about 70% implementation, 20% integration and validation, at most 10% anticipatory research. Research never takes precedence over available implementation work; no new research batch merely because the last one finished; pause anticipatory research while the implementation-ready queue covers several waves. Scope stays unrestricted (deferred issues, future apps, hardware, architecture, upstream); agents are short-lived with concrete deliverables; settled decisions are not re-investigated.
