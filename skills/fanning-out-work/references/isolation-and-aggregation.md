# Isolation, pairwise checks, and aggregation for fan-out work

Read this when checking git branches, patches, or migrations for conflicts,
running parallel builds or services that can collide on resources, or handling
worker timeouts and dropouts. Skip it for simple read-only sweeps over
independent folders or small scripts. Verified on 2026-12-04.

## Isolating branches, patches, and pairwise interactions

- **Give every writable slice its own copy or worktree.** For git branches,
  prefer detached throwaway worktrees (`git worktree add --detach <tmp>
  <branch>`, removed afterward with `git worktree remove <tmp>`) rather than
  switching branches in the shared checkout. For patches or candidate
  implementations, copy the clean base tree into a separate directory per slice.
- **Check passing slices together, not only one by one.** Per-slice `PASS` on a
  clean base proves only that each change works alone. After per-slice verdicts,
  check whether passing changes conflict when combined:
  - For git branches, run `git merge-tree --write-tree <branchA> <branchB>`
    (Git 2.38+; performs a three-way merge without touching the index or
    working tree and exits `1` on conflict with conflicting filenames). On Git
    older than 2.38, check out `<branchA>` in a temporary detached worktree,
    run `git merge --no-commit --no-ff <branchB>`, inspect conflicts, and
    remove the temporary worktree with `git worktree remove --force <tmp>`
    (or `git merge --abort` first).
  - For patches or migrations, check overlapping files/lines or test combined
    application on a throwaway copy.
  Report every pairwise conflict explicitly alongside the per-slice table.
- **Verify the shared tree stayed clean.** Before reporting, confirm the
  original branch is active, no temporary worktrees or copies remain, and no
  slice edits leaked into the shared working tree.

## Parallel builds, ports, and fair races

- **Bound concurrency to host resources.** Cap simultaneous heavy workers
  (compilers, test suites, containers) to the host's CPU and memory budget so
  parallel runs do not exhaust RAM or distort timings.
- **Isolate shared runtime resources.** Give concurrent workers separate
  temporary directories (`TMPDIR`), build/cache directories, throwaway data
  paths, and free ephemeral loopback ports so slices never race on the same
  socket or file.
- **Keep races method-identical across every candidate.** Run all candidates on
  clean copies under the same input, repetition count, and environment, and run
  timed benchmarks sequentially rather than concurrently so candidates do not
  contend for CPU or cache. Do not skip measuring a candidate just because it
  looks slower or faster; report both correctness and timing (or why a
  candidate could not be timed) for every listed entry before applying the
  pre-declared selection rule.

## Timeouts, dropouts, and keeping BLOCKED separate

- **Put a timeout on every worker.** One hung check should time out and report
  as `BLOCKED` / `TIMEOUT` rather than stalling the entire sweep.
- **Retry once on incomplete output, then proceed with N-1.** If a worker drops
  out or returns a verdict missing required evidence, retry that slice once with
  exact inputs. On a second miss, keep the remaining results and list the slice
  under `Gaps:` — never drop it silently or infer a pass.
- **Never fold `BLOCKED` into `ISSUES` or `PASS`.** Keep three separate buckets
  in both the summary counts and the per-slice table: `PASS` (checked and
  green), `ISSUES` (checked and found concrete defects, listing every provable
  defect, not just the first), and `BLOCKED` (could not check due to a missing
  tool, credential, or timeout — goes in `Gaps:` with what it needs).
