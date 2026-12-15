---
status: accepted
date: "2026-12-15"
---

# 0005. Unify Coding Agent evaluation around OS-confined multi-agent adapters, polyglot workbenches, and pass^k regression gates

## Context and problem

`riff-plugins` serves Coding Agents across four host CLIs (Antigravity, Claude Code, Codex, and Pi). Previously, evaluation was split across two disconnected layers: single-skill fixtures under `skills/evaluating-skills/scripts/` (which lacked an `antigravity` adapter, lacked OS-level confinement—resulting in an observed 2026-11-24 sandbox escape—and reported only mean assertion pass rates without consistency metrics) and manual Tier 3 workbench scripts run at `n=1` without automated regression diffing or real-world failure capture. We need a cohesive, reproducible Coding Agent evaluation system that measures skill routing, single-skill uplift, and full end-to-end engineering discipline without introducing heavy third-party framework dependencies.

## Decision drivers

- **Hard isolation & anti-contamination**: Unconfined agent runs can read host repositories, global agent instructions, or sibling trial outputs, silently invalidating A/B results.
- **Reliability over lucky single passes**: Engineering workflows require consistency (`pass^k` across repeated trials) alongside cost (`input`/`output`/`cache_read` tokens) and discipline (scope boundaries, zero test weakening, verified receipts).
- **Cross-family model access with zero extra frameworks**: Antigravity (`agy`) exposes Gemini 4 (Hydrogen/Neon/Carbon) and Claude 5.5 models through one CLI with `--input-format stream-json`, enabling heterogeneous solve-vs-grade pairings using Python's standard library alone.
- **Anti-overfitting & continuous growth**: Tasks must separate `regression`, `capability`, and `holdout` pools, and real-world failures from `riff insights` telemetry should flow back into redacted regression drafts.

## Considered options

1. Upgrade the stdlib Python evaluation harness with a verified `AntigravityAdapter`, Linux `unshare` mount+PID namespace confinement + transcript escape auditing, `pass@1`/`pass^k` aggregation, a declarative polyglot workbench runner (`evals/workbenches/` + `scripts/eval_suite.py`), a regression comparator, and telemetry failure capture.
2. Adopt an external Python/Docker evaluation framework (e.g., Inspect AI or Harbor) requiring a separate Python virtualenv, custom container image builds per stack, and vendor-specific solver glue.
3. Keep manual Tier 3 scripts and single-skill unconfined runs as-is.

## Decision

We will extend the repository's standard-library Python harness (`skills/evaluating-skills/scripts/` + `scripts/eval_suite.py` + `evals/workbenches/`) with a verified `AntigravityAdapter`, Linux `unshare` mount+PID confinement (`--confinement auto|unshare|none`), transcript escape auditing, `pass@1`/`pass^k` metrics, five curated polyglot workbench tasks across `regression`/`capability`/`holdout` pools with untouched external deterministic oracles, a baseline regression comparator, and redacted `riff insights` failure capture, because this satisfies **hard isolation**, **consistency metrics**, **zero external dependencies**, and **anti-overfitting** while keeping `skills/` lightweight and portable.

## Consequences

- Good: Every skill and end-to-end Coding Agent trial runs in a zero-leak ephemeral `HOME` and Linux mount+PID namespace (`0` visible entries in `/root`, instant kernel reaping of orphan daemons) in ~5 ms startup with zero Docker image maintenance; `agy` unlocks both fast/frontier Gemini 4 solvers and cross-family Claude 5.5 blind graders.
- Bad: Native `unshare` confinement is Linux-only (macOS/Windows fall back to `--confinement none` plus post-run transcript escape auditing until container wrapping is added if needed); maintaining curated fixtures and external oracles requires keeping them aligned with real failure modes rather than synthetic toys.
- Follow-up: Run periodic `n>=3` baselines on `regression` and `capability` pools via `scripts/eval_suite.py workbench`, reserve `holdout` for pre-release blind checks, and promote curated `capture-failure` drafts into `regression`.

## Confirmation

Enforced by `tests/test_eval_system.py` (testing `AntigravityAdapter`, real Linux `unshare` confinement, transcript escape auditing, `pass^k` aggregation, regression comparator exit codes, catalog integrity, and secret redaction), `tests/test_harness_*.py`, `python3 scripts/validate.py --strict`, and live confined `agy` runs via `scripts/eval_suite.py`.

## Options in detail

### Option 1: Stdlib harness + Linux `unshare` confinement + declarative polyglot workbench suite

- Good, because startup is milliseconds, all host language toolchains (`python3`, `go`, `node`, `chrome`, `riff`) work read-only with zero image builds, and installable `skills/` stay free of external runtime dependencies.
- Bad, because hard namespace confinement requires Linux (`unshare`), so non-Linux contributors rely on transcript escape auditing or manual container wrapping.

### Option 2: External eval framework + per-stack Docker images

- Good, because containers offer cross-OS uniform filesystems and built-in dashboards.
- Bad, because maintaining multi-GB polyglot images (`python` + `go` + `node` + `chrome` + `agy` + `riff`) and third-party Python dependencies adds heavy operational drag disproportionate to a Coding Agent plugin repository.

### Option 3: Status quo (unconfined skill scripts + manual Tier 3 benchmarks)

- Good, because zero code changes are needed.
- Bad, because unconfined trials leak global rules and host paths, `n=1` runs hide variance, and regressions cannot be checked mechanically.
