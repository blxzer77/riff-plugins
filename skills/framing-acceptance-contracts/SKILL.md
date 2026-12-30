---
name: framing-acceptance-contracts
description: Frames task acceptance contracts, file boundaries, and anti-weakening rules. Use when scoping multi-file features, refactors, vague tickets, or unattended tasks before coding. Not for small edits.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Framing acceptance contracts

Multi-part and unattended tasks fail silently when editing starts before locking
what "done" must prove and what files must stay untouched. Separate the underlying
goal from any prescribed mechanism before locking scope, define observable
criteria and file boundaries, and check every clause against real execution after
the final edit.

## Core invariants

- **Ground scope in the repo first.** Read target entry points, callers, tests,
  and config before drafting. Separate the underlying goal from any prescribed
  mechanism; ask only when two plausible readings force incompatible designs,
  otherwise pick the conservative option and state it in the contract.
- **Default to git-ignored `.riff/task-contract.toml`.** When `riff` is available,
  frame per-task boundaries and criteria in `.riff/task-contract.toml` and lock it
  with `riff contract task-lock` (clear with `riff contract task-clear` on landing).
  Task contracts are **monotonic overlays**: they can tighten—never weaken—tracked
  `.riff/contract.toml`. Reserve tracked `.riff/contract.toml` (human-locked via
  `riff contract lock`) for repo-wide baseline rules, including human-locked
  `retired_globs` waivers for intentional feature/test deletion (never self-waived
  in `.riff/task-contract.toml`). When `riff` is unavailable, keep the same
  contract checklist in working notes and check `git diff --name-only` manually.
- **Enforce file boundaries and freeze zones.** Narrow `allowed_globs` to the
  task's real files (include `.riff/**` when updating harness probes) and put
  high-blast-radius or collaborative freeze zones (unrelated packages, CI
  pipelines, lockfiles, migrations, or frozen UI/UX surfaces on external/shared
  PRs) in `forbidden_globs`. Pause and justify before widening scope.
- **Preserve anti-weakening rules.** Never add skips/xfails or delete/relax
  existing assertions unless explicitly authorized; set
  `allow_test_modifications = false` on pure behavior-preserving refactors when
  existing black-box tests cover the contract.
- **State observable criteria plus unchanged behavior.** Phrase criteria (`C1`,
  `C2`, …) as externally observable inputs, outputs, auth/error edges, and durable
  state—never implementation tasks. For bugfixes or targeted extensions, include
  an explicit **unchanged behavior** clause naming adjacent flows that must stay
  intact. Pair criteria with executable probes or commands (read
  `references/contract-patterns.md` for API, CLI, UI, bugfix, and refactor shapes).
- **Log non-obvious forks to `.riff/decisions.tsv`.** For multi-phase or
  unattended runs, record reversible decisions, pivots, and resume points in
  git-ignored `.riff/decisions.tsv` via `scripts/log_decision.py` (read
  `references/decision-trail.md` only for multi-phase or paused/resumed runs).
- **Verify after the final edit.** Run `riff verify run` first and
  `riff contract check` second (zero edits in between), confirming diff scope,
  anti-weakening checks, and every criterion pass on the final workspace state.

## Task-contract shape (`.riff/task-contract.toml`)

```toml
version = 1
goal = "Add cursor pagination to GET /api/events while preserving unpaginated callers"

[boundaries]
allowed_globs = ["src/events/**", "tests/events/**", ".riff/**"]
forbidden_globs = [".github/**", "migrations/**", "src/auth/**", "src/ui/**"]
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
requirement = "GET /api/events?limit=2 returns 2 items + next_cursor; limit <= 0 returns 400"
probes = ["events-cursor-pagination"]

[[criteria]]
id = "C2"
requirement = "Unchanged behavior: GET /api/events without cursor keeps legacy payload and ordering"
probes = ["events-legacy-compat"]
```

## Gotchas

- Implementation-shaped criteria ("add `parse_cursor()`") pass even when the live
  endpoint ignores the parameter; test externally observable behavior.
- Editing `.riff/contract.toml` for single-task criteria churns git history and
  invalidates `workspace_digest`; use `.riff/task-contract.toml` instead.
- If a repo has no `.riff/verify.toml`, omit probe-backed `[[criteria]]` in
  `.riff/task-contract.toml` (or add `.riff/verify.toml` first) so
  `riff contract check` enforces boundaries cleanly without missing-probe errors.
- Revert incidental formatting or cleanup outside `allowed_globs` before final
  verification.

## References

- `references/contract-patterns.md` — read when mapping multi-part features,
  bugfixes, refactors, or collaborative PRs into globs, unchanged-behavior clauses,
  and executable probes.
- `references/decision-trail.md` — read for multi-phase, long-running, or
  unattended runs, or when pausing/resuming a branch (skip for short tasks).
- `scripts/log_decision.py` — run (do not read) from `<skill-dir>` to append
  sanitized rows or `--start-run` markers to `.riff/decisions.tsv` (Python 3
  stdlib; takes `--help`; skip for short tasks).
- `references/sources.md` — the sources this skill follows.
- `assets/agents-snippet.md` — always-on acceptance-contract snippet for project
  agent instruction files.
