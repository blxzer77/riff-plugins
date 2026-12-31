---
name: writing-tests
description: Writes behavioral tests and repairs flaky or weak suites. Use when adding unit, regression, or characterization tests, judging test strength, or fixing flaky/over-mocked tests. Not for CI or load.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Writing tests

Tests exist to catch regressions through observable behavior, not to inflate
line coverage or mirror private implementation details. Skip redundant tests for
docs, formatting, pure renames, or config-only edits—state why and run existing
checks.

## Core invariants

- **Bug fixes fail first.** Reproduce the defect through the public interface
  and observe the test **fail for the reported reason** before fixing production
  code; report failing-before / passing-after evidence (or why failing-before
  was impossible).
- **Changed behavior tests observable edges.** Cover normal paths, boundaries
  (empty, one, limit, limit+1, timezone/rounding/encoding), invalid inputs, and
  error paths through the public API at the smallest level with real
  collaborators.
- **Refactors pin behavior before moving code.** Add persistent characterization
  tests that **pass on the original code** first (type checks and ad hoc scripts
  never replace durable suite tests), keep them unchanged across the refactor,
  and grep all naming casings (`snake_case`, `camelCase`, `PascalCase`,
  `kebab-case`) after renames.
- **Anti-hollow assertions.** Never write assertion-free tests, tautologies, or
  presence-only checks (`is not None`, `toBeDefined`, `len > 0`) where concrete
  value or state invariants matter. Assert literal expected outputs derived from
  the spec—never paste unverified production output to freeze bugs. Pair any
  "nothing happened" assertion with a positive twin proving the check detects
  the side effect when it occurs.
- **Diff-scoped mutation and contract gates (proportional to risk).** Reserve
  mutation checks for explicit suite-strength audits or high-risk changed logic,
  using an existing tool (`.riff/verify.toml` `kind = "mutation"` probe,
  `cargo-mutants --in-diff`, `mutmut`, `stryker`) or 1–2 quick manual spot-check
  mutants—**never hand-roll custom multi-mutant harnesses from scratch for small
  localized edits**. Keep test suites concise and proportional to change scope.
  When `.riff/` is present, run `riff contract check` so anti-weakening rules
  (`forbid_hollow_tests`, `forbid_assertion_reduction`, `forbid_test_skips`)
  verify no test strength was lost.
- **Spec-derived properties and differential oracles.** For parsers, codecs,
  math, or invariant-heavy transforms, write property-based tests derived from
  the **spec** (not restating the implementation) and compare optimized or
  complex paths against a simple differential oracle (`references/property-based-testing.md`).
- **Condition-based waiting and hermeticity for flakes.** Reproduce flaky tests
  in the failing mode (20–50× loop, shuffled order, or parallel), then eliminate
  nondeterminism with **condition-based waiting** (awaiting signals/events or
  bounded polling on real state—never fixed `sleep` delays), injected clocks or
  fake timers, seeded randomness, and isolated per-test state (`references/flaky-tests.md`).
  Confirm the fixed test still fails when the guarded behavior breaks.
- **Smallest real level & doubles hierarchy.** Prefer **real → fake → stub →
  mock**: use test doubles only at external process boundaries you do not own
  (payment APIs, email, clocks), never between your own modules; assert
  interactions only when the interaction *is* the spec.

## Never do these to get green

- Weaken, skip, or delete a failing test without proving the test itself is wrong
  (or using a human-authorized retirement waiver) and stating why.
- Add retries, longer sleeps, or looser assertions to silence a flaky test.
- Change production semantics to fit a test (making code testable by injecting
  a clock is fine; altering product behavior is a product decision).
- Blindly update snapshots/baselines, or claim pass without running the touched
  tests and nearest suite.

## Gotchas

- Follow project test conventions (runner, layout, naming), **but never copy
  broken patterns** (internal-module mocks, presence-only or assertion-free
  tests). When an existing mocked test pins a bug you are fixing, explain why
  before replacing it with a behavioral test.
- For LLM features, assert deterministic structure and invariants in unit tests;
  evaluate output quality in an eval suite.

## References

Read only when the matching condition applies; skip unrelated references on
routine test edits.

- `references/flaky-tests.md` — diagnosing/fixing nondeterministic tests and
  condition-based waiting.
- `references/integration-tests.md` — tests touching a database, filesystem,
  local HTTP/network server, background jobs, or external API boundaries (skip
  for pure-logic unit tests).
- `references/property-based-testing.md` — spec-derived properties and
  differential-oracle testing for parsers, codecs, math, or stateful invariants
  (skip for routine example tests).
- `references/mutation-testing.md` — auditing suite strength or running
  diff-scoped mutation checks (`kind = "mutation"`).
- `references/test-strategy.md` — test level/shape strategy for a new project or
  full-suite rebalance (skip for single-module edits).
- `assets/agents-snippet.md` — always-on testing snippet for project agent docs.
