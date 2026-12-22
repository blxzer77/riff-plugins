---
name: explaining-codebases
description: Explains how code works, where it belongs, and why choices exist via source, git history, and staged diagrams. Use when asking how/why code works or where logic should live. Not for reviewing-code.
license: Apache-2.0
metadata:
  verified-on: "2026-12-21"
---

# Explaining codebases

Explain what a subsystem or change is, how it runs, and why it is built that way
so a colleague walks away with a reliable mental model. Reading a laundry list of
functions is reference, not explanation; guessing motivation from current code
invents history. This workflow is read-only — do not modify repository files unless
the user separately asks for changes.

## Workflow

- [ ] **Decide what the reader needs to walk away knowing.** Infer the goal from the
      question (onboarding, preparing a change, placement/ownership, understanding a
      weird threshold or regression) and put depth where the question is. Skip basics
      the reader plainly already knows. If scope is ambiguous, state your
      interpretation and explore so the reader can redirect.
- [ ] **Separate *how* (from code) from *why* (from the record).**
      - **How it works:** trace real entry points, runtime flow, data shapes, and
        module ownership directly in source (`file:line`). Walk a concrete path
        through the system rather than enumerating symbols.
      - **Why it is built that way:** answer from the historical record, not by
        guessing from current code. Read introducing commits, subsequent edits, PR
        or issue references, and ADRs (`git log -S`, `git log -L`, `git show`).
        Cite what the authors actually wrote, **mark your own inferences explicitly
        as inferences**, and state plainly what the record does not answer. Read
        `references/archaeology-and-diagrams.md` when doing git/history archaeology
        or explaining a multi-component flow (3+ moving parts); skip it for a simple
        single-function walkthrough.
- [ ] **Lead with a plain definition, then ground it here.** Name the mechanism in
      plain engineering words first ("what it is in general"), tie it immediately to
      this codebase ("here we use it to…"), and trace the concrete mechanism step by
      step. Keep one consistent name per concept.
- [ ] **Build diagrams step by step for 3+ moving parts.** When a flow has three or
      more collaborating parts, do **not** drop one crowded all-at-once diagram.
      Draw a short sequence of 2–4 Mermaid diagrams where each diagram redraws the
      previous one and adds a single part or edge (for example: A → B; then
      A → B → C; then add the retry/failure edge) so the reader watches the system
      assemble. Skip diagrams when one short sentence makes a simple point clearer.
- [ ] **Deliver the explanation directly — no theater.** Start with the smallest
      complete answer first, then layer runtime flow, historical rationale,
      ownership/placement (if asked), and concrete gotchas. In one-shot replies,
      list 2–3 natural follow-up threads at the end.

## Gotchas

- Never fabricate a "why" when commit messages, PRs, and ADRs are silent. Saying
  "the commit introducing `JITTER_PCT = 0.25` gives no rationale; likely to spread
  retry spikes (inference)" is accurate; asserting the guess as historical fact
  corrupts the reader's mental model.
- Do not print framing labels ("the one insight to hold onto", "at its core",
  "here is the tricky part") or fake interactive pauses/quizzes ("Pause here and
  check…"). State the concrete mechanism plainly.
- Listing every file and function in a directory does not teach how the system
  works; trace one real request or state transition end to end instead.
- If the user asks "where should this live?" or "which package owns this?", anchor
  the answer in existing ownership boundaries and call paths (`file:line`), naming
  the trade-offs rather than stating preference as rule.
- Do not turn an explanation request into a diff review or refactor; if the user
  wants merge-safety defects checked, use `reviewing-code`.

## References

- `references/archaeology-and-diagrams.md` — read when running git/commit
  archaeology (`why` questions), building staged multi-part Mermaid diagrams (3+
  moving parts), or answering placement/ownership questions; skip for a brief
  single-function explanation.
- `references/sources.md` — the sources this skill follows.
