# Isolating failures and bisecting regressions

Contents: [Automated `git bisect run`](#automated-git-bisect-run) · [Shrinking large inputs and isolating state](#shrinking-large-inputs-and-isolating-state) · [Runtime and trace forensics](#runtime-and-trace-forensics) · [Concurrency, timing, and Heisenbugs](#concurrency-timing-and-heisenbugs) · [Production-only or unreproducible failures](#production-only-or-unreproducible-failures)

Verified on 2026-12-30.

Use these techniques when reading the traceback and local code does not immediately
expose the faulty decision.

## Automated `git bisect run` (detached worktree)

When a known good commit exists and many commits sit between good and bad, let Git
binary-search the history instead of skimming diffs by hand (commands checked against
Git 2.43 and the `git-bisect` documentation on 2026-12-04):

- **Bisect in a temporary detached worktree** (`git worktree add --detach
  /tmp/bisect-wt HEAD`) instead of checking out historical commits in the main
  checkout, so uncommitted edits and concurrent agent sessions are never
  corrupted; remove it afterward with `git worktree remove /tmp/bisect-wt`.
- **Put the predicate script outside the repository** (for example in a temporary
  directory) so checkouts never overwrite, revert, or conflict with it.
- **Follow the `git bisect run` exit-code contract:**
  - `0` — commit is good.
  - `1` through `127` (except `125`) — commit is bad.
  - `125` — commit cannot be tested (broken build, syntax error, unrelated import
    failure) and should be skipped: `build_cmd || exit 125`.
  - `> 127` (or negative) — aborts bisection immediately.
- **Keep each step clean.** If the script builds artifacts or applies a temporary
  compatibility patch, restore the working tree before exiting so the next checkout
  succeeds.
- **Use `--first-parent` on noisy merge histories.** When merged branches contain
  unbuildable intermediate commits, `git bisect start --first-parent <bad> <good>`
  isolates the merge commit without false skips inside side branches.
- **Always inspect the blamed commit and clean up.** Run `git show <culprit>` to
  confirm the diff explains the mechanism (a commit can merely *expose* an older
  latent bug), then run `git bisect reset` and remove the temporary worktree.

```bash
git worktree add --detach /tmp/bisect-wt HEAD
(cd /tmp/bisect-wt && git bisect start HEAD v1.0.0 -- && git bisect run /tmp/bisect_check.sh && git bisect reset)
git worktree remove /tmp/bisect-wt
```

## Shrinking large inputs and isolating state

- **Binary-search the input (delta debugging).** When a huge file, config, or
  request sequence triggers a failure, split it in half and rerun until removing
  any remaining line or field makes the failure disappear. Keep the minimal
  reproducer as the regression test.
- **Diff the environment one variable at a time.** When a bug reproduces in CI or
  after an upgrade/restart but not in a clean unit test, inspect persisted state
  first: on-disk caches, lock files, database rows, schema versions, and serialized
  sessions. Then compare environment variables, `TZ`/locale, working directory,
  filesystem case sensitivity, and installed dependency versions.

## Runtime and trace forensics

When debugging a spinning process, memory leak, or an already-captured artifact
(CPU profile, heap snapshot, spindump, or trace archive), inspect the real signal
rather than theorizing from source alone:

- **Transform large captures into a queryable shape first.** Dump raw JSON profiles,
  traces, or heap snapshots into SQLite (one row per sample, frame, or retainer node)
  or summarize with a targeted script instead of reading megabytes into context.
- **Map hot frames and retainers back to source.** Walk the call tree to the hot
  path or trace the retainer chain from the leaked object to a GC root, and attribute
  it to `file:symbol:line`. A frame without symbol resolution is not yet a diagnosis;
  resolve symbols or state plainly that the artifact omits them.
- **Require paired captures for causal claims.** Diff a before-and-after capture when
  available; with only a single trace, report the finding as the strongest hypothesis
  the artifact supports rather than a confirmed root cause.
- **Check the historical record for surprising behavior.** When a failure looks like
  an intentional quirk, inspect the commits and PR discussions that introduced and
  changed those lines (`git log -S` / `git log -L`), separating cited record facts
  from your own inferences.

## Concurrency, timing, and Heisenbugs

- **Avoid tools that mask the timing.** Interactive breakpoints or verbose logging
  inside a hot loop often make races vanish. Prefer race detectors and sanitizers
  (`go test -race`, ThreadSanitizer, AddressSanitizer, or deterministic thread/task
  stress loops) and low-overhead structured logs tagged with thread/task/request ID
  and monotonic timestamps.
- **Separate shared-state leaks from data races.** Run the failing code twice in
  one process (or in reversed test order). If the second run fails deterministically
  on one thread, the cause is retained state (caches, globals, mutable defaults),
  not concurrency.

## Production-only or unreproducible failures

- **Verify the deployed version first.** Line numbers in a stack trace that do not
  match the repository mean the running artifact differs from `HEAD`; check the
  deployed commit or package version before debugging the wrong code.
- **Instrument instead of guessing.** When local reproduction fails after genuine
  attempts, do not ship a speculative fix. Report what you ruled out, the leading
  hypothesis, and add minimal redacted boundary diagnostics (correlation ID, input
  shape, state before and after the failing branch, exact exception type) that will
  confirm or refute it on the next occurrence.
