---
name: debugging-failures
description: Enforces root-cause debugging (reproduce first, test premises, fix origin). Use when debugging bugs, crashes, wrong output, or failing tests/CI. Not for features, perf, flaky tests, or diff review.
license: Apache-2.0
metadata:
  verified-on: "2026-12-22"
---

# Debugging failures

Find the first place the program made the wrong decision, prove it with evidence,
fix it at the origin, and confirm the original failure is gone—never mask symptoms
with broad `catch`, blind retries, fallback defaults, or display-site patches.

## Workflow

- [ ] **Restate the failure:** actual vs. expected, exact error/location, input,
      and command. Treat the reporter's guess ("probably encoding") as a
      hypothesis to test, and refute it upfront if contradicted.
- [ ] **Reproduce before editing code.** Run the real command/entry point (or
      smallest fixture/fake reproducing the exact log mechanism) and put it in a
      test that **fails for the reported reason** before touching production code.
- [ ] **Isolate the root cause.** Trace backward from the symptom to the first
      wrong value/decision, testing one hypothesis at a time by observing real
      state.
      - **Attack the premise** if >=2 fixes sharing an assumption fail: state the
        premise in one sentence and run an observation testing it directly (check
        failure distribution, not just size).
      - Check introducing commits/PR history for surprising behavior; bisect when
        a known-good version exists.
      - Read `references/isolation-and-bisect.md` only when the cause is not
        obvious from the traceback (multi-commit regressions, large inputs,
        CPU/heap traces/hangs, persisted/env state, concurrency, CI/restart-only
        failures).
- [ ] **Fix at the origin.** Handle legitimate edge states where they break; fix
      the producer when the bad state should never exist.
- [ ] **Audit sibling callers and side-effect boundaries.** Search other callers,
      endpoints, jobs, persisted bad data, and long-lived processes. For
      duplicate-action, retry, or crash-recovery bugs, audit every state write
      and side-effect boundary (remote calls, local status updates, outbox/webhook
      enqueues, consumer acks) and enforce idempotency and monotonic state
      invariants in the **owning store or schema** (unique key / conditional
      update), not only in one caller.
- [ ] **Verify** with the original failing reproduction and the related suite (or
      state what ran instead).

## Do not hide the failure

- Keep `catch`/retry/fallback narrow—only for genuinely transient errors, never
  declines, bad inputs, or programming bugs.
- Never silently drop bad input (skipping rows, `errors="ignore"`, defaults)
  unless lossy behavior was requested; malformed records must keep failing.
- Never patch wrong data at the display site; revert changes from refuted
  hypotheses.
- If unreproducible, report what you tried, the leading hypothesis, and a
  diagnostic—never ship a speculative fix.

## Report

```text
Cause: <wrong decision, file:line, and how reported input reaches it>
Evidence: <reproduction failing before and passing after: commands and output>
Fix: <what changed, and why there>
Also affected: <other callers, data, processes; or "none found" and how searched>
Not verified: <what could not be reproduced or run>
```

When the user's guess was wrong, say so in the first lines.

## Gotchas

- Traceback line = where the error surfaced, not started (e.g., `split` failing on
  quoted CSV commas).
- Restart-only failures point to persisted state first (caches, configs, locks,
  serialized files).
- Intermittent failures hide a condition (order, time, concurrency, shared state);
  make them deterministic before fixing (for flaky tests, use `writing-tests`).
- Mismatched production traceback lines mean deployed code differs—say so.
- A regression test never seen failing proves nothing.

## References

- `references/isolation-and-bisect.md` — read for multi-commit `git bisect`,
  input shrinking, CPU/heap traces/hangs, persisted/env isolation, concurrency,
  or production-only bugs; skip for small single-file bugs with clear repros.
- `references/sources.md` — debugging literature citations; read only when auditing.
- `assets/agents-snippet.md` — always-on debugging snippet for project agent docs.
