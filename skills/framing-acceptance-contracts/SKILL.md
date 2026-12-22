---
name: framing-acceptance-contracts
description: Frames acceptance contracts, criteria, and anti-weakening file boundaries. Use when scoping multi-file features, refactors, vague tickets, or unattended tasks before coding. Not for small edits.
license: Apache-2.0
metadata:
  verified-on: "2026-12-21"
---

# Framing acceptance contracts

Agents fail multi-part tasks silently when they start editing before stating what
"done" must prove and what files must stay untouched: one sub-requirement gets
dropped, a shared config or unrelated module gets rewritten, or a failing test is
weakened to make the suite green. Frame an explicit acceptance contract before
writing production code, and check every clause against real execution at the end.

## Workflow

- [ ] **Inspect the repository before drafting.** Read the target entry points,
      callers, existing tests, and configuration so boundaries and criteria name
      real paths and observable behaviors rather than guesses. Ask the user only
      when two plausible interpretations lead to incompatible designs; otherwise
      pick the conservative option and state it in the contract.
- [ ] **Define file-scope boundaries.** List the path globs the task is allowed to
      modify (`allowed_globs`) and the paths that must not be touched
      (`forbidden_globs`: unrelated packages, CI pipelines, lockfiles, public API
      definitions, or shared schemas outside the task). If an edit later needs a
      path outside `allowed_globs`, pause and justify widening the boundary instead
      of drifting silently.
- [ ] **Lock anti-weakening rules.** Existing tests are regression guards, not
      obstacles:
  - Never add skip, ignore, or xfail markers to bypass failing tests.
  - Never delete assertions or relax expected status codes, tolerances, or error
    types unless the user explicitly asked to change that behavior.
  - Add new tests for new behavior alongside existing ones.
- [ ] **Write observable acceptance criteria.** Break the request into numbered
      criteria (`C1`, `C2`, …), including implied invariants (backward-compatible
      defaults, unauthorized callers rejected, invalid input refused without partial
      writes, persistence across restart). Pair every criterion with at least one
      end-to-end probe or command that fails without the change and passes with it.
      Read `references/contract-patterns.md` for boundary and probe-mapping templates
      across HTTP APIs, CLIs, UIs, and refactors.
- [ ] **Materialize the contract in a machine-checkable form when supported.**
  - **When `riff` is on `PATH` (or `contract_check` is available as a tool):** write
    `.riff/contract.toml` (and `.riff/verify.toml` probes if absent) so `riff contract check`
    and `riff verify` enforce allowed globs, anti-weakening diff scans, and criterion
    probe proofs automatically. Do not unlock or weaken a user-locked contract.
  - **When `riff` is not installed:** record the contract checklist in your working
    notes and run `git diff --name-only` plus each criterion's verification command
    before finishing.
- [ ] **Verify every clause after the final edit.** Confirm `git status` and the
      diff stay strictly inside `allowed_globs`, no test was skipped or weakened,
      and every criterion's probe passed on the final workspace state. For
      multi-phase, long-running, or unattended runs (or when pausing/resuming a
      branch), read `references/decision-trail.md` and log checkpoints with
      `scripts/log_decision.py` so a reviewer can audit every decision and resume
      cleanly without redoing completed work.

## Contract shape

When writing `.riff/contract.toml`:

```toml
version = 1
goal = "Add cursor pagination to GET /api/events while keeping unpaginated callers working"

[boundaries]
allowed_globs = ["src/events/**", "tests/events/**", ".riff/**"]
forbidden_globs = [".github/**", "migrations/**", "src/auth/**"]
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
requirement = "GET /api/events?limit=2 returns 2 items and a next_cursor that fetches the remainder without duplicates"
probes = ["events-cursor-pagination"]

[[criteria]]
id = "C2"
requirement = "GET /api/events without cursor parameters preserves the legacy response shape and ordering"
probes = ["events-legacy-compat"]
```

## Report

```text
Contract: <goal and where recorded (.riff/contract.toml or inline)>
Boundaries: allowed [<globs>]; untouched [<forbidden globs checked against git diff>]
Criteria:
  - C1 (<requirement>): PASS -- <probe or command and observed output>
  - C2 (<requirement>): PASS -- <probe or command and observed output>
Anti-weakening: <existing tests preserved; no skips or reduced assertions>
Assumptions / deferred: <any ambiguity resolved conservatively or out-of-scope item>
```

## Gotchas

- Criteria written as implementation tasks ("add `parse_cursor()` helper") can pass
  while the user-facing endpoint still ignores the query parameter. Phrase every
  criterion in terms of externally observable inputs, outputs, and stored state.
- Forgetting negative and compatibility criteria is the most common source of
  regressions: always include at least one criterion for legacy callers or invalid
  inputs when extending an existing interface.
- Modifying files outside scope "while in there" (formatting unrelated modules,
  upgrading dependencies, renaming helpers) breaks reviewability and violates
  `allowed_globs`. Revert incidental edits before final verification.
- Running criterion checks before a final cleanup edit leaves stale proof. Re-run
  `riff verify` / `riff contract check` (or every criterion command) after the very
  last file write.

## References

- `references/contract-patterns.md` — read when mapping multi-part feature, refactor,
  or bug-fix requests into scope globs, negative invariants, and executable probes.
- `references/decision-trail.md` — read for multi-phase, long-running, or unattended
  runs, or when pausing/picking up an in-flight branch (skip for short single-session
  tasks).
- `scripts/log_decision.py` — run (do not read) from `<skill-dir>` to append
  sanitized rows or `--start-run` boundaries to an append-only TSV decision trail
  (Python 3 standard library; takes `--help`; skip for short tasks).
- `references/sources.md` — the sources this skill follows.
