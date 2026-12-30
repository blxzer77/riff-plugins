---
name: debugging-failures
description: Enforces root-cause debugging (reproduce first, test premises, fix origin). Use when debugging bugs, crashes, wrong output, or failing tests/CI. Not for prod outages, perf, flaky tests, or review.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Debugging failures

Find the first place the program made the wrong decision, prove it with evidence,
fix it at the origin, and confirm the original failure is gone—never mask symptoms
with broad `catch`, blind retries, fallback defaults, or display-site patches.

## Core invariants

- **Reproduce before editing production code.** Restate actual vs. expected
  behavior, exact error/location, input, and command. Treat any reporter guess
  as a hypothesis to test, and refute it upfront when contradicted. When `.riff/`
  evidence exists, inspect `.riff/evidence/runs/<run_id>/probes/<id>.log`,
  `browser-report.md`, and failure screenshots first, and use
  `riff verify run --probe <id>` for fast targeted reproduction. Capture the
  failure in a test that **fails for the reported reason** before fixing code.
- **Isolate the origin and test premises.** Trace backward from the symptom to
  the first wrong value or decision by observing real state.
  - **Attack the premise** if ≥2 fixes sharing an assumption fail: state the
    premise explicitly and run a direct observation testing it (check failure
    distribution, not just magnitude).
  - **Detached-worktree `git bisect`:** when bisecting a multi-commit regression,
    run `git bisect` inside a temporary detached worktree (`git worktree add
    --detach ...`) rather than mutating the active checkout, so concurrent
    sessions and uncommitted edits stay untouched (`references/isolation-and-bisect.md`).
- **Fix at the producer, not the symptom.** Handle legitimate edge states where
  they break; fix the producer when bad state should never exist. Keep `catch`,
  retries, and fallbacks narrow (transient failures only, never bad inputs or
  programming bugs), never silently drop malformed records, never patch wrong
  data at the display site, and revert edits from refuted hypotheses. If a bug
  cannot be reproduced, report what was ruled out, the leading hypothesis, and
  minimal diagnostics—never ship a speculative fix.
- **Bug-Cluster Whole-Flow Sweep.** When **≥2 related defects** surface in the
  same user flow or component (sibling handlers, parsing/validation paths, state
  transitions, or UI actions), sweep the entire flow end to end and **batch-fix
  the remaining cluster** before handing back instead of fixing one symptom per
  round.
- **Audit sibling callers and side-effect boundaries.** Check other callers,
  jobs, persisted bad records, and long-lived processes. For duplicate-action,
  retry, or crash-recovery bugs, audit every state write and side-effect
  boundary (remote calls, local status updates, outbox/webhook enqueues,
  consumer acks) and enforce idempotency and monotonic state invariants in the
  **owning store or schema** (unique key / conditional update), not only one
  caller.
- **Verify with real evidence.** Re-run the original failing reproduction and
  the related suite (or `riff verify run`) and report concisely: contradicted
  guess first (if any), root cause (`file:line`), failing-before / passing-after
  evidence, fix and sibling/cluster audit, and explicit `Not verified` gaps.

## Gotchas

- Traceback line = where the error surfaced, not started (e.g., `split` failing
  on quoted CSV commas).
- Restart-only failures point to persisted state first (caches, configs, locks,
  serialized files).
- Intermittent failures hide a condition (order, time, concurrency, shared
  state); make them deterministic before fixing (for flaky tests, use
  `writing-tests`).
- Mismatched production traceback lines mean deployed code differs—say so (for
  active production outages, use `operating-deployments`).
- A regression test never seen failing proves nothing.

## References

- `references/isolation-and-bisect.md` — read for detached-worktree `git bisect`,
  input shrinking, CPU/heap traces/hangs, persisted/env isolation, concurrency,
  or production-only bugs; skip for small single-file bugs with clear repros.
- `references/sources.md` — debugging literature citations; read only when
  auditing.
- `assets/agents-snippet.md` — always-on debugging snippet for project agent docs.
