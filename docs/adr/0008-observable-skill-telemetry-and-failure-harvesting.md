# ADR-0008: Observable Skill Telemetry, Multi-Machine Rollups, and Real-Project Failure Harvesting

- **Status:** accepted
- **Date:** 2026-12-23
- **Related:** [ADR-0005](0005-coding-agent-evaluation-system.md), [ADR-0006](0006-session-attribution-and-incremental-verification.md)

## Context

After `riff` v0.4.2 and the 21-skill `v0.10.0` release, local operational telemetry (`$RIFF_HOME/state/telemetry/events.jsonl`, e.g., 92 `verify_run` and 587 `gate_check` events across 13 real repositories in 30 days) surfaced four blind spots blocking continuous data-driven improvement:

1. **Skill activation was 100% invisible:** `PostToolUse` hooks only matched write/shell tools and short-circuited read-only shell commands (`cat .../SKILL.md`) before recording skill reads. Repositories using skills without `.riff/verify.toml` emitted zero telemetry.
2. **No turn-level rework or model attribution:** `TelemetryEvent` lacked `host`, `model`, `turnId`, `skills`, and structured `TurnMetrics` (`firstPassVerify`, `verifyFails`, `gateBlocks`, `gitBaseSha`), while `ContractCheck` was defined in `EventKind` but never emitted.
3. **Fragmented web & multi-machine logs:** `$RIFF_HOME/decision/decisions.jsonl` was isolated from `riff insights`, and multi-machine developers had no idempotent way to aggregate telemetry across hosts.
4. **Raw failure capture lacked triage and privacy routing:** `eval_suite.py capture-failure` dumped flat non-PASS rows without rework detection, skill-routing anomaly detection, stable fingerprinting, `triage.tsv` suppression, or separation between public anonymized regression drafts and local proprietary repository replay seeds.

## Decision

1. **Expand-only, backward-compatible telemetry schema (`crates/riff-core/src/telemetry.rs`, `settings.rs`, `decision/log.rs`):**
   - Extend `TelemetryEvent` exclusively with additive `#[serde(default, skip_serializing_if = ...)]` fields (`eventId`, `machineId`, `turnId`, `host`, `model`, `skills`, `metrics: Option<TurnMetrics>`) and new `EventKind` variants (`skill_read`, `turn_summary`, plus `#[serde(other)] Unknown`) so legacy v0.4.x logs deserialize without migration and mixed-version machines remain mutually safe.
   - Move read-only `DecisionSummary` aggregation into `riff-core::decision::log` so `features/verify` (`riff insights`) and `features/web` (`riff web decisions`) stay strictly acyclic.
2. **Zero-I/O fast-path skill & turn capture across all four hosts (`hook.rs`, `setup.rs`, `session_mutations.rs`, `plugins/riff-verify/source.json`, `pi/extensions/riff-verify.ts`):**
   - Expand `PostToolUse` matchers to observe read tools (`read_file|view_file`, `Read|Skill`, `Read|read_file`) with a pure in-memory `extract_skill_reads` fast path (zero disk I/O for non-skill reads, measured ~1.5 ms on Linux) and run shell skill extraction before `SkippedReadOnlyShell` so Codex `cat .../SKILL.md` reads are captured automatically.
   - Emit at most one `TurnSummary` per turn on settled `Stop` (and Pi `agent_settled` via `riff hook turn-summary`) whenever the workspace mutated or at least one skill/verify/gate event occurred—including in repositories without `.riff/verify.toml`—while skipping trivial chat turns.
   - Record `ContractCheck` on CLI and MCP `contract check`, and enrich `VerifyRun`/`GateCheck` from active `SessionActivity`.
3. **Upgraded `riff insights` with idempotent multi-machine `export` / `merge` (`features/verify/src/insights.rs`, `cli.rs`, `scripts/collect-fleet-insights.py`):**
   - Add Skill Activation (primary/secondary/ref reads + cold-skill watchlist against the 21-skill catalog), Turn & Rework Health (First-Pass Verify Rate, High-Rework Turns, avg skills/turn), By Machine, By Host & Model, and Web Decision Provider tables.
   - Add `riff insights export` (redacted JSON bundle) and `riff insights merge` (idempotent deduplication by `eventId` with canonical SHA-256 content-hash fallback for pre-v0.5.0 events, plus latest-per-machine `DecisionSummary` merge).
4. **Phase 2 fingerprinted failure & high-rework harvesting (`scripts/eval_lib/capture.py`, `scripts/eval_suite.py`):**
   - Detect 4 prioritized triggers (`integrity_or_gate`, `high_rework_turn`, `persistent_failing_probe`, `skill_routing_anomaly`) across local logs, merged bundles, and receipts, with deterministic 12-char fingerprints and append-only `triage.tsv` suppression.
   - Enforce a hard privacy split: anonymized patterns go to `.workspace/captured-failures/` (git-ignored), whereas proprietary repository anchors (`project`, `gitBaseSha`, `gitHeadSha`) and optional `--git-repo` bugfix/revert commit seeds write strictly to `$RIFF_HOME/private-evals/` (mode `0600`) outside the public repository.

## Consequences

- **Good:** Real-world usage across Antigravity, Codex, Pi, and Claude Code now directly measures Primary-Skill-First compliance, cold skills, first-pass verification rate, rework hotspots, and multi-machine health with zero extra LLM spend, and continuously feeds high-signal incidents into the offline evaluation loop without leaking private code.
- **Bad:** Expanding `PostToolUse` matchers to read tools adds ~1.5 ms per file read on Antigravity/Claude Code (zero extra overhead on Pi in-process hooks and Codex `Bash`), and users upgrading existing global hook configs need `riff setup --global` (or plugin update) to pick up the expanded `PostToolUse` matcher.
- **Deferred (Phase 3):** Offline historical-commit replay execution against private repositories (`~/.riff/private-evals/candidates.jsonl` & `git-seeds.jsonl`) is intentionally deferred until Phase 1/2 collect real multi-machine baselines.

## Enforcement

- Unit tests on verbatim v0.4.2 legacy `events.jsonl` and `session_activity/*.json` fixtures, unknown `EventKind` resilience, skill path & brace extraction, idempotent double-merge deduplication, and multi-host hook flows (`cargo test --workspace --locked`).
- Harvester trigger, `triage.tsv` suppression, privacy isolation, and real local Git commit seed tests (`tests/test_capture_failure.py`, `tests/test_eval_system.py`).
- Generated manifest alignment (`scripts/gen-manifests.py --check`), Pi extension bundle (`bun build pi/extensions/riff-verify.ts`), and repository validator (`scripts/validate.py --strict`).
