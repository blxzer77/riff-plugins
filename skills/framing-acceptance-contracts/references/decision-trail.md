# Decision trails, unattended runs, and safe handoffs

Contents: [Long-running execution loop](#long-running-execution-loop) · [Append-only TSV decision trail](#append-only-tsv-decision-trail) · [Transcript audit and Attention review](#transcript-audit-and-attention-review) · [Safe pause and cold-start pickup](#safe-pause-and-cold-start-pickup)

Read this reference for multi-phase, long-running, or unattended work that a human
will review after stepping away, or when pausing/resuming an in-flight branch. Skip
it for short single-session tasks. Verified on 2026-12-21.

## Long-running execution loop

When no narrower workflow fits an ambitious migration or multi-part change, design
the phase list before writing production code:

1. **Frame the predicate and rigor.** State done as a falsifiable predicate,
   quantify scope and known blockers, and scale rigor to blast radius (one-way doors
   get extra checks and prototypes; reversible steps stay light).
2. **Sequence riskiest-unknown-first.** Build the verification harness and capture
   the pre-change baseline before editing production code so every check reads as
   old value vs. new value.
3. **Run atomic verifiable units.** Treat each unit as a small experiment: state the
   hypothesis, make the smallest change, run the check on the real artifact, commit
   if it advanced, revert in full if it did not. Never keep "might help" tweaks.
4. **Log each checkpoint as it lands.** Record decisions during execution rather than
   reconstructing the story from memory at the end.

## Append-only TSV decision trail

Keep one canonical TSV file (default `decisions.tsv` in the working directory,
uncommitted unless the work is ambitious enough that reviewers need the trail in the
PR) with six single-line columns:

```text
ts	phase	decision	why	evidence	result
```

- **ts**: UTC ISO-8601 timestamp.
- **phase**: phase or workstream name (reserve `start` strictly for multi-run
  continuation markers).
- **decision**: concrete choice or action in one plain sentence.
- **why**: plain reason (no jargon tags).
- **evidence**: verifiable pointer only (`commit SHA`, `file:line`, PR/issue id, or
  artifact/log path) — never a paragraph.
- **result**: outcome or predicate state (`tests green`, `reverted`, `INCONCLUSIVE`,
  `open`).

Use the bundled `log_decision.py` script named in `SKILL.md` to append rows safely: it
writes the header on first use, stamps `ts`, strips stray tabs/newlines, and escapes
leading `=`, `+`, `-`, or `@` characters against spreadsheet formula injection.

- **Log decision points, not noise:** record forks chosen, verified units, pivots or
  reverts with their triggers, gate fixes, and blockers.
- **Append-only:** never edit or delete prior rows. Supersede a wrong call or error
  by appending a new row pointing to what actually happened.
- **Multi-run boundary:** when a new session or replacement agent continues an
  existing log, append a `start` row first (using `--start-run <run-id>`) capturing
  the timestamp range written by prior runs.

## Transcript audit and Attention review

Before handing back an unattended or multi-phase run:

1. **Audit the log against the real run history.** Walk every row written in this
   run and confirm it maps to a real action, every evidence pointer resolves and
   supports the claim, and every pivot or abandoned approach is logged. Append
   superseding rows for any gap or inaccuracy without editing history.
2. **Independent review (`Attention` section).** Where another independent reviewer
   or model family is available, have it scan the decision trail and transcript for
   weak evidence, skipped checks, scope creep, or risky hindsight choices — do not
   rely on self-review alone. End the final report with an `Attention:` section
   naming the reviewer (or noting single-reviewer limits) and concrete row pointers
   (`No flags` is valid).

## Safe pause and cold-start pickup

**Pausing mid-run (only when asked to pause or hitting a hard stop):**

1. Finish the current atomic unit or back out cleanly; start nothing new and cancel
   nested workers.
2. Take no irreversible action (no force-push, deploy, or new PR).
3. Save uncommitted work as a clear `wip:` commit on the working branch (explicitly
   noting in the commit body if checks are red).
4. Write a concise off-context resume note (intent, verified progress, git state,
   next step, key files/gotchas, and pointer to the decision trail if present).

**Picking up a prior session:**

1. Read the prior trail, git log, and diff against base as authoritative input;
   resist re-deriving or re-running completed work from scratch.
2. Diff completed items against the plan, name the exact resume point, and continue
   from there.
3. Still verify final inherited claims against the original acceptance criteria on
   the real artifact before declaring done — a prior self-report is not proof.
