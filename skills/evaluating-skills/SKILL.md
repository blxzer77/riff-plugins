---
name: evaluating-skills
description: Evaluates and reviews Agent Skills via static review, trigger diagnosis, and benchmarks. Use when reviewing a SKILL.md, diagnosing bad triggers, or comparing skill versions. Not for writing skills.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Evaluating skills

A skill earns its resident prompt cost only if the same agent produces
measurably better work when the skill actually loads, and its description routes
it cleanly without polluting neighboring skills. Never treat an
installed-but-unloaded run (`not_treated`) as evidence about the skill body.
Evaluate cheapest layer first and stop once the question is answered.

## Unified evaluation layers (repo `eval_suite.py` L0–L3)

When working inside this repository, prefer the unified standard-library runner
`python3 -B scripts/eval_suite.py` (L0–L3) over ad hoc invocations; in other
repos, run the bundled `scripts/*.py` directly or follow `references/manual-evals.md`.

| Layer | Purpose | Entry point & guide |
|---|---|---|
| **L0: Static & fault-injection** | Spec/lint, manifest sync, check unit tests, harness fault injection | `scripts/validate.py --strict`, `references/static-review.md` |
| **L1: Routing & skill output** | Single-skill triggers (`train`/`validation`), full-suite routing matrix, paired `with_skill` vs `without_skill`/`old_skill` output evals | `eval_suite.py triggers\|routing\|skill`, `references/trigger-evals.md`, `references/output-evals.md` |
| **L2: OS-confined E2E workbenches** | Polyglot `bare` vs `riff` tasks (including dirty `wb2-*` workbenches) under `linux-unshare` confinement, graded by untouched external oracles (`pass@1`, `pass^k`, `strict_pass_all_k`) | `eval_suite.py workbench\|compare`, `references/comparator.md` |
| **L3: Production failure capture** | Harvest `riff insights` rework hotspots, failed `.riff/evidence/runs/` receipts, and production bad cases into redacted regression eval drafts | `riff insights`, `eval_suite.py capture-failure` |

## Core invariants

- **Start with static review before spending runs.** Read `SKILL.md`, bundled
  files, and `evals/<skill-name>/`, run the repo validator, and audit against
  `references/static-review.md` (flagging bloated descriptions `>200` chars and
  step choreography). Fix critical defects first.
- **Confine every live agent run.** Live adapters execute without permission
  prompts; run them under `--confinement unshare` (`linux-unshare` mount+PID
  isolation) or a container/VM so an agent cannot escape the sandbox or read
  expected outputs. If confinement is unavailable, state the risk upfront, use
  only trusted fixtures, and audit transcripts for escapes.
- **Keep routing, body effect, and infra failures separate.**
  - Ensure `evals/<skill-name>/evals.json` (≥3 realistic cases) and
    `evals/<skill-name>/trigger-queries.json` (balanced pos/neg, stratified
    `train`/`validation` sets) exist.
  - Validate every mechanical check script against the untouched fixture (fail),
    a good output (pass), a near-miss bad output (fail), an empty output (fail),
    and a valid alternative implementation (pass).
  - Exclude timeouts, API errors, `contaminated` runs, invalid grading, and
    `not_treated` runs from skill-effect denominators; report each count and
    `stop_reasons` separately alongside `pass@1`, `pass^k`, and responsive-task
    deltas (`responsive_summary`).
  - Prefer cross-family grading for subjective checks (`references/grader.md`),
    and re-grade *both* arms on existing artifacts whenever a check changes.
- **Harvest real-world and production bad cases.** Feed recurring failures from
  `riff insights`, failed verification receipts, and production bad cases into
  redacted, neutral regression cases (`eval_suite.py capture-failure` or
  `evals/<skill-name>/evals.json`)—never leaking secrets or eval keywords into
  prompts or fixtures.
- **Leave workspaces uncommitted.** Default output workspaces (`.workspace/`)
  stay git-ignored and outside any skill-discovery path.

## Bundled scripts

All bundled scripts under `scripts/` are Python 3.11+ stdlib; run them (`--help`),
do not read them. File formats live in `references/schemas.md`.

| Script | Purpose |
|---|---|
| `scripts/run_evals.py` | Run paired cases with and without the skill in fresh sandboxes |
| `scripts/grade.py` | Grade runs: mechanical assertion scripts + LLM grader |
| `scripts/aggregate.py` | Aggregate `benchmark.json` / `benchmark.md` deltas and patterns |
| `scripts/run_triggers.py` | Measure trigger rates for a query set or candidate description |
| `scripts/run_routing.py` | Install a full suite and measure cross-skill routing confusion |
| `scripts/split_queries.py` | Assign a fixed stratified `train`/`validation` split |

Supporting modules `scripts/agents.py`, `scripts/common.py`, and
`scripts/sandbox.py` are imported by these commands; do not invoke them directly.
Adapter names, native invocation detection, retries, and confinement are harness
policy, not Agent Skills spec requirements; when a host lacks an adapter or
structured logs, use `references/manual-evals.md` and note the limitation.

## Gotchas

- **Context leakage & eval awareness:** global user prompts, globally installed
  skills, and parent-repo instruction files contaminate trials. Keep eval words
  (`eval`, `benchmark`, `baseline`, `grader`, `fixture`, skill name) out of
  paths, git history, file names, and prompts (Needham et al. 2025, arXiv
  2505.23836).
- **Ceiling/floor dilution:** assertions passing in both arms measure the base
  model, not the skill; `wb2-*` dirty workbenches and discriminating assertions
  break 100% bare ceilings. Report raw counts (2/3 != 3/3) and `pass^k`
  consistency alongside `pass@1`.
- **Evidence beats claims:** a response claiming work absent from the diff is a
  failure; keep stable assertion IDs and inspect `eval_feedback` before editing
  a skill.
- **Cost vs. benefit & transfer:** a +2 pt gain at 2× tokens or extra timeouts
  is a regression, and results from one model do not transfer—report tested
  agents and models explicitly.

## Report

Summarize concisely: tested skill/agent/model/layer, static review verdict,
key numbers (`pass@1` / `pass^k` / delta / cost / trigger `train` & `validation`
rates + excluded hygiene counts), where the skill helps vs hurts, ranked
evidence-backed next changes, and `Not tested` gaps.

## References

Read only the reference(s) matching the active layer or question; skip the rest.

- `references/static-review.md` — static-review rubric (L0).
- `references/trigger-evals.md` — trigger-query design and description tuning (L1).
- `references/output-evals.md` — paired output benchmark design and iteration (L1).
- `references/agents.md` — supported agent adapters and log interpretation.
- `references/schemas.md` — eval artifact JSON schemas.
- `references/grader.md` — grading model outputs and reviewing grader feedback.
- `references/analyzer.md` — interpreting benchmark patterns and deltas.
- `references/comparator.md` — blind A/B comparison of skill versions.
- `references/manual-evals.md` — manual isolated eval workflow when no supported
  agent CLI is available; skip when using bundled scripts or `eval_suite.py`.
