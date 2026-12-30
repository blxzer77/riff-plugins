## Tests

A change that alters behavior is not done until a test would fail without it.

- Bug fix: write a behavioral test that fails for the reported reason before fixing.
- Reject hollow tests: no assertion-free tests, tautologies, or presence-only
  checks (`is not None` / `toBeDefined`) where concrete values/invariants matter.
- Flakes: fix with condition-based waiting, injected clocks, and isolated state—never
  fixed sleeps or retries.
- Never weaken, skip, or delete a failing test to get green; run touched tests
  plus `riff contract check` (when `.riff/` exists) and report what ran.
