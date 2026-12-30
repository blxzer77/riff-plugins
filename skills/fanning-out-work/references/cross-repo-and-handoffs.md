# Cross-repo cutovers, checkpoint ledgers, and secret-free handoffs

Read this when coordinating changes across dependent repositories
(`sdk -> kits -> app`), persisting crash/compaction resume ledgers for long
fan-outs, or delegating `.env`/secret setup across sessions. Skip for single-repo
read-only sweeps. Verified on 2026-12-30.

## Cross-repo dependency cutovers (`sdk -> kits -> app`)

- **Cut over strictly in topological dependency order.** Land and verify the
  upstream library/SDK first (`sdk`), then intermediate adapters/packages
  (`kits`), then leaf applications (`app`). Never merge a downstream consumer
  against an unlanded or floating upstream SHA.
- **Pin exact upstream revisions during integration.** While testing cross-repo
  slices before publishing, point downstream manifests at explicit local path or
  commit overrides inside isolated worktrees; before landing any downstream PR,
  replace temporary path overrides with the published version or pinned commit
  SHA and re-run full verification (`riff verify run --tier full`).
- **Propagate breaking contract changes explicitly.** Include the exact upstream
  commit SHA, changed API surface, and migration note in every downstream
  worker's brief so consumers never guess against stale docs.

## Crash and compaction checkpoint ledgers

- **Persist orchestrator state outside chat context.** Long multi-worker runs
  survive crashes, transport drops, and context compaction only when progress
  lives on disk (e.g., git-ignored `.riff/decisions.tsv` or a per-run ledger
  recording slice name, owner, branch/worktree path, commit SHA, verdict, and
  next integration step).
- **Record atomic transitions only.** Update the ledger when a slice is assigned,
  verified (`PASS` with SHA), rebased/merged, or escalated (`BLOCKED`).
- **Resume from disk truth, not memory.** After compaction or restart, inspect
  the ledger plus live `git worktree list` / `git log` to resume strictly from
  remaining slices without re-running already-merged work.

## Secret-free `.env` path handoffs

- **Never copy or echo secret values in briefs or boards.** Do not inspect
  (`ls`, `stat`, `cat`, `head`), read, print, or paste credentials, tokens, or
  `.env` contents into worker briefs, logs, or shared message boards.
- **Delegate by path and key names only.** When a worker worktree or new
  environment needs populated secrets, pass only the required variable names (no
  values), source path (if known), and destination `.env` path to an authorized
  session or workflow step to copy/populate directly by path, then verify
  readiness through a live non-secret health/auth check.
