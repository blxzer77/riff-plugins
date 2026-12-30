---
name: checking-invariants
description: Checks invariants via TLA+ or state search. Use when races, retries, leases, state machines, or protocols must hold, asked if X can happen, or model checks fail. Not for routine tests.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Checking invariants

Bugs in concurrent, retried, or event-driven code hide in interleavings no
example test thought of. Checking every reachable state within explicit bounds
either produces a replayable counterexample or a pass with stated bounds.

## Core invariants

- **Model *before* coding—never write a post-hoc toy spec.** Model the core
  concurrency, retry, lease, or state-machine hazard *before* writing code (or
  before editing suspect concurrent logic). Rubber-stamping finished code with
  a trivial post-hoc spec wastes turns and misses real interleavings.
- **State the promise sharply.** Write it once in domain terms ("a job never
  runs on two workers at once") and once as a predicate: a **state invariant**
  (holds in every reachable state) or a **transition predicate** (constrains
  when an action may fire). Name the exact bad state or transition; never
  weaken the promise to pass.
- **Pick the cheapest mechanical tool without interactive stalls.** Extend an
  existing repo model or checker first:
  - *Small single-service component whose real code runs directly:* check
    invariants against the real code first (race detector, multi-process/crash
    harness, or bounded stateful sequence test in the repo's runner).
  - *Pre-implementation design, multi-service protocol, or repo with `.tla`
    specs:* run the non-interactive check `python3 <skill-dir>/scripts/tlc.py check`.
    If Java 11+ and `tla2tools.jar` are ready (or already cached/authorized),
    run TLC and wire the spec into `.riff/verify.toml` as a `kind = "tla"`
    probe (`spec = "specs/<Model>.tla"`) so `riff verify run` enforces it
    automatically. If TLC/Java is absent and downloads are disallowed or
    unattended, **fall back immediately** to a bounded BFS/DFS enumerator
    (`references/state-enumeration.md`) and record the exact TLC setup command
    under `Not covered`—never stall waiting for download confirmation.
  - *Input-domain or unbounded claims:* use exhaustive or property tests over
    small domains and state plainly that a bounded check is not a proof.
- **Make the model faithful to code or design.** One action = one atomic step
  (one store call, message, or method); merging two calls hides races. Name
  actions after `file:function`, grant full environment freedom (any actor at
  any time, crashes, expiry, retries, duplicates), keep constants small (two
  workers, two jobs), and bound counters.
- **Fail first, replay counterexamples, fix code before model.** Confirm the
  check fails on a known-broken variant or suspect code before trusting a pass.
  Replay every counterexample step by step on real code as a test (or in the
  design's own terms when unbuilt). Fix code first, sync the model from the
  fixed code, and rerun; never shape the model to pass. Leave one fast,
  reproducible rerun command (or `.riff/verify.toml` `kind = "tla"` probe) with
  covered files and bounds recorded.

## Report

State concisely: the **promise** (plain sentence + predicate), **checker &
bounds** (tool, path, actors/depth/domain), **result** (`holds within bounds`
or `broken`), **counterexample & replay test** (if broken), **fix** (confirming
promise stayed intact), **not covered** (timing, crash points, larger bounds,
or missing TLC), and the **rerun command**.

## Gotchas

- A pass covers only the model and bounds, not the whole system.
- A red CI or `riff verify` model check is a real finding: never delete the
  invariant, drop an action, or constrain the environment to get green—fix the
  code or prove the model wrong. Break the fixed code once to confirm the check
  still catches it.
- Encoding a transition rule as a state invariant can pass by forbidding valid
  later steps; verify both bad transitions are rejected and valid next steps
  stay enabled. Check safety before liveness (which needs fairness assumptions).
- In custom BFS/DFS, deduplicate on the **full** model state (shared state +
  every actor's PC and locals); partial keys silently drop counterexamples.
- Run fault-free interleavings before adding pauses, crashes, or lease expiry
  so a short expiry trace cannot hide a pure concurrency/TOCTOU race.
- Preserve verification soundness in summaries: never report failing, skipped,
  or unchecked rules as passing, and keep the trust boundary outside untrusted
  code under test.

## References

- `references/tla-quickstart.md` — read before writing/editing a TLA+ model,
  running TLC flags, or wiring a `.riff/verify.toml` `kind = "tla"` probe (skip
  for code-level enumeration or stateful tests).
- `references/state-enumeration.md` — read when writing a bounded BFS/DFS
  enumerator or stateful sequence check without TLC (skip for existing `.tla`
  specs when TLC is available).
- `scripts/tlc.py` — run (do not read) from `<skill-dir>` for
  `check`/`install`/`run`/`path` when using TLC (Python 3 stdlib; `--help`);
  skip when enumerating in code.
- `references/sources.md` — sources this skill follows.
- `assets/agents-snippet.md` — copy into the project's agent instruction file
  when the project keeps models or invariant checks.
