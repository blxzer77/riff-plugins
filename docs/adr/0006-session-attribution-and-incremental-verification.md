---
status: accepted
date: "2026-12-20"
---

# 0006. Codify North Star principles with cross-host session mutation attribution, incremental parallel verification, and source-level token hygiene

## Context and problem

Local telemetry from `riff` v0.3.x ([ADR-0002](0002-deterministic-verification-runtime-and-evidence-gate.md), [ADR-0003](0003-acceptance-contracts-and-anti-weakening.md)) across `380` events (`37` `verify_run`, `343` `gate_check`: `301 ALLOW`, `33 BLOCK`, `8 DEGRADED_ALLOW`, `1 WARN`) revealed three friction and efficiency bottlenecks:

1. **False-positive `Stop` blocks and repeated circuit-breaker trips**: All `8` `stop_gate_circuit_breaker` trips stemmed from two defects. Five occurred during `6–37 s` sessions with zero `verify_run` calls because `features/verify/src/gate.rs` checked only global `workspace_digest`, trapping read-only or concurrent sessions on dirty worktrees. Three occurred on one monorepo session/digest (`digest_blocks` `3/2`, `4/2`, `5/2`) without repeat deduplication, followed by a `trivial_docs` edit forced through `21.1 min` (`287.2 s` FAIL + `978.2 s` PASS) of full runs because `.riff/contract.toml` disabled the docs fast-path.
2. **Slow, unconditional sequential verification**: The `37` runs took `3,081.2 s` (mean `83.28 s`, p50 `21.21 s`, p90 `150.05 s`, max `978.17 s`). `runner.rs` started all `[[services]]` unconditionally, ran every probe sequentially (`75.34 s` across 3 stateless backend probes; `106.35 s` across 3 frontend probes; `12.55 s` across 5 SDK probes), and lacked path-scoped filtering.
3. **Resident token bloat and cross-host noise**: `19` skill descriptions consumed `5,506` chars (`~1,376` tok/turn), `riff doctor` merged unrelated host plugin caches (`44` duplicates including `19` cross-host false positives), MCP `tools/list` took `2,612 B`, and default MCP `verify_status` double-serialized pretty-JSON (`17,626 B`, `~4,365` tok/call).

Primary 2025–2026 studies and host specifications bound the design space: production agent loops average `84%` prompt-cache hits (`3.1x–3.3x` uncached cost; editing a static system prompt costs `25x–50x` a turn-tail append, [Anthropic](https://platform.claude.com/docs/en/about-claude/models/optimizing-for-cost-and-intelligence); `41–80%` cost cut, [Lumer et al., 2026-01](https://arxiv.org/html/2601.06007v2)), whereas retroactive observation pruning breaks prefix caches and raises net cost `38–116%` at `0.1x` cache pricing ([Yang et al., 2026-11](https://arxiv.org/html/2611.22238), >20,000 runs). Targeted test subsets raise SWE-Agent `Pass@1` `+13.98 pp` (peaking at `T=3`, [TENET, 2026-07](https://arxiv.org/html/2509.24148v3)), and slimming resident tool schemas cuts startup context `-85%` while raising selection accuracy `79.5% -> 88.1%` ([Anthropic](https://www.anthropic.com/research/advanced-tool-use); [Agent Skills best practices](https://agentskills.io/skill-creation/best-practices)). Host hooks also diverge: [Claude Code](https://code.claude.com/docs/en/hooks) notes `Edit|Write` misses `Bash` writes and caps continuations at 8; [Codex](https://learn.chatgpt.com/docs/hooks.md) spills hook output above `~2,500` tokens; [Antigravity](https://antigravity.google/docs/hooks.md) retains any `PreInvocation` `systemMessage` permanently; [Pi](https://docs.pi.dev/latest/extensions) warns full `systemPrompt` rewrites cause cache misses.

## Decision drivers

This ADR codifies five **`riff-plugins` North Star principles** as binding engineering drivers:

- **Zero False Friction (无感)**: Read-only turns, concurrent dirty worktrees, and pure docs edits must never trip `Stop` loops; `riff doctor` must report only real same-host duplicates.
- **Autonomous Closure (全自动)**: All four host CLIs must close edit-verify loops automatically with deduplicated circuit-breaker accounting.
- **Deterministic Truth (高质量高稳定)**: `PreCommit` and `Ci` gates must never relax under session attribution or incremental shortcuts; `$RIFF_HOME` ledgers preserve authenticity.
- **Fast Incremental Loops (高效率)**: Run only affected probes and required services, parallelize stateless checks within memory limits (`max_parallel_probes <= 4`), and keep stateful/service probes strictly ordered.
- **Source-Slimming & Prompt-Cache Stability (持续优化 Token)**: Slim resident descriptions, MCP schemas, and compact defaults at the source; inject dynamic state only at turn tails without mutating static prefixes.

## Considered options

1. Codify the five North Star principles and implement: (a) 3-state cross-host session mutation attribution + baseline `docs_fast_path`; (b) `.riff/verify.toml` incremental `when_changed`, on-demand services, and 2-phase bounded parallelism (`<= 4`) with a strict `Ci` full-run invariant; and (c) source-level token hygiene across `doctor`, `validate.py`/skills, and `riff mcp`.
2. Disable `Stop` hooks globally (relying on `git pre-commit`/CI) and use retroactive context pruning to cut token spend.
3. Keep global sequential `Stop` gates, adding `--skip-verify` bypass flags and shorter skill descriptions only.

## Decision

We will adopt Option 1 across `crates/riff-core`, `features/verify`, `crates/riff`, `pi/extensions/riff-verify.ts`, `plugins/riff-verify/`, and `scripts/validate.py`, because only this option removes observed friction and accelerates inner loops while preserving deterministic truth and prompt-cache stability:

1. **North Star invariants**: Features must slim payloads at the source, inject dynamic context only at turn tails (never editing static system prompts or historical `tool_result` blocks), and keep deterministic probes as the sole default hard gate.
2. **Three-state cross-host session mutation attribution & baseline `docs_fast_path`** (`session_mutations.rs`, `gate.rs`, `contract.rs`, `hook.rs`, `setup.rs`, `pi/extensions/riff-verify.ts`):
   - Persist per-`(session_id, workspace_id)` state in `$RIFF_HOME/state/session_activity/<sid>-<ws>.json` via `UserPromptSubmit` (Claude/Codex), silent `PreInvocation[invocationNum==0]` (Antigravity—zero `systemMessage`), `PostToolUse` (write tools mark mutated in `<2 ms`; shell tools check a conservative read-only allowlist rejecting write forms like `env <cmd>`, `tree -o`, `find -fprintf|-fprint0`, `git -c`, falling back to `compute_digest`), and zero-subprocess in-memory tracking in Pi (`before_agent_start`/`tool_result`).
   - Expose 3-state attribution (`query_session_mutated` -> `session_mutated: Option<bool>`): `SessionMutated` (`Some(true)` -> strict gate), `SessionReadOnly` (`Some(false)` -> `Stop` allows with `read_only_session` when harness trust is clean; `PreCommit`/`Ci` remain strict), and `Unknown` (`None` -> backward-compatible conservative fallback). Deduplicate repeat circuit-breaker logs per digest (`circuit_breaker_repeat`).
   - Add `BoundaryRules.docs_fast_path` (default `true`) so baseline `.riff/contract.toml` permits `Stop`/`PreCommit` (never `Ci`) `fast_path:trivial_docs` after contract-lock, `allowed_globs`/`forbidden_globs`, non-`.riff/**`, and `allow_test_modifications` checks pass.
3. **Incremental `when_changed`, on-demand services, 2-phase parallelism & `Ci` full-run invariant** (`scheduler.rs`, `harness.rs`, `runner.rs`, `evidence.rs`, `settings.rs`):
   - Extend `.riff/verify.toml` (`version = 1`) with `max_parallel_probes` (clamped `1..=4`, default `min(3, cpus)`), `ServiceSpec.when_changed`, and per-probe `when_changed`, `always_run`, `parallel`, `depends_on`, `uses_services`, and `tier` (`fast` | `full`).
   - `scheduler::select_plan()` forces full runs on `--full`, empty `changed_paths`, or `.riff/{verify,contract,task-contract}.toml` edits; otherwise selects affected probes plus transitive `depends_on` closures, starts only required services (`0` for static-only runs), executes Phase 1 (`StaticParallel`) topological waves via `std::thread::scope` (`<= 4` threads), and executes Phase 2 (`ServiceOrdered`) service/stateful/`parallel=false` probes sequentially.
   - Record `ProbeReceipt.{skipped, skip_reason}` and `EvidenceReceipt.incremental`; `EvidenceReceipt::probe_passed()` accepts ledger-verified `SkippedUnaffected` probes on `Stop`/`PreCommit`, whereas `GateStage::Ci` rejects `incremental == true` receipts and requires `--full`.
4. **Source-level token hygiene** (`doctor.rs`, `mcp.rs`, `scripts/validate.py`, `skills/*/SKILL.md`):
   - Scope `riff doctor` duplicate detection per host (`antigravity`, active `claude-code` `enabledPlugins`, `codex`, `pi` excluding `evals/`) with `chars / 4` per-turn waste estimates.
   - Enforce `WARN_DESCRIPTION_CHARS = 200` under `validate.py --strict` (keeping hard error `MAX_DESCRIPTION_CHARS = 300`) and slim all `19` descriptions to `164–191` chars while retaining `Use when` and `Not for` boundaries.
   - Slim MCP `tools/list`, replace duplicated pretty-JSON in `content[0].text` with `<= 400`-char summaries, and make `verify_status` compact by default (`verbose: true` for full receipts).

## Consequences

- Good: Alternating compiled `riff verify run --json` benchmarks (5 runs/side) measured `2.40x` speedup (`834 ms -> 347 ms`, `-58.4%`) for 2-phase parallelism and `4.86x` (`141 ms -> 29 ms`, `-79.4%`) for incremental zero-service runs with identical verdicts and probe order. Source slimming cut resident skill descriptions `5,506 -> 3,361` chars (`-39.0%`, `~536` tok/turn), MCP `tools/list` `2,612 B -> 1,658 B` (`-36.5%`), default `verify_status` `17,626 B -> 675 B` (`-96.2%`, `~4,238` tok/call), and `doctor` false positives `44 -> 25` (`-19`). Read-only turns no longer trip `Stop` circuit-breakers.
- Bad:
  - *Harness authors* risk local under-triggering if `when_changed` or `depends_on`/`uses_services` omits a cross-cutting dependency (mitigated by mandatory `--full` on `GateStage::Ci` and manifest/contract-edit full triggers).
  - *Platform maintainers* must keep the conservative read-only shell allowlist synchronized across Rust (`session_mutations.rs`) and TypeScript (`pi/extensions/riff-verify.ts`) as host CLI tool names evolve.
  - *Skill authors* bear tighter phrasing discipline under `--strict` (`<= 200` chars) to keep trigger recall and exclusions intact.
  - *Existing operators* who upgrade `riff` without re-running `riff setup` or refreshing host plugin manifests stay in conservative `Unknown` mode until `PostToolUse` and `UserPromptSubmit`/`PreInvocation` hooks are registered.
- Follow-up: Wire `--full` and `Ci` incremental-receipt rejection end to end in `cli.rs`/`gate.rs`, surface skip ratios and P50/P90 probe latency in `riff insights`, and re-run trigger-query evals on slimmed skill descriptions.

## Confirmation

Enforced by unit and end-to-end tests across `session_mutations.rs`, `scheduler.rs`, `runner.rs`, `evidence.rs`, `contract.rs`, `gate.rs`, `hook.rs`, `doctor.rs`, `mcp.rs`, and `settings.rs`; `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked`; `python3 scripts/validate.py --strict`, `scripts/gen-manifests.py --check`, `tests/test_validate.py`, `tests/test_gen_manifests.py`, and `bun build pi/extensions/riff-verify.ts`; plus compiled-binary hook smoke checks and alternating latency benchmarks.

## Options in detail

### Option 1: North Star invariants + 3-state attribution + incremental 2-phase runner + source token hygiene

- Good, because it preserves `84%+` prompt-cache hits, removes false `Stop` friction without relaxing `PreCommit`/`Ci`, speeds up inner loops `2.4x–4.9x`, and cuts token waste at the source with zero new crate dependencies.
- Bad, because it adds cross-host lifecycle hooks, scheduling metadata, and dual-language read-only shell classification maintenance.

### Option 2: Disable `Stop` hooks globally and prune conversation history

- Good, because removing `Stop` hooks eliminates Stop-stage false blocks immediately.
- Bad, because agents revert to finishing turns unverified ([ADR-0002](0002-deterministic-verification-runtime-and-evidence-gate.md)), and retroactive context pruning breaks prefix caches—raising net cost `38–116%` ([Yang et al., 2026-11](https://arxiv.org/html/2611.22238); Anthropic `+73%` short-session penalty) and causing HTTP 400 errors on preserved-thinking models.

### Option 3: Keep global sequential `Stop` gates with `--skip-verify` bypasses

- Good, because no session tracker or parallel scheduler is needed.
- Bad, because bypass flags undermine **Autonomous Closure** and **Deterministic Truth** under task pressure and leave `83 s` mean verification times and `17.6 KB` MCP payloads unaddressed.
