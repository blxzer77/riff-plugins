# Auditing and pruning existing instruction prose

Contents: [1. Inventory and classify](#1-inventory-and-classify) · [2. Enforce first and delete dead prose](#2-enforce-first-and-delete-dead-prose) · [3. Blinded ablation on surviving prose](#3-blinded-ablation-on-surviving-prose) · [4. Prune by the rule and encode failures](#4-prune-by-the-rule-and-encode-failures)

Use this workflow when trimming a skill, shrinking always-on project instructions, or
auditing whether existing agent-facing Markdown still earns its context cost. Skip
this reference when drafting a brand-new skill from scratch.

## 1. Inventory and classify

1. List every agent-facing instruction file in scope (always-on root instruction files,
   path-scoped rules, installed skills, and architecture notes read by agents). For
   multi-file audits, record each file's byte size and total bytes before and after
   edits.
2. Classify each **individual claim** (not just whole files) into one of three bins:
   - **Restates code or existing checks** — already expressed by types, build scripts,
     linters, or CI gates.
   - **Mechanically enforceable** — a deterministic rule a type, schema, lint rule,
     validator script, or test can catch.
   - **Irreducible judgment or policy guardrail** — taste, trade-off framing, or an
     operational/security boundary that code in scope cannot enforce today.

## 2. Enforce first and delete dead prose

Always replace prose with a working mechanism before running any ablation.

1. **Delete restatements.** Remove claims that merely echo code, types, package
   scripts, or checks that already run.
2. **Encode enforceable rules, verify failure, then delete the prose.** Turn each
   mechanically enforceable claim into a type, typed API, lint rule (whose error
   message names the replacement), validator check, or regression test. Prove each
   new check fails on a real violation first, then **delete the replaced prose
   completely** — never keep duplicate prose beside an active check.
3. **Protect unencoded operational guardrails.** Never delete a runtime, safety, or
   authorization rule on the strength of a speculative sketch for code you did not
   inspect or verify. Keep concise guardrails until enforcing code exists and passes.
4. **Keep always-on files minimal.** Shrink always-on root instruction files to the
   concise rules every session needs; move task-specific guidance into on-demand
   skills or conditional references.

**Stop early when done.** If zero prose survives Step 2, or if a single short file
retains only concise unencodable operational or security guardrails, stop here and
report concisely without running an ablation or byte-count ceremony. If the user
asked only for an audit across multiple files, end with a short pointer to Step 3 for
the surviving prose rather than padding the reply with an unrun plan.

## 3. Blinded ablation on surviving prose

Run this step only when non-trivial judgment prose survives Step 2 and needs evidence
to keep its place. Use the project's confined evaluation harness (or the `evaluating-skills`
workflow) rather than ad-hoc host runs.

1. **Pick tasks and preregister the prune rule.** Choose 1–3 representative real tasks
   with objective mechanical checks (plus a negative-control task if bloat or
   over-triggering is a risk). Freeze the keep/drop threshold before running (for
   example, drop the larger instruction set unless it improves pass rate without probe
   regressions or excess truncation).
2. **Run isolated 3-arm replicates (`k >= 2`, prefer `k = 3`).** Start each arm from
   clean commits that differ only in the instruction text under test:
   - **Arm A (Full)**: current always-on instructions and skills.
   - **Arm B (Domain-only)**: minimal root instructions plus only the domain-specific
     text under test.
   - **Arm C (Minimal)**: minimal root instructions only, with zero extra skills or
     docs.
3. **Confine execution.** Run every arm in a fresh isolated sandbox (OS namespace
   confinement, container, or VM) that masks host homes, unrelated repositories, and
   sibling arms. Never run automated ablations unconfined where an agent can read
   global configs or other branches.
4. **Audit transcripts and grade blinded artifacts.** Check every raw transcript for
   actual file opens (separating files actually opened from text merely present in the
   system prompt) and zero cross-arm or host contamination. Grade stripped diffs and
   artifacts with deterministic probes first; if subjective judgment is required, use
   a blinded cross-family reviewer with swapped-order passes and verbosity-bias checks.

## 4. Prune by the rule and encode failures

1. Report the scorecard across Arms A, B, and C: pass rates (`pass@1`, `pass^k`),
   responsive task count (`r/n`), stop-reason mix (`completed`, `timeout`,
   `context_limit`, `turn_limit`), cost/latency deltas, and byte sizes before/after.
2. List every doc or skill that was never opened, every leak or contamination defect,
   and every case where extra text helped, hurt, or pushed runs into context/turn caps.
3. Delete every rule, doc, or skill that misses the preregistered prune bar; do not
   rationalize keeping prose that failed its own test.
4. Convert recurring failure modes observed across replicates into tests, types, or
   lint checks instead of adding new prose.
