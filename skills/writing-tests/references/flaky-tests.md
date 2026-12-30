# Flaky tests

Contents: [Diagnose](#diagnose) · [Reproduce by runner](#reproduce-by-runner) · [Causes and fixes](#causes-and-fixes) · [Common traps](#common-traps) · [Rules](#rules)

A flaky test passes and fails on the same code. It trains everyone to ignore red
builds, so it is a defect to fix, not a nuisance to retry.

Source: Martin Fowler, "Eradicating Non-Determinism in Tests"
(https://martinfowler.com/articles/nonDeterminism.html); Software Engineering at
Google, ch. 11 (https://abseil.io/resources/swe-book/html/ch11.html).

## Diagnose

1. Reproduce: run the single test in a loop (20–50 times), then the whole file,
   then in random order or in parallel if the runner supports it. Note which
   mode fails.
2. Fails alone → the cause is inside the test or the code (time, randomness,
   async). Fails only with others → shared state or ordering.
3. Read the failure values; they usually name the race (an off-by-one
   millisecond, a missing row, a stale cache, or a port collision).

## Reproduce by runner

Use only the runner and plugins already installed in the project; do not add a
new dependency solely for a one-off reproduction (CLI flags verified
2026-12-04):

| Ecosystem | Loop / stress | Order / concurrency / race |
|---|---|---|
| Go (`go test`) | `go test -count=30 ./...` | `-shuffle=on` (replay with `-shuffle=<seed>`), `-race` |
| Rust (`cargo`) | shell loop; if `cargo-nextest` is installed: `cargo nextest run --stress-count 30` | parallel by default; compare with `cargo test -- --test-threads=1` to isolate shared-state flakes |
| Python (`pytest`) | `for i in $(seq 30); do pytest -x <path> \|\| break; done` | if `pytest-randomly` is installed: `--randomly-seed=<seed>` |
| JS/TS (`node --test`) | shell loop | `--test-concurrency=1` vs parallel; on Node versions with `--test-randomize`: replay with `--test-random-seed=<n>` |
| JS/TS (`vitest` / `jest`) | shell loop | Vitest: `--sequence.shuffle --sequence.seed=<n>`; Jest (`jest-circus`): `--randomize --seed=<n>` |

## Causes and fixes

| Cause | Symptom | Fix |
|---|---|---|
| Real time | expiry, timeouts, "today" logic fails near boundaries | inject a clock or use the runner's fake timers; advance time explicitly; test both sides of the boundary |
| Sleeping for async work | passes on fast machines | **condition-based waiting**: await the actual signal/event, use a callback, or poll the target state with a bounded timeout instead of fixed sleeps |
| Unseeded randomness | rare failures with odd values | seed it, or inject the random source; for property tests, keep the failing seed |
| Shared state | fails depending on order | build fresh state per test (new DB schema/transaction, temp dirs); do not rely on cleanup |
| Remote services | network errors, rate limits | fake at the boundary; verify the fake with a contract test |
| Concurrency in the code | intermittent wrong results | the bug is real; reproduce with controlled scheduling or many iterations, then fix the code |
| Leaked resources | later tests time out | close handles in the code under test; pool or scope resources |

## Common traps

- **Fake timers + real async I/O.** Global fake timers can freeze real timers
  inside DB drivers, HTTP clients, or microtask-flushing helpers and deadlock
  the test. Prefer injecting a narrow clock (`now()`) for logic under test, or
  scope fake timers narrowly and use async timer advancement when promises are
  involved.
- **Timezone, DST, and "today".** Tests relying on the machine's local timezone
  or current wall-clock date pass locally and fail in CI, after midnight, or
  across DST shifts. Pass explicit timestamps/timezones into the test instead
  of depending on ambient system time.
- **Hardcoded ports and shared temp paths.** Parallel test runs collide on
  fixed ports (e.g., `:8080`) or fixed file paths (e.g., `/tmp/test.db`). Bind
  to ephemeral port `0` and allocate a per-test temp directory.
- **Relying on `afterEach` cleanup.** If a test crashes or runs concurrently,
  cleanup does not protect sibling tests. Isolate state per test on setup and
  register teardown hooks that always run to close handles.

## Rules

- Never fix flakiness by adding retries, raising sleeps, or loosening
  assertions; those hide the race and the next one.
- Keep the behavior covered. A fix that deletes the expiry check makes the test
  stable and useless; rerun the failing mode (loop 20–50×, shuffled order, or
  parallel) to verify stability, and confirm the test still fails when the
  behavior is broken.
- If a fix will take time, quarantine the test (skip with a tracked reason)
  rather than leaving it in the main suite, and keep the quarantine small and
  short-lived.
