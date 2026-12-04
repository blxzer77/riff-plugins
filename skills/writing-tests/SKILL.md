---
name: writing-tests
description: Writes tests that catch regressions and preserve behavior. Use when fixing a bug, adding or changing behavior, refactoring (especially untested code), judging coverage, choosing a test strategy, or fixing flaky or over-mocked tests, even if tests aren't mentioned. Not for CI setup or load testing.
license: Apache-2.0
metadata:
  verified-on: "2026-12-04"
---

# Writing tests

Tests are what keep a codebase changeable. When a change alters observable
behavior, add or update a behavioral test unless existing coverage already protects
that behavior or a test is not applicable. For documentation, formatting, pure
renames, configuration-only changes, and other no-behavior changes, do not add a
redundant test; state the reason and retain the relevant existing checks.

## Workflow

**Bug fix**
- [ ] Reproduce the bug as a test through the public interface, using the user's
      scenario. Run it and **see it fail for the reported reason** before editing
      production code. A test you never saw fail proves nothing.
- [ ] If the bug was found high (end-to-end, API), keep the high-level check if
      cheap and add the smallest test that still fails.
- [ ] If no test can reproduce it at a reasonable cost (needs production state, a
      slow end-to-end rig, or mocks that would be the whole test), use the nearest
      rerunnable check (a script, command, or recorded request). No new test is
      better than one that only exercises mocks.
- [ ] Fix the code, then run the new test and the related suite.
- [ ] Report the test or check, confirming it failed before and passes now (or why
      failing-before evidence could not be collected).

**New or changed behavior**
- [ ] List the changed observable behaviors: the normal case, boundaries (empty,
      one, limit, limit+1, and domain transitions such as calendar/timezone,
      rounding, or encoding), invalid input, and user-visible error paths.
- [ ] Add or update tests through the public API at the smallest level that gives
      confidence. Reuse an existing test when it already protects that behavior.
- [ ] Run them; if a new test meant to guard a behavior passes before the code
      exists, fix or delete it.

**Refactor**
- [ ] If the code lacks tests, first add persistent characterization tests to the
      project's normal test suite, pinning current observable behavior. Run them
      against the original code and see them pass before refactoring. A clean type
      check or lint run does not pin behavior.
- [ ] Keep those tests unchanged while refactoring and run them again. An ad hoc
      comparison script or randomized probe can supplement the suite, not replace
      a durable test file.
- [ ] After a rename or move, search the whole repository for the old name and its
      naming variants (`snake_case`, `camelCase`, `PascalCase`, `kebab-case`): type
      checkers miss strings, config, docs, and test names.

**Flaky or weak suites**
- [ ] Flaky: reproduce in the failing mode (loop 20–50×, shuffled order, or
      parallel), fix the nondeterminism or shared state without changing production
      semantics, rerun the failing mode, and confirm the test still fails when the
      guarded behavior is broken.
- [ ] Coverage/strength audit: judge by whether realistic mutations fail the suite,
      not by line coverage; replace internal mocks with real collaborators, and do
      not pad coverage on trivial accessors.

**Before reporting done**: run the tests you touched plus the nearest suite. Never
claim tests pass without running them; if you cannot run them, say so.

## What a good test looks like

- **Behavior, not structure.** Call the public API and assert on observable results
  (return values, state, output, persisted data) with specific values rather than
  truthiness. If a behavior-preserving refactor breaks a test, the test is wrong.
  Needing to test a private function is a design signal, not a reason to expose it.
- **One behavior per test, named for it.** Keep expected values literal—no loops or
  conditionals mirroring production logic to compute them.
- **Expected values come from the spec, not from the code.** Never paste the code's
  output into an assertion; that freezes bugs into the suite. Exception: a
  characterization test before a refactor pins today's output on purpose—name it as
  one, and explicitly call out any pinned behavior that looks buggy or surprising
  so the user can decide separately.
- **"Nothing happened" needs a case where it happens.** Asserting no email was
  sent or no charge was made proves little until another case shows the same check
  observes the side effect when it does occur.
- **Deterministic and hermetic.** No real sleeps, wall-clock time, unseeded
  randomness, network, or shared mutable state across tests. Inject a clock or
  use the runner's fake timers; build fresh state per test.
- **Minimal, explicit test data.** Prefer small builders/factories with valid
  defaults and pass only the fields the assertion depends on; avoid giant shared
  fixtures that couple unrelated tests together.

## Choosing the level and test doubles

Default to the smallest test that exercises the behavior with real collaborators.

| Situation | Test at | Why |
|---|---|---|
| Pure logic, parsing, pricing, state machines | unit | fast, precise failures |
| Wiring: handlers, queries, UI components | integration (real DB in a container, real framework, in-process server) | mocks here test assumptions, not the system |
| User-visible flow across processes | a few end-to-end tests | slow and brittle; cover only critical paths |
| Contract between services you own on both sides | consumer-driven contract test | catches breaking changes without a full environment |

If a higher-level test catches a bug no lower-level test catches, add the lower one;
do not duplicate the same assertion at every level.

**Test doubles:** prefer in order — real implementation → fake (working in-memory
version) → stub (canned answers) → mock (expected-call assertions). Use doubles at
process boundaries you do not own (payment APIs, email, clocks, randomness), not
between your own modules. Assert on interactions only when the interaction *is* the
behavior, never on how a result was computed.

## Never do these to get green

- Weaken, skip, or delete a failing test, or loosen its assertion, without
  establishing that the test itself is wrong. If it is, state why explicitly.
- Add retries or longer sleeps to a flaky test; find and remove the nondeterminism.
- Change production behavior to suit a test (e.g., moving a boundary from `>` to
  `>=`). Making code testable (injecting a clock) is fine; changing semantics is a
  separate product decision—propose it instead.
- Update snapshots or golden files without reading the diff, or edit a baseline or
  harness so a failing comparison passes. If the baseline looks wrong, say so and ask.
- Write assertion-free tests just to raise coverage.

## Gotchas

- Follow the project's test conventions (runner, layout, naming, fixtures), **but
  do not copy broken patterns** (such as internal-module mocks or assertion-free
  tests). When an existing mocked test pins a bug you are fixing, state why before
  replacing it with a behavioral test.
- For LLM-powered features, assert on structure and invariants (valid JSON,
  required fields, refusal on bad input) in normal tests; output quality belongs in
  an eval suite, not exact-match assertions.

## References

Read a reference file when its condition below applies; skip unrelated references
on routine bug fixes or single-module refactors.

- `references/flaky-tests.md` — read when diagnosing or fixing a test that passes
  and fails without code changes.
- `references/integration-tests.md` — read when writing or fixing tests that touch
  a database, filesystem, local HTTP/network server, background jobs, or external
  API boundaries (skip for pure-logic unit tests).
- `references/property-based-testing.md` — read when adding or changing parsers,
  serializers, encoders, math, data transformations, or other code with a clear
  invariant (skip for routine refactors or plain example tests).
- `references/mutation-testing.md` — read when auditing suite strength ("are our
  tests good enough?") or before trusting coverage on critical code.
- `references/test-strategy.md` — read when designing a test strategy for a new
  project or rebalancing a full suite (skip when testing a single module).
- `assets/agents-snippet.md` — offer when setting up a project's agent instructions
  or when the user asks to make testing habits always-on.
