---
name: explaining-codebases
description: Explains how code works, module ownership, and git rationale from source and history. Use when onboarding, tracing a subsystem, checking 'why' in git, or mapping ownership. Not for reviewing-code.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Explaining codebases

Give the reader a reliable mental model of how a subsystem runs, who owns what,
and why it was built that way—without editing files or inventing history.

## Core invariants

- **Read-only exploration.** Do not edit repository files unless the user
  separately asks for code changes, and do not turn an explanation into a diff
  review (`reviewing-code`) or refactor.
- **Cite exact `file:line` for *how* it works.** Trace concrete entry points,
  runtime flow, state mutations, and module ownership in real source instead of
  dumping a directory symbol list. For placement questions ("where should X
  live?"), anchor recommendations in existing ownership seams and name concrete
  trade-offs.
- **Cite git history or ADRs for *why*—never invent rationale.** Answer
  motivation, threshold, and historical questions from `git log -S`,
  `git log -L`, `git show`, PR notes, or ADRs.
- **Label inferences explicitly.** Whenever the historical record is silent or
  ambiguous, state plainly what is unrecorded and tag any deduction explicitly as
  `inference`.
- **Keep output proportional to the question.** Lead with the direct answer,
  skip framing theater ("at its core", fake quiz pauses), and pick whatever
  format (short prose, table, or diagram) fits the question best.

## References

- `references/archaeology-and-diagrams.md` — read when doing git history
  archaeology (`why` questions), mapping multi-package ownership, or choosing
  optional diagrams for complex multi-part flows; skip for quick single-file
  walkthroughs.
- `references/sources.md` — the sources this skill follows.
