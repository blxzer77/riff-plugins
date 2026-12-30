# Decision trails and safe handoffs

Read this only for multi-phase, long-running, or unattended runs, or when pausing
or resuming an in-flight branch. Skip for short single-session tasks. Verified on
2026-12-30.

## Append-only TSV decision trail (`.riff/decisions.tsv`)

Keep one git-ignored, worktree-local TSV at `.riff/decisions.tsv` with six
single-line columns:

```text
ts	phase	decision	why	evidence	result
```

- **Columns:** UTC ISO-8601 `ts`; workstream `phase` (`start` reserved for
  `--start-run`); one-sentence `decision`; plain `why`; verifiable `evidence`
  pointer (`commit SHA`, `file:line`, PR/issue id, or log path); concise `result`
  (`tests green`, `reverted`, `INCONCLUSIVE`, `open`).
- **Use the bundled `log_decision.py` script named in `SKILL.md`** to append
  rows: it writes headers once, stamps `ts`, strips tabs/newlines, and escapes
  leading `=`, `+`, `-`, `@` against formula injection.
- **Log signal, never noise:** record non-obvious forks, verified phase
  checkpoints, pivots/reverts with triggers, and blockers. Never edit or delete
  prior rows—append a superseding row instead.
- **Multi-run boundaries:** when resuming an existing trail in a new session,
  append a `start` marker first (`log_decision.py .riff/decisions.tsv --start-run <run-id>`).

## Execution & audit invariants

- **Riskiest unknown first:** capture the pre-change baseline before editing,
  land atomic verifiable units, and revert failed experiments in full instead of
  keeping "might help" tweaks.
- **Audit before handoff:** confirm every row in this run maps to a real action
  and resolvable evidence pointer; append superseding rows for gaps. Where an
  independent reviewer is available, have it inspect the trail for weak evidence
  or scope drift and summarize concrete pointers (or `No flags`).

## Safe pause and cold-start pickup

- **Pausing mid-run:** finish or cleanly revert the current atomic unit, cancel
  nested workers, take no irreversible action (no force-push, deploy, or new PR),
  save work as a `wip:` commit (noting in the body if checks are red), and leave
  a concise resume note (intent, verified progress, git state, next step, and
  `.riff/decisions.tsv` pointer).
- **Resuming a prior session:** treat prior commits, diff against base, and
  `.riff/decisions.tsv` as authoritative context instead of re-deriving completed
  work, name the exact resume point, and still verify final inherited claims
  against the acceptance criteria on the real artifact before declaring done.
