---
name: fanning-out-work
description: Fans out parallel worktree slices, checks, or competing attempts into one result. Use when sharding multi-file work, checking packages/PRs/services, or racing options. Not for single edits.
license: Apache-2.0
metadata:
  verified-on: "2027-01-01"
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
- **Isolate all mutable state strictly — one writer = one isolated worktree (hard rule).**
  - Read-only workers may share a checkout (and read-only check workers do **not**
    fix—fixes happen in a separate step).
  - Never let two writing agents share the same checkout directory: concurrent
    writes in one tree cause silent working-tree digest drift, `stale_evidence`
    thrashing, and unattributable diffs.
  - For **multi-writer parallel worktrees**: freeze shared interfaces/contracts
    *before* fanning out; assign strictly **1 isolated git worktree/branch per
    writer** with **disjoint `.riff/task-contract.toml` `allowed_globs`** (no
    two writers may edit the same file or state blob; instructions are not
    concurrency control). Read `references/isolation-and-aggregation.md` for
    pairwise conflict checks, worktree cleanup, and host resource caps.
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
- **Mandatory worktree and merged-branch cleanup on landing.** Immediately
  remove temporary worktrees (`git worktree remove <path>` and
  `git worktree prune`) and delete merged local/remote feature branches once
  landed (`git branch -d <branch>`, plus the remote branch when pushed and
  merged) so stale worktrees and orphaned branches never accumulate.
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

## Tier-Matched Delegation & Non-LLM Monitoring

- **Fast-path small localized edits in one session.** Handle changes under ~100
  LOC across 1–2 files directly without multi-worker setup, extra worktrees, or
  briefing and merge coordination overhead.
- **Match worker capability to slice complexity.** Reserve highest-reasoning
  models for architecture, cross-module design, subtle root-cause debugging, and
  security or concurrency review; assign fast, lightweight models to bounded
  read-only exploration, formatting, mechanical renames, and doc sync.
- **Replace periodic LLM stall polling with deterministic checks.** Never spend
  model turns on recurring timers just to check whether workers stalled. Use a
  deterministic timestamp and sequence watchdog (checking active worker state,
  non-`[done]` terminal state, idle threshold, and per-sequence deduplication)
  and wake only the specific member who can unstick a genuine stall.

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
  when merged—always verify the combined tree, remove temporary worktrees, and
  delete merged feature branches.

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
