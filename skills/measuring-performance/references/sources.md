# Sources

pstack (`cursor/plugins`, MIT) prompted the skill; its checklist is rewritten here
and checked against the sources below. Re-verified on 2026-12-04.

| Source | What this skill takes from it |
|---|---|
| Brendan Gregg, "Active Benchmarking" and *Systems Performance* (2nd ed., 2020) | Find what limits a benchmark while it runs; a number without its limiter is not understood |
| Gene Amdahl, "Validity of the single processor approach to achieving large scale computing capabilities" (1967) | Speedup is bounded by the share of time the improved part takes |
| Python 3.15 documentation, `timeit`, `profiling`, and `tracemalloc` | Profilers give an execution profile, "not for benchmarking purposes" (time with `timeit`); 3.15 adds `profiling.sampling` and `profiling.tracing`; `tracemalloc` reports Python heap `get_traced_memory()` current/peak, `reset_peak()`, and per-line snapshots |
| Go `testing` package (`testing.B.Loop`, `-benchmem`, `-memprofile`) and `golang.org/x/perf/cmd/benchstat` | `for b.Loop()` manages the timer and keeps loop-body arguments/results alive against DCE; `-benchmem` reports `B/op` and `allocs/op` (excluding cgo); `benchstat` compares repeated runs (`-count=10`) with medians and significance |
| Rust `std::hint::black_box` documentation | Best-effort barrier against dead-code elimination and constant folding in benchmarks |
| Node.js CLI documentation (`--cpu-prof`, `--heap-prof`) | Built-in V8 CPU and heap profilers (`--heap-prof` stable since Node 20.16 / 22.4) |
| SQLite `EXPLAIN QUERY PLAN` and PostgreSQL `Using EXPLAIN` documentation | Reading scan/index/temp-B-tree plans, `EXPLAIN ANALYZE` actual rows/buffers, wrapping mutating queries in `BEGIN ... ROLLBACK`, and not extrapolating from tiny tables |
| pstack `skills/benchmark-checklist/SKILL.md`, `skills/principle-explain-the-number/SKILL.md` (`cursor/plugins` `bf0c7cd`, MIT) | Write the claim first; "why not double?"; check limits, errors, repeatability (alternate sides, median and range) and that the work happened; verdicts include "no measurable difference" and "inconclusive" |
| pstack `playbooks/perf-issue.md` and `playbooks/hillclimb.md` (`cursor/plugins` `aa9d1df`, MIT; read 2026-12-21) | Cheapest-first optimization ladder (don't do it -> cache -> do less -> defer -> background -> concurrent -> cheaper); one-change-one-measurement hillclimbing loop with plateau category-switching and simplicity tie-breakers |

URLs:

- https://www.brendangregg.com/activebenchmarking.html
- https://www.brendangregg.com/systems-performance-2nd-edition-book.html
- https://docs.python.org/3/library/timeit.html
- https://docs.python.org/3/library/profiling.html
- https://docs.python.org/3/library/tracemalloc.html
- https://pkg.go.dev/golang.org/x/perf/cmd/benchstat
- https://doc.rust-lang.org/std/hint/fn.black_box.html
- https://nodejs.org/api/cli.html
- https://www.sqlite.org/eqp.html
- https://www.postgresql.org/docs/current/using-explain.html
- https://github.com/cursor/plugins/tree/main/pstack
