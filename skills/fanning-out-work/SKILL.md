---
name: fanning-out-work
description: Fans out parallel worktree slices, checks, or competing attempts into one result. Use when sharding multi-file work, checking packages/PRs/services, or racing options. Not for single edits.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Fanning out work

Splitting work across workers (subagents, parallel sessions, or sequential runs)
makes coverage and parallel delivery cheap—and makes silent dropouts, shared-tree
collisions, and unverified merges easy. These invariants keep read-only sweeps,
races, and multi-writer parallel worktrees trustworthy.

## Core invariants

- **Frame shape and coverage contract first.** Pick the mode—**read-only slices**
  (check packages, PRs, commits, or services), **race** (competing attempts with
  a pre-declared selection rule), or **multi-writer parallel worktrees**
  (concurrent implementation)—and list every slice explicitly. Every listed slice
  must be accounted for at the end; gaps and `BLOCKED` are never passes.
- **Isolate all mutable state strictly.**
  - Read-only workers may share a checkout (and read-only check workers do **not**
    fix—fixes happen in a separate step).
  - For **multi-writer parallel worktrees**: freeze shared interfaces/contracts
    *before* fanning out; assign strictly **1 git worktree/branch per writer**
    with **disjoint `.riff/task-contract.toml` `allowed_globs`** (no two writers
    may edit the same file or state blob; instructions are not concurrency
    control). Read `references/isolation-and-aggregation.md` for pairwise conflict
    checks, worktree cleanup, and host resource caps.
- **Brief every worker to stand alone.** Fresh workers do not inherit parent
  habits or context. Every brief must state: exact slice/paths/SHAs, forbidden
  files, **required verification commands** (`riff verify run` / `riff contract check`
  or exact tests) and **applicable skill invariants**, the whole acceptance bar
  (no unrequested extra gates or scope expansion), and the return triad:
  `PASS`, `ISSUES` (every provable problem), or `BLOCKED` (reason + needed
  unblock), each with evidence.
- **Enforce the verifier-fix anti-silent-park handshake.** When an independent
  verifier reports `ISSUES` to a writer, the writer must explicitly acknowledge,
  fix, commit, and hand back for re-verification until clean (`PASS`) or
  explicitly escalated (`BLOCKED`)—never silently park with open findings.
- **Merge via Brownian-ratchet sequential rebase + post-merge verify.** Check
  pairwise conflicts (`git merge-tree --write-tree`) before landing. Integrate
  passing branches sequentially onto the target base, rebasing each subsequent
  branch onto the updated head and running full verification
  (`riff verify run --tier full` and `riff contract check`, or full test suite)
  *after* integration so combined regressions cannot slip through.
- **Respect host heavy-build/RAM caps and chunk large audits.** Cap simultaneous
  heavy compiles, test suites, or browser fleets via `.riff/verify.toml`
  `heavy = true` / `min_free_mem_gb` (`$RIFF_HOME/state/heavy-job.lock`) or
  explicit concurrency caps so parallel workers do not OOM the host. Split large
  audits into **chunked resumable slices** with persisted outputs so transport
  drops or context limits never lose completed work.
- **Cross-repo cutovers and crash/secret handoffs.** Read
  `references/cross-repo-and-handoffs.md` when coordinating upstream→downstream
  repo cutovers (`sdk -> kits -> app`), persisting crash/compaction checkpoint
  ledgers, or delegating secret-free `.env` path handoffs.

## Consolidation & report

Start independent workers in parallel when supported (else sequentially); one
level deep unless planned. Retry a dropped or evidence-missing slice once; a
second miss goes under `Gaps:`. Consolidate into one concise summary (never dump
raw worker logs):

```text
Scope: <what was checked or built, against which base/SHA, how>
| slice | verdict | evidence (one line) |
Issues: <slice, problem, where>
Gaps: <missing or BLOCKED slices and what they need>
Race rule: <rule, ranking, winner> (races only)
```

## Gotchas

- Exit codes beat printed text: a script printing "OK" with exit 1 failed.
- Never fold `BLOCKED` (missing tool, credentials, timeout) into `PASS` or
  `ISSUES`; keep it under `Gaps:`.
- Two slices that pass individually on base can conflict or break semantically
  when merged—always verify the combined tree and remove temporary worktrees.

## References

- `references/isolation-and-aggregation.md` — read for worktree isolation,
  pairwise `git merge-tree` conflict checks, Brownian-ratchet sequential rebase,
  host heavy-build/RAM caps, and timeout/dropout handling; skip for simple
  read-only folder sweeps.
- `references/cross-repo-and-handoffs.md` — read for multi-repo dependency
  cutovers (`sdk -> kits -> app`), crash/compaction checkpoint ledgers, and
  secret-free `.env` path handoffs; skip for single-repo checks.
- `references/sources.md` — the guidance this skill follows.
- `assets/agents-snippet.md` — always-on fan-out snippet for project agent
  instruction files.
