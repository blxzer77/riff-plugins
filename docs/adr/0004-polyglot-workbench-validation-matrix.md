---
status: proposed
date: "2026-12-13"
---

# 0004. Validate platform changes against pinned external polyglot open-source workbenches

## Context and problem

Existing evaluations in `evals/*` test individual skills on small self-authored fixtures (typically 30–300 lines) with `n=1` live comparison per cell (`docs/EVALUATION_RESULTS.md`). Small synthetic fixtures cannot prove that `riff-plugins` vNext catches real multi-module failures—such as unit tests passing on an empty SQLite schema while a populated legacy database fails migration, stale compiled binaries answering on ports, leaked grandchild daemons, or broken browser DOM rendering—across polyglot stacks.

## Decision drivers

- **External realism & reproducibility**: Workbenches must come from real, widely known open-source upstream repositories pinned by exact commit SHA, not synthetic repo-authored toys.
- **Multi-surface coverage**: Must exercise stateful Python HTTP+SQLite migration/restart, compiled native binary/daemon lifecycle, and real headless Chrome DOM verification.
- **Local determinism & anti-contamination**: Runs must execute locally without paid external APIs, inside clean directories outside any repository with zero benchmark/eval keywords exposed to tested agents.

## Considered options

1. Combine a pinned 3-workbench external polyglot matrix (`pallets/flask` `flaskr` @ `49943b5a`, `go-chi/chi` + `etcd-io/bbolt` @ `7a71d409`/`dd14c152`, `tastejs/todomvc` + Headless Chrome @ `ff43b02e`) plus self-hosted `riff-plugins` dogfooding, evaluated through both deterministic fault-injection and blinded paired Baseline-vs-vNext agent runs with Terminal-Bench-style external oracle verifiers.
2. Run SWE-bench Verified subset only.
3. Expand internal synthetic fixtures under `evals/` only.

## Decision

We will adopt the pinned 3-workbench external polyglot matrix plus self-hosted dogfooding (Option 1), evaluated via deterministic fault-injection suites and blinded paired Baseline-vs-vNext runs graded by untouched external oracle scripts, because it satisfies **external realism & reproducibility**, **multi-surface coverage**, and **local determinism & anti-contamination**.

## Consequences

- Good: Proves `riff verify`, `riff contract`, delivery gates, `riff mcp`, and skills against real upstream Python, Go, Rust, and browser-DOM codebases under controlled faults and paired agent runs.
- Bad: External workbench clones require network access once (or a local git cache) and take ~1–3 minutes of runtime outside fast `cargo test` unit runs, so they live in a dedicated workbench runner script rather than blocking sub-second unit tests.
- Follow-up: Keep workbench clones under ignored temporary directories (`/tmp/` or `.workspace/workbenches/`) and commit only the reproducible runner, pinned SHAs, oracle graders, and empirical report (`docs/WORKBENCH_VALIDATION.md`).

## Confirmation

Confirmed by running `scripts/run-workbenches.py` end to end and auditing `docs/WORKBENCH_VALIDATION.md` for pinned upstream SHAs, raw per-case verdicts, fault-injection proofs, and explicit `Not verified` disclosures.

## Options in detail

### Option 1: Pinned polyglot upstream matrix + fault injection + blinded A/B oracle runs

- Good, because it covers every runtime verification surface (SQLite migration, restart durability, compiled daemon PGID reaping, headless Chrome DOM, and multi-host gates) rapidly and deterministically.
- Bad, because maintaining a three-stack harness requires Python, Go, Node, and Chrome on the validation host.

### Option 2: SWE-bench Verified subset only

- Good, because scores are comparable to public leaderboards.
- Bad, because SWE-bench grades purely via Python unit-test patches and cannot measure live service startup, restart persistence, browser UI usability, or process leaks.

### Option 3: Synthetic internal fixtures only

- Good, because zero network fetch is ever needed.
- Bad, because authoring both the toy app and the tool creates blind-spot coupling and fails the external workbench bar.
