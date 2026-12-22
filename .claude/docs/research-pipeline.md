# Research on demand (owner 2026-12-22; replaces the permanent pipeline of 2026-12-11)

Research starts when a concrete feature or blocker needs it, never as a standing workflow or because an earlier batch finished. It never takes an implementation worktree, a heavy build or the badge. A researched item is not promoted into the current wave without a decision on #724.

## Agents
- Short-lived, read-only, `general-purpose` (no worktree, no repo writes, scratch notes in the scratchpad). Haiku for inventories and source exploration, Sonnet for technical and dependency research, Opus only for a concrete risk or a failed attempt. Effort `low`/`medium`.
- One agent per topic that is needed now; several at once only for independent topics.
- Brief (under 2 k chars): the topic, issue numbers, what is already decided or being built (skip it), the 700-word return shape.
- No private data in a public repo's issues: no IPs, hosts, SSIDs, tokens.

## What an agent does
Reads the issues, decisions, source and docs first; skips settled research; prefers maintained, appropriately licensed upstream code over a custom build (licence allowlist: `tools/check_licences.py`; no_std; memory; security). Returns: recommendation, proposed interface, issue-sized slices in dependency order, resource estimate, acceptance criteria, evidence and upstream references, open uncertainties, missing issues, and a separate list of GENUINE OWNER DECISIONS (product, licence, irreversible).

## What main does with it
1. Update the existing issue (comment with the summary and references) and create the missing issues the findings justify. Label `research-ready` (state, not priority).
2. Put the implementation-ready slices, in order, on the issue that asked for the research.
3. Ask the owner only for the genuine decisions, as multiple choice with a recommendation.

## Limits
Implementation goes first. Agents are short-lived with a concrete deliverable, and settled decisions are not investigated again.
