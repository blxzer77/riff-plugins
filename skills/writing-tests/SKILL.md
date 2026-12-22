---
name: writing-tests
description: Writes regression tests. Use when fixing bugs, adding/changing behavior, refactoring, judging coverage, or fixing flaky/over-mocked tests (even if tests aren't named). Not for CI, lint, or load.
license: Apache-2.0
metadata:
  verified-on: "2026-12-22"
---

# Writing tests

When a change alters observable behavior, add or update a behavioral test unless
existing coverage already protects it or a test is not applicable. Skip redundant
tests for docs, formatting, pure renames, or config-only edits—state why and run
existing checks.

## Workflow

**Bug fix**
- [ ] Reproduce through the public interface using the user's scenario, run it,
      and **see it fail for the reported reason** before editing production code.
      (If found E2E, add the smallest failing test too; if a test would only
      exercise mocks, use the nearest rerunnable check instead.)
- [ ] Fix production code, run the new test + related suite, and report
      failing-before / passing-after evidence (or why failing-before was
      impossible).

**New or changed behavior**
- [ ] Cover changed observable cases: normal path, boundaries (empty, one, limit,
      limit+1, calendar/timezone, rounding, encoding), invalid input, and error
      paths. Add/update via public API at the smallest confident level; confirm a
      new test would not pass before the code exists.

**Refactor**
- [ ] If untested, add persistent characterization tests to the normal suite and
      see them **pass on the original code** first (type checks/lint do not pin
      behavior; ad hoc scripts supplement, never replace, durable tests).
- [ ] Keep those tests unchanged during the refactor and rerun them. After any
      rename/move, grep the whole repo for `snake_case`, `camelCase`,
      `PascalCase`, and `kebab-case` across strings, config, docs, and tests.

**Flaky or weak suites**
- [ ] Flaky: reproduce in the failing mode (20–50× loop, shuffled order, or
      parallel), remove nondeterminism/shared state without changing production
      semantics, rerun, and confirm the test still fails when the guarded
      behavior breaks.
- [ ] Strength audit: judge by whether realistic mutations fail the suite, not
      line coverage; replace internal mocks with real collaborators; skip trivial
      accessors.

**Before reporting done**: run touched tests + nearest suite; never claim pass
without running them.

## What a good test looks like

- **Behavior, not structure.** Call the public API and assert literal observable
  outputs/state from the spec—never paste production output to freeze bugs (for
  pre-refactor characterization tests, name them explicitly and call out any
  surprising pinned behavior). Needing to test a private helper is a design smell.
- **"Nothing happened" needs a positive twin.** Pair assertions of no side effect
  with a case proving the same check observes the side effect when it happens.
- **Deterministic and hermetic.** No real sleeps, wall-clock dependence, unseeded
  randomness, network, or shared mutable state; inject clocks/fake timers and
  build fresh minimal state per test.
- **Smallest real level & doubles hierarchy.** Default to the smallest test with
  real collaborators (unit for pure logic; integration with real DB/framework for
  wiring; few E2E). Prefer **real → fake → stub → mock**: use doubles only at
  process boundaries you do not own (payment APIs, email, clocks), never between
  your own modules; assert interactions only when the interaction *is* the spec.

## Never do these to get green

- Weaken, skip, or delete a failing test without proving the test itself is wrong
  and stating why.
- Add retries or longer sleeps to a flaky test instead of removing nondeterminism.
- Change production semantics to fit a test (e.g., `>` to `>=`); making code
  testable (injecting a clock) is fine, semantics changes are product decisions.
- Blindly update snapshots/baselines/harnesses to hide failures, or write
  assertion-free tests for coverage.

## Gotchas

- Follow project test conventions (runner, layout, naming), **but never copy
  broken patterns** (internal-module mocks, assertion-free tests). When an
  existing mocked test pins a bug you are fixing, explain why before replacing it
  with a behavioral test.
- For LLM features, assert structure/invariants in normal tests; evaluate output
  quality in an eval suite.

## References

Read only when the matching condition applies; skip unrelated references on
routine bug fixes or single-module refactors.

- `references/flaky-tests.md` — diagnosing/fixing nondeterministic tests.
- `references/integration-tests.md` — tests touching a database, filesystem,
  local HTTP/network server, background jobs, or external API boundaries (skip
  for pure-logic unit tests).
- `references/property-based-testing.md` — parsers, serializers, encoders, math,
  or invariant-heavy transforms (skip for routine example tests).
- `references/mutation-testing.md` — auditing suite strength or critical coverage.
- `references/test-strategy.md` — test level/shape strategy for a new project or
  full-suite rebalance (skip for single-module edits).
- `assets/agents-snippet.md` — always-on testing snippet for project agent docs.
