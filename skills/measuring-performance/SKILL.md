---
name: measuring-performance
description: Measures speed and resource claims before/after. Use when speeding up or slimming code, finding slowdowns, checking benchmarks/alerts, or comparing options. Not for load/monitoring.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Measuring performance

Performance work fails in two ways: optimizing what was never slow, and trusting
a number that measured noise or broken work. Measure the real workload on a
quiet host, profile the actual limiter, change it without altering behavior, and
report numbers another run can reproduce.

## Core invariants

- **State the target claim and measure baseline first.** Name the concrete claim
  ("export finishes <1s for 20k orders") and time the real command/workload at
  realistic input sizes before editing code.
- **Guard against multi-agent host contention.** Never benchmark or trust timing
  comparisons on a saturated shared build host while parallel compilers, test
  suites, headless browsers, or sibling agent worktrees are competing for CPU,
  RAM, or disk I/O. Serialize heavy jobs, wait for a quiet host, or mark results
  `inconclusive`.
- **Profile to find the limiter—never guess from reading code.** Use a real
  profiler (`cProfile`, `profiling.sampling` / `profiling.tracing` in Python
  3.15+, `py-spy`, `node --cpu-prof`, `perf`) in a separate unmeasured run and
  map hot spots to source; refute the reporter's suspect if the profile points
  elsewhere. Read `references/profiling-and-memory.md` for peak memory/RSS,
  I/O or SQL waits (where CPU profilers mislead), compiled/JIT microbenchmarks,
  or multi-round hillclimbing.
- **Change the profiled limiter, re-profile once, and prove behavior parity.**
  Fix what actually dominates time or memory (wasted/repeated work, allocations,
  waits, concurrency, or algorithm), then **re-profile once on the real
  workload** before stopping—secondary limiters often stay hidden behind the
  first bottleneck. Compare new vs. old outputs on identical inputs (byte for
  byte for data); faster code that changes semantics is a regression.
- **Measure alternating repeated runs and sanity-check the math.**
  - Run both sides multiple times (≥5 alternating pairs for close calls) and
    report **median and range**; a delta smaller than run-to-run spread is no
    measured difference.
  - **Name what bounds it** (core, lock, I/O, algorithm, harness) and check
    **Amdahl's law** (removing 10% of runtime yields at most ~11% speedup; a
    larger speedup means the benchmark is flawed).
  - **Verify work actually succeeded** (errors and unconsumed lazy iterators are
    fast) and test **>1 input size** when comparing implementations.
  - **One run is an anecdote:** do not "optimize" an irreproducible single-run
    CI alert or a no-op change (rename/comment)—re-measure both versions on one
    quiet machine and report `no measurable difference` when appropriate.

## Reporting

Lead with a clear verdict (`faster` | `slower` | `no measurable difference` |
`inconclusive`—use `inconclusive` when the limiter is unnamed, behavior was not
checked, host contention occurred, or spread swallows the delta) and include:
before→after median & range (with unit, runs/side, and input size), the named
limiter + profile/counter evidence, how output equivalence was verified, and
explicit `Not measured` gaps (production data, concurrency, other hardware).

## Gotchas

- Profilers add overhead and distort small functions: profile to locate the
  hot spot, then time without the profiler.
- Separate cold (imports, JIT warmup, cold cache) and warm runs when users see
  both; `timeit` on tiny inputs hides real-size scaling.
- Faster code that alters ordering, rounding, or error handling breaks callers;
  check callers before switching.
- Memory spikes vanish before exit: measure peak allocations and process RSS,
  not end-of-run memory. When wall time dwarfs CPU time, inspect I/O or query
  waits rather than CPU frames.

## References

Skip references that do not apply to the current task.

- `references/profiling-and-memory.md` — read when measuring peak memory or
  allocations, database/I/O waits, compiled/JIT microbenchmarks (DCE, warmup,
  `benchstat`), or running a multi-round hillclimbing loop against a target
  metric. Skip for straightforward one-shot in-process CPU profiling.
- `references/sources.md` — measurement guidance and tool docs this skill
  follows.
- `assets/agents-snippet.md` — copy into the project's agent instruction file
  for always-on performance defaults.
