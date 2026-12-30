# Isolation, multi-writer integration, and aggregation

Read this when running multi-writer parallel worktrees, checking git branches or
patches for pairwise conflicts, bounding parallel builds/RAM, or handling worker
timeouts and dropouts. Skip for simple read-only folder sweeps. Verified on
2026-12-30.

## Multi-writer worktrees and Brownian-ratchet integration

- **Freeze shared interfaces first.** Before spawning concurrent writers, commit
  or lock shared types, schemas, API signatures, and file-ownership boundaries so
  parallel slices build against one stable contract.
- **One worktree and disjoint contract per writer.** Give every writer its own
  branch/worktree (`git worktree add`) and non-overlapping
  `.riff/task-contract.toml` `allowed_globs`. For read-only branch checks, prefer
  detached throwaway worktrees (`git worktree add --detach <tmp> <branch>`) and
  remove them afterward (`git worktree remove <tmp>`).
- **Check passing slices together before landing.** Per-slice `PASS` on base
  proves only single-slice health:
  - Run `git merge-tree --write-tree <branchA> <branchB>` (Git 2.38+; exits `1`
    with conflicting paths without touching the working tree). On older Git,
    test-merge in a throwaway detached worktree and delete it afterward.
  - Watch for non-textual collisions too: duplicate migration sequence numbers,
    ADR numbers, or port allocations across sibling worktrees.
- **Brownian-ratchet sequential rebase + post-merge verify.** Land passing
  worktrees one at a time onto the integration branch: merge/fast-forward slice 1,
  verify, rebase slice 2 onto the new head, resolve any conflict cleanly, and
  re-run full verification (`riff verify run --tier full` and
  `riff contract check`, or the full suite) on the combined tree before marking
  the integration done.
- **Verifier-fix anti-silent-park handshake.** When a verifier returns `ISSUES`
  for a slice, route the concrete failing evidence back to the owning writer;
  require explicit acknowledgement, a committed fix, and a fresh re-verify until
  `PASS` or explicit `BLOCKED` escalation.
- **Leave the main checkout clean.** Remove temporary worktrees and verify
  `git status --porcelain` shows zero leaked scratch edits.

## Host heavy-build caps, isolated resources, and fair races

- **Serialize heavy builds and honor host RAM.** Cap simultaneous compilers,
  heavy test suites, containers, and browser instances. In `.riff/verify.toml`,
  tag resource-heavy probes `heavy = true` and set `min_free_mem_gb` so
  concurrent worktrees serialize via `$RIFF_HOME/state/heavy-job.lock` instead of
  thrashing or OOMing the host.
- **Isolate runtime state per worker.** Give concurrent workers separate `TMPDIR`,
  scratch data dirs, build caches (where unsafe to share), and ephemeral loopback
  ports.
- **Keep races method-identical.** Run every competing candidate on a clean copy
  with identical inputs/repetitions; run timed benchmarks sequentially so
  candidates do not contend for CPU/cache. Report every candidate's correctness
  and timing before applying the pre-declared selection rule.

## Chunked resumable slices, timeouts, and BLOCKED hygiene

- **Chunk large sweeps with resumable outputs.** Split broad audits (many repos,
  packages, or files) into bounded chunks that persist per-slice verdict files so
  transport drops or context limits resume from unfinished slices rather than
  restarting from zero.
- **Bound every worker with a timeout.** A hung worker times out as `BLOCKED` /
  `TIMEOUT` rather than stalling the fleet.
- **Retry once, then record a gap.** Retry a dropped or evidence-missing slice
  once with exact inputs; on a second miss, proceed with N-1 and list it under
  `Gaps:`. Keep `PASS`, `ISSUES`, and `BLOCKED` strictly separate.
