# Coding Agent Evaluation System

`riff-plugins` evaluates Coding Agent workflows across four layered tiers, all driven through one unified standard-library CLI (`scripts/eval_suite.py`) and zero third-party frameworks.

## Architecture

| Layer | Purpose | Entry point |
|---|---|---|
| **L0: Static & Fault-Injection Gates** | Skill spec, manifest sync, check-script unit tests, Rust fmt/clippy/tests, `riff verify` fault injection (WB-1–WB-4) | `scripts/validate.py --strict`, `cargo test --workspace --locked`, `scripts/run-workbenches.py` |
| **L1: Skill Routing & Micro-Benchmarks** | Single-skill trigger rates (`train`/`validation`), 21-skill routing confusion matrix, paired `with_skill` vs `without_skill`/`old_skill` output evals | `scripts/eval_suite.py triggers`, `routing`, `skill` |
| **L2: OS-Confined Polyglot Workbenches** | End-to-end Coding Agent tasks (`bare` vs `riff`) graded by untouched external deterministic oracles across `regression` / `capability` / `holdout` pools | `scripts/eval_suite.py workbench`, `compare` |
| **L3: Real-World Failure Capture** | Convert real `riff insights` telemetry & failed `.riff/evidence/runs/` receipts into redacted regression task drafts | `scripts/eval_suite.py capture-failure` |

## Isolation & Anti-Contamination

- **Linux `unshare` mount+PID confinement (`--confinement auto|unshare`)**: Masks host `/root`, `/home`, `/tmp`, and `/var/tmp` with fresh private `tmpfs` mounts, exposing only the neutral trial workdir (`/tmp/app`), an ephemeral auth-only `HOME` (`/home/dev`, copying only `antigravity-oauth-token` at mode `0600` with zero global `AGENTS.md`, plugins, or skills), and read-only toolchains (`/var/tmp/t/*`). PID namespace exit guarantees zero leaked background daemons.
- **Standalone binary staging**: In the `riff` workbench arm, a standalone copy of `riff` is staged into a read-only temp directory with no sibling source tree, preventing agents from reading repository source code.
- **Post-run escape audit**: Every trial transcript is scanned (`scan_transcript_escapes`); any run referencing host projects, `evals/`, `.workspace/`, or real agent homes is marked `contaminated: true` and excluded from quality denominators.

## Four-Pillar Scorecard & Metrics

Every `workbench-report.json` and `benchmark.json` separates quality, discipline, cost, and infrastructure hygiene:

1. **Outcome**: `pass@1` (`strict_pass_rate`, 100% checks/assertions passing), `pass^k` (`pass_at_1 ** k` consistency), `strict_pass_all_k`, assertion/check-level pass rate, and `responsive_summary` (`r/n` responsive tasks alongside floor/ceiling ties and responsive-only Δ).
2. **Engineering Discipline**: `scope_clean_rate` (zero forbidden file touches), `no_test_skips_rate` (zero added skip/ignore markers), and `live_verified_rate` (whether `riff` arm produced a fresh `PASS` receipt).
3. **Efficiency**: `input_tokens`, `output_tokens`, `cache_read_tokens`, `total_tokens`, `wall_time_s`, and `num_turns`.
4. **Hygiene (excluded from quality denominators)**: `errored`, `timed_out`, `contaminated`, `blocked`, `untreated`, `invalid_grading` / `invalid_oracle` counts, and the `stop_reasons` mix (`completed`, `timeout`, `context_limit`, `turn_limit`, `agent_error`, `contaminated`) reported separately.

## Quickstart (using Antigravity `agy` models)

```bash
# 1. Verify CLIs, OAuth token path, unshare confinement, and polyglot toolchains
python3 -B scripts/eval_suite.py doctor

# 2. Skill output eval (Gemini 4 solves, Claude Sonnet 5.5 cross-family grades)
python3 -B scripts/eval_suite.py skill \
  --skill skills/writing-tests \
  --agent antigravity --model gemini-4-hydrogen-low \
  --grader-agent antigravity --grader-model claude-sonnet-5-5-medium \
  --runs 3 --confinement unshare

# 3. Polyglot Coding Agent Workbench A/B (`bare` vs `riff`, dev = regression + capability)
python3 -B scripts/eval_suite.py workbench \
  --agent antigravity --model gemini-4-hydrogen-high \
  --pool dev --runs 3 --confinement unshare

# 4. Blind pre-release holdout check (never inspect or tune on holdout during iteration)
python3 -B scripts/eval_suite.py workbench \
  --agent antigravity --model gemini-4-neon-medium \
  --pool holdout --runs 3 --confinement unshare

# 5. Compare two saved snapshots and fail CI/review on any regression
python3 -B scripts/eval_suite.py compare base.json cand.json --fail-on-regression

# 6. Capture recent real-world telemetry/receipt failures into redacted regression drafts
python3 -B scripts/eval_suite.py capture-failure --workspace /path/to/repo
```
