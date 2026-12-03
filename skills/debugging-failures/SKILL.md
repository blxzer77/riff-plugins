---
name: debugging-failures
description: Finds and fixes the root cause of a failure. Use when something crashes, gives wrong output, fails a test or a job, or a user reports a bug whose cause is not known yet, even if they offer a guess. Not for adding features, performance tuning, flaky-test cleanup or reviewing a diff.
license: Apache-2.0
metadata:
  verified-on: "2026-12-03"
---

# Debugging failures

A fix is only as good as the observed failure it removes. Never edit production code
on a static hunch alone, and never hide a symptom with a broader `catch`, a blind
retry, a fallback default, or a patch in the display layer. Observe the failure
first, trace it to the first wrong decision, fix it there, and prove the original
failure now passes.

## Workflow

- [ ] **Restate the failure and separate guess from fact.** Record what happened vs.
      what should have happened, the exact error and location, the input, and the
      command. Treat the reporter's guess ("probably encoding", "just default X in
      render.py") as an untested hypothesis; refute it explicitly in line 1 of your
      report when evidence contradicts it.
- [ ] **Reproduce the failure *before* editing production code (hard gate).**
      - Running the existing passing test suite does **not** count as reproducing
        the bug.
      - If the report includes a failing command or entry point (for example
        `python -m reports data/sales.csv`), run it and observe the wrong output or
        traceback *before* touching any source file.
      - If the failure comes from a log or external fault (dropped connection, bad
        webhook payload), write and run a minimal failing test or script that
        triggers the exact logged mechanism, and watch it fail for the reported
        reason *before* editing production code.
      - If you genuinely cannot reproduce the failure, stop and report what you
        tried, the leading hypothesis, and what evidence is missing; do not ship a
        speculative edit as a fix.
- [ ] **Trace back to the origin.** Follow the bad value or decision backward from
      the crash site to where it was first produced. Test competing hypotheses by
      running code and inspecting real state, changing one variable at a time (or
      bisecting when a known good commit exists). Revert any edit motivated by a
      refuted hypothesis.
- [ ] **Fix at the origin, not the symptom.** Ask whether the triggering state is
      legitimate. If it is, handle it narrowly where it failed; if it should never
      exist, fix what created it. Keep retry/catch conditions as narrow as the fault
      (for example, retry only errors marked `transient=True`, never declines or
      programming bugs), and do not drop bad input or add lossy defaults unless
      explicitly asked.
- [ ] **Check sibling callers and blast radius.** Search other callers of the faulty
      code and copies of the pattern. Report who else was affected (other endpoints,
      jobs, persisted bad data, or long-lived state).
- [ ] **Verify with the exact same reproduction.** Re-run the command or test that
      failed before your edit, confirm it now passes for the right reason, and run
      the rest of the relevant test suite. Show before and after output.

## Report

```text
Cause: <the wrong decision, file:line, and how the reported input reaches it>
Evidence: <reproduction failing before the edit, then passing after: commands and output>
Fix: <what changed, and why there (note explicitly what stays unretried/failing if relevant)>
Also affected: <other callers, data, processes; or "none found" and how you searched>
Not verified: <what you could not reproduce or run>
```

When the reporter's guess or suggested band-aid was wrong, say so in the opening line.

## Gotchas

- A regression test that was never seen failing before the edit proves nothing about
  the fix.
- The traceback line is where the failure surfaced, not where it started; check the
  parser, producer, or shared mutable state upstream.
- Intermittent failures depend on an unisolated variable (order, time, concurrency,
  shared state between calls); isolate a deterministic repro before fixing. For
  flaky tests in test code, use `writing-tests`.
- Production traceback line numbers that do not match the repository mean deployed
  code differs; say so before claiming a fix.

## References

- `references/sources.md` — the debugging literature this skill follows.
- `assets/agents-snippet.md` — copy into the project's agent instruction file for always-on debugging defaults.
