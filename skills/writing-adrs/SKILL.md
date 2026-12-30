---
name: writing-adrs
description: Writes, updates, and supersedes ADRs. Use when writing, backfilling, or updating ADRs or recording costly-to-reverse architecture choices. Not for design docs, task logs, READMEs, or minor edits.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Writing ADRs

An ADR lets a future reader — human or agent — tell *why* the system is the way
it is and when that reason stops holding. Write one for choices that are costly
to reverse (datastores, frameworks, services, module/API boundaries, data
formats, cross-cutting auth/error/state approaches, or deliberate deviations);
skip it for trivial, easily reversible changes or routine minor upgrades.

## Workflow

- [ ] **Match the existing ADR set first.** Search `docs/adr/`, `doc/adr/`,
      `docs/decisions/`, `adr/`, or files containing `## Decision`. If any ADRs
      exist, copy the most recent one's structure **strictly**: same directory,
      numbering, filename pattern (`NNNN-kebab-title.md`), metadata style
      (bullet fields vs. frontmatter), language, and **exact `## ` headings**.
      Place options, drivers, and costs inside those existing headings — **do
      not** add extra sections such as `## Options Considered` when the existing
      ADRs use only `## Context`, `## Decision`, and `## Consequences`. Use
      `docs/adr/` and `assets/adr-template.md` only when the repo has no ADRs.
- [ ] **Read related ADRs.** If this replaces an older accepted decision, leave
      the old ADR's decision text intact, update its status to `superseded by
      NNNN` with a link, link back from the new ADR, and update both the new
      entry and the superseded ADR's status in the directory index (`README.md`)
      if one exists.
- [ ] **Ground options in real facts.** List at least two real options (not
      strawmen; "do nothing" counts only when viable) and why each loser lost.
      For options depending on current versions, EOL dates, or maintenance
      status, check official sources rather than memory (use
      `selecting-technologies` when available).
- [ ] **Set status honestly.** Use `proposed` unless the user has already agreed
      to the decision or asked you to record an adopted choice, then `accepted`.
      An architectural choice you made yourself while implementing other work
      starts as `proposed` until the user accepts the change.
- [ ] **Write short, factual, balanced prose (1–2 pages max).**
      - **Context**: neutral facts and quality attributes at stake; never pitch
        the winner here.
      - **Decision**: state "We will …" and *why*, tied to project constraints
        and drivers — not just a repeat of the title.
      - **Consequences**: include at least one concrete negative cost and who
        pays it (users, operators, maintainers, callers), plus follow-up work.
      - **Confirmation** (when the local template includes it or for new logs):
        how compliance is checked (test, lint/boundary rule, or "not automated").
- [ ] **Keep one decision per ADR.** If a write-up decides two independent
      things, split it. For small significant choices or backfills, a Y-statement
      inside the Decision section is enough:
      > In the context of \<situation\>, facing \<concern\>, we decided for
      > \<option\> and against \<other options\>, to achieve \<quality\>,
      > accepting \<downside\>.

## Gotchas

- **Consistency beats a better template.** A new ADR that introduces extra
  headings (`## Options Considered`, `## Drivers`) breaks scannability across
  the set; fold those points into the existing headings instead.
- **Never edit an accepted decision in place.** Typos and status/supersession
  links are fine; changed decisions get a new ADR so history stays intact.
- **No sales pitches.** An ADR without concrete downsides loses credibility the
  first time a cost appears. Every claim should survive "how do you know?".
- **Backfilling past decisions:** date it today, set status to `accepted` (since
  the system already runs on it) while stating explicitly that it backfills an
  existing choice rather than a new decision made today, reconstruct rationale
  from code/commits/issues, and mark uncertain reasons explicitly rather than
  inventing them.
- **Making ADRs habitual:** when a project has no ADRs yet and wants ongoing
  implicit capture during architecture work, offer `assets/agents-snippet.md`
  for the project's agent instructions file.
- **Promoting `.riff/decisions.tsv` and concurrent worktrees:** promote only
  durable, costly-to-reverse entries from git-ignored `.riff/decisions.tsv`
  into tracked ADRs (leave ephemeral task choices in the TSV). Across
  concurrent branches or worktrees, reserve the next ADR number against the
  target integration branch right before landing (or hold a `NNNN` placeholder
  until merge) so parallel branches do not collide on the same number.

## Files

- `assets/adr-template.md` — default MADR-based template; use only when the
  repository has no existing ADRs.
- `assets/agents-snippet.md` — always-on project rule so everyday architecture
  changes leave ADRs automatically.
- `references/sources.md` — primary ADR guidance this skill follows.
