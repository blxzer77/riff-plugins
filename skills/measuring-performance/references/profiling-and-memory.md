# Profiling memory, waits, and compiled microbenchmarks

Read this reference only when the workload involves peak memory or allocation bloat,
database/I/O/lock waits (where CPU profilers mislead), or compiled/JIT
microbenchmarks. Verified on 2026-12-04.

## Memory and allocations

Temporary buffers are often freed before a function returns, leaving end-of-run
memory small even when the process spiked to gigabytes mid-run. Always measure
**peak** usage and attribute it to allocation sites before editing.

- **Python**: use `tracemalloc` (`python -X tracemalloc=10` or
  `tracemalloc.start(10)`) to capture peak Python heap allocations with
  `tracemalloc.get_traced_memory()` (call `tracemalloc.reset_peak()` before the
  target phase) and rank allocation sites with
  `snapshot.statistics('lineno')` or a diff between two snapshots. `tracemalloc`
  tracks only Python-managed blocks and misses C extensions, buffers, and mmap;
  pair it with OS peak RSS (`/usr/bin/time -v` on Linux or `/usr/bin/time -l` on
  macOS for "Maximum resident set size", or
  `resource.getrusage(resource.RUSAGE_SELF).ru_maxrss` in a fresh subprocess —
  KiB on Linux, bytes on macOS).
- **Go**: run `go test -bench=. -benchmem` to inspect `B/op` and `allocs/op`
  (excludes C/cgo `malloc`), and capture allocation profiles with
  `-memprofile=mem.out` (add `-memprofilerate=1` to record every allocation when
  hunting small hot allocations), then inspect with `go tool pprof`.
- **Node.js**: capture V8 allocation profiles with `node --heap-prof` (stable in
  Node 20.16+ / 22.4+; use `--heap-prof-dir` / `--heap-prof-name` to place the
  file) and CPU profiles with `node --cpu-prof`.
- **Scaling check**: measure peak memory at two or more input sizes (for example
  `N` and `4N`). Streaming work stays roughly flat (`O(1)` or `O(keys)`); full
  materialization grows linearly with input size.

## I/O, locks, and database queries

CPU-time profilers miss time spent blocked on disk, network, locks, or database
round trips.

- **Check wall vs. CPU time first**: compare elapsed wall time against `user + sys`
  CPU time (`/usr/bin/time -v` on Linux, `-l` on macOS, or `time.perf_counter()`
  vs. `time.process_time()`).
  If wall time dwarfs CPU time, profile waits (wall-clock sampling or boundary
  timers) rather than CPU frames.
- **Count queries before tuning one**: wrap or trace the database driver to count
  queries executed per request or batch. Replacing `N + 1` round trips with a
  single join or grouped query beats micro-optimizing any single statement.
- **Inspect the real query plan on realistic row counts**:
  - **SQLite**: run `EXPLAIN QUERY PLAN <sql>` to spot full table scans (`SCAN`)
    and temporary B-trees (`USE TEMP B-TREE`) vs. index lookups (`SEARCH ... USING
    INDEX`).
  - **PostgreSQL**: run `EXPLAIN (ANALYZE, BUFFERS) <sql>` to compare estimated
    vs. actual rows, loops, and buffer reads/hits. Because `EXPLAIN ANALYZE`
    executes the statement, wrap `INSERT`/`UPDATE`/`DELETE` in `BEGIN; EXPLAIN
    ANALYZE ...; ROLLBACK;`. Remember that `EXPLAIN ANALYZE` omits client network
    transfer and result formatting (unless `SERIALIZE` is added on PostgreSQL 17+)
    and that tiny one-page test tables almost always choose sequential scans
    regardless of indexes.

## Compiled and JIT microbenchmarks

Optimizing compilers and JITs routinely erase work a microbenchmark does not consume.

- **Dead-code elimination (DCE) and constant folding**:
  - **Go**: on Go 1.24+, prefer `for b.Loop() { ... }` — it starts and stops the
    timer automatically around the loop (excluding setup and cleanup) and keeps
    arguments, results, and assignments syntactically inside the loop body alive
    against compiler elimination. On older Go, hoist setup before
    `b.ResetTimer()` and accumulate results into a package-level sink variable.
    If a benchmark reports sub-nanosecond time (`~0.2–0.3 ns/op` on a non-trivial
    function), inspect the compiled assembly (`go test -gcflags="-S" -c -o
    /dev/null`) to verify the call was not eliminated.
  - **Rust**: wrap both inputs (pass large structs by `&T`/`&mut T` to avoid
    benchmarking extra copies) and return values in `std::hint::black_box`.
    `black_box` is best-effort rather than an absolute guarantee, so check
    implausibly tiny timings against generated assembly.
- **Statistical comparison**: collect repeated samples on the same machine (for
  Go, `go test -bench=. -benchmem -count=10` for each side) and compare with
  `benchstat` (median, confidence interval, and significance) instead of eyeballing
  one run.
- **JIT warmup and shape diversity**: in JS/JVM runtimes, separate warmup from
  timed iterations (or report cold and warm separately), and exercise the object
  shapes and data distributions the callers actually pass rather than a single
  constant monomorphic input.
