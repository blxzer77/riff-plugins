---
name: checking-invariants
description: Checks invariants via TLA+ or state search. Use when races, retries, leases, state machines, or protocols must hold, asked if X can happen, or model checks fail. Not for routine tests.
license: Apache-2.0
metadata:
  verified-on: "2026-12-22"
---

# Checking invariants

Bugs in concurrent, retried, or event-driven code hide in interleavings no example
test thought of. Checking every reachable case within explicit bounds either
produces a replayable counterexample or a pass with stated bounds.

## Workflow

- [ ] **State the promise.** Write it once in domain terms ("a job never runs on
      two workers at once") and once as a predicate: a **state invariant** (holds
      in every reachable state) or a **transition predicate** (constrains when an
      action may fire). Name the exact bad state or transition; never weaken the
      promise to pass.
- [ ] **Pick the cheapest mechanical tool.** Extend an existing repo model/checker
      first. Otherwise match the question:
      - *Small single-service component whose real code can run directly:* check
        invariants against the real code first (race detector, multi-process/crash
        harness, or bounded stateful sequence test in the repo's runner).
      - *Pre-implementation design, multi-service protocol, or repo with `.tla`
        specs:* use TLA+/TLC (`python3 <skill-dir>/scripts/tlc.py check`, or
        `install` if only `tla2tools.jar` is missing, asking first if downloads
        need confirmation). If `.tla` exists and TLC cannot run locally, report
        that with the setup command and still check core interleavings mechanically.
      - *No TLC / code-level interleavings:* write a bounded BFS/DFS enumerator
        (`references/state-enumeration.md`) rather than prose reasoning alone.
      - *Input-domain or unbounded claims:* exhaustive/property tests over small
        domains; for every size, state plainly that a bounded check is not a proof.
- [ ] **Make the model true to the code or design.** One action = one atomic step
      (one store call, message, or method); merging two calls hides races. Name
      actions after `file:function`, grant full environment freedom (any actor at
      any time, crashes, expiry, retries, duplicates), keep constants small (two
      workers, two jobs), and bound counters.
- [ ] **See the check fail.** Run on a known-broken variant or current suspect
      code; a check never seen failing proves nothing.
- [ ] **Replay each counterexample on real code** step by step as a test. If a
      step is impossible in code, fix the model and explain why; if every step
      can happen, it is a real bug. For unbuilt designs, give the interleaving in
      the design's own terms.
- [ ] **Fix code, then update model from code.** Edit code first, sync the model
      to the fixed code, and rerun; never shape the model to pass. Change the
      promise only with explicit evidence (spec, ticket, owner).
- [ ] **Leave it runnable.** One command, pinned tool version, fast enough to
      rerun; record covered files and last-confirmed commit.

## Report

```text
Promise: <plain sentence> / <predicate>
Checked with: <tool, model or harness path, bounds (actors, depth, input range)>
Result: holds within these bounds | broken
Counterexample: <numbered steps in the code's or design's terms; the test that replays it>
Fix: <code change; model change; promise unchanged, or changed with evidence>
Not covered: <what the model leaves out: timing, crash points, other actors, larger sizes>
Rerun: <one command>
```

## Gotchas

- A pass covers only the model and bounds, not the whole system.
- A red CI model check is a real finding: never delete the invariant, drop an
  action, or add a constraint to get green—fix the code or prove the model wrong.
- After a change, break the fixed code once to confirm the check still fails.
- Encoding a transition rule as a state invariant can pass by forbidding valid
  later steps; verify both bad transitions are rejected and valid next steps stay
  enabled.
- Check safety ("nothing bad happens") before liveness ("something good happens",
  which needs fairness assumptions).
- Keep the systematic check alongside example tests so new orderings stay caught.
- In custom BFS/DFS, deduplicate on the **full** model state (shared state +
  every actor's PC and locals); partial keys silently drop counterexamples.
- Run fault-free interleavings before adding pauses, crashes, or lease expiry so
  a short expiry trace cannot hide a pure concurrency/TOCTOU race.
- Preserve verification soundness in summaries/diagrams: never hide failing,
  skipped, or unchecked rules as passing.
- Keep the verification trust boundary outside untrusted code under test.

## References

- `references/tla-quickstart.md` — read before writing/editing a TLA+ model or
  running TLC flags (skip for code-level enumeration or stateful tests).
- `references/state-enumeration.md` — read when writing a bounded BFS/DFS
  enumerator or stateful sequence check without TLC (skip for existing `.tla` specs).
- `scripts/tlc.py` — run (do not read) from `<skill-dir>` for `check`/`install`/`run`/`path`
  when using TLC (Python 3 stdlib; `--help`); skip when enumerating in code.
- `references/sources.md` — sources this skill follows.
- `assets/agents-snippet.md` — copy into the project's agent instruction file when
  the project keeps models or invariant checks.
