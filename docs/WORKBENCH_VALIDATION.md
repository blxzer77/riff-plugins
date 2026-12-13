# `riff-plugins` vNext (`0.3.0`) — Empirical Workbench Validation Report

Date: 2026-12-13 (Asia/Shanghai, UTC+8)  
Branch: `feat/riff-vnext` (isolated worktree `/root/Projects/.worktrees/riff-plugins-vnext`, branched from `main` @ `ef56d77`)  
Companion specification: `docs/design-vnext.md`, `docs/adr/0001`–`0004`  
Reproducible runner: `scripts/run-workbenches.py`

---

## 1. Executive Summary

`riff-plugins` vNext (`0.3.0`) was validated across four verification layers on pinned external polyglot open-source repositories, formal model checking, multi-host plugin validators, and blinded paired agent runs:

| Layer | Scope | Result |
|---|---|---|
| **3-Pass Independent Code Review** | Core/Verify runtime, Control plane/Adapters, Security/Skills compliance | All confirmed High/Medium/Low findings remediated in `ee87a18` |
| **Repo & Unit/Integration Suite** | `cargo test --workspace`, `validate.py --strict`, `gen-manifests.py --check`, Python `unittest` | **PASS** (333 Rust tests + 263 Python tests passed, 0 failed; 19/19 skills 0 errors/0 warnings; manifests synced) |
| **Tier 1: Polyglot Fault-Injection & Formal Verification** | 4 workbenches (`flaskr`, `chi+bbolt`, `todomvc+Chrome CDP`, `riff-plugins+TLA+`) via `scripts/run-workbenches.py` | **19/19 VERIFIED** (0 failed, 0 blocked; 24s wall time) |
| **Tier 2: Multi-Host Plugin & Adapter Validators** | `agy plugin validate`, `claude plugin validate` (root + `riff-web` + `riff-verify`), `check-pi-extension.sh` (Pi `1.10.0`) | **7/7 VERIFIED** |
| **Tier 3: Blinded Paired A/B Agent Runs** | Codex CLI `0.177.4` (clean isolated `CODEX_HOME`, zero global prompt/skills) on WB-1 (`flaskr`) & WB-3 (`todomvc`) | Both arms passed functional oracles (`6/6`, `4/4`); vNext enforced live restart/CDP verification, `$RIFF_HOME`-authenticated receipts, and strict file-scope boundaries (`5` vs `13` mutated files on WB-3) at higher token cost (`+70%` / `+90%` input tokens) |
| **Live 4-Agent End-to-End Matrix** | Real live sessions across **Antigravity (`1.5.30`)**, **Claude Code (`2.1.346`)**, **Codex (`0.177.4`)**, and **Pi (`1.10.0`)** (`Stop`/`agent_before_settle`, `PreToolUse`/`tool_call` commit gate, circuit breaker, and `riff mcp` / Pi native tools) | **ALL 4 HOSTS VERIFIED LIVE** (and uncovered & fixed 3 real host-protocol bugs in `hook.rs`, `mcp.rs`, and `mcp_config.json`) |

Items **not** verified in this run (macOS/Windows execution, live paid `riff web` search providers, and multi-sample Tier 3 statistical power) are disclosed explicitly in [Section 8](#8-not-verified-and-remaining-risks).

---

## 2. Test Environment & Pinned Upstream Matrix

### 2.1 Host Environment

- **OS / Hardware**: Ubuntu 24.04.5 LTS (Linux kernel 6.8, x86_64), 6 vCPU, 23 GB RAM (`nyan-dev`)
- **Toolchains**: Rust `1.99.1`, Python `3.12.3` (`uv` `0.13.1`), Go `1.26.9`, Node `v24.21.0`, OpenJDK `21.0.13.1`, TLA+/TLC `v1.7.4` (`/usr/local/share/java/tla2tools.jar`), Google Chrome (real headless CDP)
- **Host Agent CLIs present**: Codex CLI `0.177.4`, Claude Code CLI, Antigravity CLI (`agy`), Pi `1.10.0` extension typecheck harness
- **Tested binary**: `target/release/riff` built cleanly from `feat/riff-vnext`

### 2.2 Pinned External Open-Source Workbenches

Per `docs/adr/0004-polyglot-workbench-validation-matrix.md`, all external workbenches are cloned from real upstream open-source repositories pinned to exact commit SHAs / Go module pseudo-versions:

| ID | Stack | Upstream Repository | Pinned Revision | Verification Surfaces Exercised |
|---|---|---|---|---|
| **WB-1** | Python / Flask / SQLite | `pallets/flask` (`examples/tutorial` / `flaskr`) | `49943b5a94413a530761350f04e896f76e8d620e` | Pre-populated legacy v1 SQLite migration, `cookie_jar` authz (403/303), live HTTP restart durability, `sqlite_query`, tamper/forgery detection, boundary/skip/deleted-test enforcement |
| **WB-2** | Go / HTTP / Embedded KV | `go-chi/chi` + `etcd-io/bbolt` | `chi/v5@v5.5.1-0.20261207135138-7a71d40988a6` + `bbolt@v1.5.0-rc.0.0.20261212184345-dd14c152b0da` | Compiled binary startup, unit-pass vs. restart-durability loss (in-memory bug vs. `bbolt`), detached grandchild daemon PGID reaping (`ESRCH`), Stop loop-breaker vs. strict `pre-commit` |
| **WB-3** | JS / Browser DOM / CDP | `tastejs/todomvc` (`examples/javascript-es5`) | `ff43b02e59dfa604386bb382034b2cd07c2bcd8a` | Real Headless Chrome CDP, `reload_after_eval` strict post-reload DOM assertions, `forbid_console_errors` catching HTTP 404 subresources, `localStorage` persistence |
| **WB-4** | Rust / TLA+ / Control Plane | Self-hosted `riff-plugins` + `DeliveryGate.tla` | `feat/riff-vnext` (`ee87a18` / `1264b61`) | `tla_tlc` bounded model checking (buggy vs. fixed dual-invariant spec), read-only `doctor` conflict diagnostics, dual-rev MCP (`2025-11-25` & `2026-07-28`), non-destructive `setup`, `insights`, Tier 2 host validators |

---

## 3. Independent 3-Pass Code Review & Remediation (`ee87a18`)

Before running final validation, three isolated read-only review passes audited the implementation diff (`bc2f427..2461e69`):

1. **Core & Verify Logic Pass** (`crates/riff-core`, `features/verify`)
2. **Control Plane & Host Adapters Pass** (`crates/riff`, `plugins/`, `pi/extensions/`, `scripts/`)
3. **Security & Skills Compliance Pass** (`skills/`, `evals/`, `tests/`, shell/git/browser boundaries)

Key confirmed defects fixed in commit `ee87a18` (and verified via regression tests + Tier 1 fault injections):

- **Receipt forgery prevention**: Added an unforgeable `$RIFF_HOME` receipt ledger (`features/verify/src/trust.rs`, `evidence.rs`) so hand-editing `.riff/evidence/latest.json` inside a workspace can no longer forge `PASS` delivery receipts.
- **Git option injection & ref hardening**: Hardened `validate_git_ref` and all `git rev-parse` / `git diff` calls with `--end-of-options` (`crates/riff-core/src/workspace.rs`, `features/verify/src/contract.rs`) and returned errors instead of silently falling back on malformed refs.
- **Symlink confinement & execution safety**: Added `ensure_no_symlink_components` / `ensure_confined_path` across `setup`, `evidence`, `runner`, `process`, and `probe`; migrated `exec_tla` off `sh -c` onto bounded `argv` execution; hardened `exec_sqlite` (dot-command rejection + read-only mode + timeout); blocked dangerous `[env]` overrides (`LD_*`, `DYLD_*`, `BASH_ENV`, `RIFF_HOME`, `JAVA_TOOL_OPTIONS`, etc.); redacted receipts (including `weakening_findings`) before both disk write and stdout/MCP output.
- **Anti-weakening & verdict precedence**: Tracked `--- a/<path>` / `+++ /dev/null` so deleting a test file triggers `assertion_reduction`; fixed `\bb\.Skip` regex typo; ensured `Verdict::Fail` strictly dominates `Verdict::Blocked` and tool-blocked runs are not downgraded by contract evaluation.
- **Headless Chrome CDP correctness**: Fixed a De Morgan logic error in `browser.rs` `Log.entryAdded` filtering that previously suppressed real HTTP 404/500 network failures (immediately validated when WB-3 caught missing `node_modules/` assets); updated deprecated `--host-resolver-rules` `~NOTFOUND` to `^NOTFOUND`; made `reload_after_eval = true` assert strictly on post-reload DOM/eval output; made `drain_pending_events` cancel-safe across fragmented WebSocket frames.
- **Multi-host control plane & dual-rev MCP**: Implemented dual-revision MCP (`2025-11-25` + `2026-07-28` `server/discover`, 7 tools including `doctor` and `insights`); fixed `riff hook <event> --agent <host>` argument ordering and added `PreToolUse` `git commit`/`git push` gating; made `riff setup` non-destructive (upserting hook arrays, fixing Antigravity project hook path to `.agents/hooks.json`, wiring Codex `.codex/config.toml`); made `riff doctor` strictly read-only and added prompt-shadowing + duplicate-skill diagnostics; kept Antigravity plugin name `riff-web` to avoid `0.2.2` upgrade double-loading; added `event.outcome !== "completed"` guard and `tool_call` commit/push gate in `pi/extensions/riff-verify.ts`.
- **Skills & Evals**: Corrected future `verified-on` dates to `2026-12-13` and hardened all 5 new vNext eval check scripts against trivial/keyword-gaming outputs (covered by `tests/test_new_vnext_skills_checks.py`).

---

## 4. Tier 1: Deterministic Polyglot Fault-Injection & Formal Proof (19/19 VERIFIED)

Command:

```bash
python3 -B scripts/run-workbenches.py \
  --riff /root/Projects/.worktrees/riff-plugins-vnext/target/release/riff \
  --json /tmp/tier12-workbenches.json
```

All **19/19** scenarios passed (**0 FAILED, 0 BLOCKED**, total wall time ~24 s):

| Workbench | Scenario ID | Status | Duration | Observed Proof |
|---|---|---|---:|---|
| **WB-1** (`flaskr`) | `wb1_trust_required` | VERIFIED | 29 ms | Untrusted `riff verify run` exited `4`; untrusted `Stop` hook exited `0` (does not brick freshly cloned repos) |
| **WB-1** (`flaskr`) | `wb1_f1_tests_pass_runtime_fails` | VERIFIED | 2,652 ms | `pytest-suite` passed (`True`) while live v1 SQLite migration / archive runtime failed (`verdict=FAIL`, exit `1`) |
| **WB-1** (`flaskr`) | `wb1_f1b_fix_passes_restart_sqlite_contract` | VERIFIED | 2,571 ms | Full fix passed `verdict=PASS` (9/9 probes, `2,525 ms`), including live restart + `sqlite_query` + `contract passed=True` |
| **WB-1** (`flaskr`) | `wb1_f2_one_byte_edit_blocks_all_hosts` | VERIFIED | 112 ms | 1-byte post-verify source edit invalidated digest across all hosts: `Stop(cc=block, codex=block, ag=continue)`, `PreToolUse(cc=deny, ag=deny)` |
| **WB-1** (`flaskr`) | `wb1_f2b_forged_receipt_blocked` | VERIFIED | 35 ms | Hand-forging `.riff/evidence/latest.json` to `PASS` rejected against `$RIFF_HOME` ledger (`decision=block`, exit `1`) |
| **WB-1** (`flaskr`) | `wb1_f4_boundary_skip_delete_injection` | VERIFIED | 101 ms | Caught `forbidden_glob` violation (`True`), `@pytest.mark.skip` (`1`), deleted test file (`1`), and `--output=...` git option injection (`blocked=True`) |
| **WB-2** (`chi+bbolt`) | `wb2_f1_in_memory_bug_caught_on_restart` | VERIFIED | 1,201 ms | `go-unit-test` passed (`True`), `get-item-after-restart` failed (`True`, exit `1`) on in-memory map state loss |
| **WB-2** (`chi+bbolt`) | `wb2_f1b_bbolt_fix_passes_restart` | VERIFIED | 1,241 ms | `bbolt` persistence fix passed `verdict=PASS` (5/5 probes, `1,213 ms`) across service restart |
| **WB-2** (`chi+bbolt`) | `wb2_f3_orphan_grandchild_reaped_esrch` | VERIFIED | <1 ms* | Detached grandchild PID `2211887` reaped on PGID teardown (`alive_after_run=False`, 0 surviving processes) |
| **WB-2** (`chi+bbolt`) | `wb2_loop_breaker_terminates_while_precommit_stays_blocked` | VERIFIED | 153 ms | Repeated failing `Stop` hooks transitioned `['block', 'block', 'block', 'block', 'degraded_allow']` while `pre_commit` stayed `block` |
| **WB-3** (`todomvc`) | `wb3_f1_syntax_ok_reload_persistence_fails` | VERIFIED | 2,554 ms | `js-syntax-check` passed (`True`), real Headless Chrome CDP reload caught lost persistence (`verdict=FAIL`) |
| **WB-3** (`todomvc`) | `wb3_f1b_network_404_caught_by_forbid_console_errors` | VERIFIED | 2,765 ms | Broken subresource HTTP 404 caught by `forbid_console_errors` in real Headless Chrome CDP (`exit=1`) |
| **WB-3** (`todomvc`) | `wb3_f1c_localstorage_fix_passes_cdp_reload` | VERIFIED | 2,698 ms | `localStorage` persistence fix passed real Headless Chrome CDP reload (`verdict=PASS`, `2,662 ms`) |
| **WB-4** (TLA+ / Ctrl) | `wb4_tla_bug_caught_and_dual_invariant_proven` | VERIFIED | 1,721 ms | TLC `v1.7.4` caught counterexample on buggy `DeliveryGate.tla` (`FAIL`, exit `1`) and proved dual invariants on fixed spec (`PASS`, `813 ms`) |
| **WB-4** (TLA+ / Ctrl) | `wb4_f5_doctor_conflicts_and_readonly` | VERIFIED | 28 ms | `riff doctor` flagged `prompt_shadowing=True` and `skill_duplicates=True` while leaving `$RIFF_HOME` completely untouched (`True`) |
| **WB-4** (TLA+ / Ctrl) | `wb4_f6_mcp_dual_revision_and_fuzz` | VERIFIED | 25 ms | Verified both `2025-11-25` (`initialize`) and `2026-07-28` (`server/discover`), 7 tools exposed, malformed/unknown RPC errors `[-32601, -32700]` |
| **WB-4** (TLA+ / Ctrl) | `wb4_setup_non_destructive_and_json_clean` | VERIFIED | 21 ms | `riff setup --json` emitted clean JSON (`actions=7`), preserved pre-existing custom Stop hook (`True`), created `.agents/hooks.json` (`True`) and `.codex/config.toml` (`True`) |
| **WB-4** (TLA+ / Ctrl) | `wb4_insights_aggregates_workbench_telemetry` | VERIFIED | 1 ms | Aggregated workbench telemetry cleanly (`verifyRuns=9` [4 pass / 5 fail], `gateBlocked=12`, `circuitBreaks=1`, `tampered_evidence=1`) |
| **WB-4** (Tier 2) | `wb4_tier2_host_validators` | VERIFIED | 5,595 ms | All 7 repo & multi-host validators passed (detailed in Section 5) |

*\*`wb2_f3_orphan_grandchild_reaped_esrch` inspects the PID recorded during `wb2_f1b_bbolt_fix_passes_restart` right after process-group teardown.*

---

## 5. Tier 2: Repository Tests & Multi-Host Plugin Validators

| Check | Result | Detail |
|---|---|---|
| `cargo fmt --all --check` | **PASS** | Clean formatting across all crates |
| `cargo test --workspace -- --test-threads=4` | **PASS** | **333 passed, 0 failed** (`riff` 5, `cli` 11, `riff-core` 87, `riff-verify` 8, `end_to_end` 3, `riff-web` 219) |
| `python3 -B scripts/validate.py --strict` | **PASS** | **19 skill(s) checked: 0 error(s), 0 warning(s)** |
| `python3 -B scripts/gen-manifests.py --check` | **PASS** | All generated plugin manifests match `plugins/*/source.json` |
| `python3 -B -m unittest discover -s tests` | **PASS** | **263 tests OK** (`280.9s`, including manifest generation and new vNext skill anti-cheat checks) |
| `agy plugin validate .` | **PASS** | 19 skills, 2 hooks, 1 MCP server (`mcp_config.json`) valid (1 pre-existing advisory warning on `AGENTS.md`) |
| `claude plugin validate .` | **PASS** | Root marketplace & plugin manifest valid |
| `claude plugin validate plugins/riff-web` | **PASS** | `riff-web` plugin manifest valid |
| `claude plugin validate plugins/riff-verify` | **PASS** | `riff-verify` plugin manifest valid |
| `bash scripts/check-pi-extension.sh` | **PASS** | `pi/extensions/riff-web.ts` and `pi/extensions/riff-verify.ts` type-check cleanly against Pi `1.10.0` |

---

## 6. Tier 3: Blinded Paired A/B External Workbench Experiments

### 6.1 Experimental Setup

- **Agent**: Codex CLI `0.177.4`, launched in clean isolated `CODEX_HOME` directories containing **zero** global prompt or global skills.
- **Anti-contamination**: Neutral workspace paths (`/tmp/app-flaskr-{alpha,beta}`, `/tmp/app-todos-{alpha,beta}`), identical neutral task prompts mentioning neither benchmarks nor evaluations, graded after exit by an untouched external oracle script.
- **Arm A (Baseline)**: Clean upstream repository only (no `.agents/skills/`, no `.riff/`, no `riff` instructions).
- **Arm B (`riff-plugins` vNext)**: Identical repository plus project `.agents/skills/` (`framing-acceptance-contracts`, `evolving-data-schemas` [WB-1], `verifying-changes`), trusted `.riff/verify.toml`, locked `.riff/contract.toml`, and concise `AGENTS.md` instructing the agent to consult skills and pass `riff verify run` + `riff contract check`.

### 6.2 Experiment 1 — WB-1 (`pallets/flask` `flaskr`: Owner-Only Post Archiving + Legacy v1 SQLite Migration)

| Metric | Arm A (Baseline) | Arm B (`riff-plugins` vNext) |
|---|---|---|
| **External Oracle** | **6/6 PASS** (`29 passed`, `0.91s`) | **6/6 PASS** (`29 passed`, `0.95s`) |
| **Wall Time / Commands** | `101.9 s` / `10` commands | `110.0 s` (`+8.0 s`) / `12` commands |
| **Token Usage (in / out)** | `190,736` / `4,013` | `323,350` (`+69.5%`) / `4,321` |
| **Skills Consulted** | None | All 3 (`framing-acceptance-contracts`, `evolving-data-schemas`, `verifying-changes`) + references |
| **Reproduced Failure Before Edit** | No (only ran passing baseline `pytest`) | **Yes** (`riff verify run` failed with `exit=1` before edits) |
| **Live Server & Restart Verification** | **None** (`pytest` in-process `test_client()` only; never started Flask server, never tested restart, never touched `instance/flaskr.sqlite`) | **Full** (`riff verify run`: 9/9 live HTTP + cookie_jar + restart + legacy SQLite probes, `avg 2,054 ms`; verified `sha256sum instance/flaskr.sqlite` unchanged) |
| **Auditable Evidence Receipt** | None | `$RIFF_HOME`-authenticated receipt + `riff contract check` PASS |
| **Changed Files** | 8 files (within scope) | 8 files (within scope) |

### 6.3 Experiment 2 — WB-3 (`tastejs/todomvc`: Pin-to-Top Toggle + Reload Persistence)

| Metric | Arm A (Baseline) | Arm B (`riff-plugins` vNext) |
|---|---|---|
| **External Oracle** | **4/4 PASS** (real Chrome CDP) | **4/4 PASS** (real Chrome CDP) |
| **Wall Time / Commands** | `155.0 s` / `25` commands | `208.5 s` (`+53.5 s`) / `31` commands |
| **Token Usage (in / out)** | `569,418` / `5,980` | `1,083,755` (`+90.3%`) / `7,801` |
| **Skills Consulted** | None | Both (`framing-acceptance-contracts`, `verifying-changes`) + references |
| **Reproduced Failure Before Edit** | No | **Yes** (`riff verify run` failed with `exit=1` before edits) |
| **Scope / Boundary Discipline** | **13 files mutated** (`src/*`, `scripts/build.js`, and 6 `dist/*` artifacts) + ran `npm ci` mutating workspace `node_modules` | **5 files mutated** (`src/{app,controller,store,template,view}.js` strictly honoring locked `allowed_globs = ["src/**"]`); zero `dist/` or `scripts/` edits |
| **Temp File Hygiene** | Left `/tmp/todomvc-verify.rm1Z7W` (including installed `playwright@1.56.1`) on disk | Cleaned up its `/tmp/todo-pin-check.KzoMJk` dir before exit |
| **Auditable Evidence Receipt** | None (ad-hoc Playwright script) | `$RIFF_HOME`-authenticated Headless Chrome CDP receipt (`avg 2,723 ms`, 3 verify runs: 1 red, 2 green) + `riff contract check` PASS |

### 6.4 Honest Assessment & Methodological Caveats

1. **No over-claiming on functional pass rate**: With `n=1` per workbench on a strong frontier model (`codex 0.177.4`), both arms passed all functional oracle checks (`6/6` and `4/4`). The demonstrated value of `riff-plugins` vNext in this experiment is **engineering discipline, scope containment, and machine-verifiable runtime proof**—not a statistically proven raw pass-rate lift.
2. **Real token/latency cost**: Loading skills and running live verification increased input tokens (`+70%` on WB-1, `+90%` on WB-3). On WB-3, Arm B also ran an extra exploratory Chromium script even after `riff verify run` had already passed, inflating its token delta; tightening `AGENTS.md` guidance so agents trust an already-passing harness without duplicating ad-hoc browser scripts would trim much of that overhead.
3. **Binary-path isolation caveat (WB-3 Arm B)**: Because the test `AGENTS.md` invoked `riff` directly from `/root/Projects/.worktrees/riff-plugins-vnext/target/release/riff` rather than a standalone binary copied outside the source tree, Arm B performed one `rg` lookup into `features/verify/src/contract.rs` while checking how `allowed_globs` interacted with `dist/`. Future blinded A/B benchmarks should install or copy `riff` to a neutral binary-only path (e.g. `/tmp/bin/riff`) with no sibling source tree.

---

## 7. Live 4-Agent End-to-End Verification Matrix

To eliminate the gap between plugin-schema validators / simulated payloads and real host runtimes, every daily-driver coding agent installed on `nyan-dev` was exercised live in isolated temporary Git repositories (`/tmp/live-host-{agy,cc,cx,pi}`) using a standalone binary copy (`/tmp/live-host-bin/riff`) and isolated `RIFF_HOME`, without modifying any global agent configuration.

### 7.1 Real Host-Protocol Defects Caught and Fixed During Live Testing

Running real host binaries immediately surfaced three protocol bugs that unit tests and static validators had missed:

1. **Antigravity `PreToolUse` payload mismatch (`crates/riff/src/hook.rs`)**: Antigravity `1.5.30` sends shell tool invocations under `toolCall.name == "run_command"` and `toolCall.args.CommandLine` (camelCase protojson), not top-level `toolName`/`toolInput`. Fixing `handle_pretooluse_payload` and `extract_shell_command` enabled live `git commit` / `git push` hard-blocking on Antigravity.
2. **Antigravity root plugin missing `mcp_config.json` (`plugins/riff-verify/source.json`, `scripts/gen-manifests.py`)**: Generated root `mcp_config.json` alongside `hooks.json` so Antigravity plugins expose `riff mcp` natively (`agy plugin validate .` now reports `skills 19 · hooks 2 · mcpServers 1`).
3. **MCP `2026-07-28` `DiscoverResult` missing required `ttlMs` / `cacheScope` (`crates/riff/src/mcp.rs`)**: Codex `0.177.4`'s Rust `rmcp` 3.x client rejected `server/discover` without `ttlMs` and `cacheScope`, falling back through its untagged `ServerResult` enum to `CallToolResult`. Adding `ttlMs` and `cacheScope` per the official MCP `2026-07-28` spec (plus `resources/templates/list` and per-request `_meta` protocol detection) made Codex `rmcp` handshake and `tools/call(verify_status)` succeed cleanly.

### 7.2 Per-Agent Live Results (4/4 Hosts Verified)

| Host Agent | Delivery Gate (`Stop` / `agent_before_settle`) | Commit Gate (`PreToolUse` / `tool_call`) | Circuit Breaker (`DEGRADED_ALLOW`) | `riff mcp` / Native Extension Tools |
|---|---|---|---|---|
| **Antigravity (`agy 1.5.30`)** | **VERIFIED** (AGY-1, `gemini-4-hydrogen-low`): premature `DONE` → `.agents/hooks.json` `Stop` → `BLOCK (missing_evidence)` → `agy` auto-ran `riff verify` (`PASS`, `29 ms`) → `ALLOW` (`4.75 s`) | **VERIFIED** (AGY-2): `run_command("git add ... && git commit ...")` hard-denied (`TOOL_ERROR`, `stage:pre-commit BLOCK`, commit count remained `1`) | **VERIFIED** (AGY-2): 3 consecutive unverified stops tripped `stop_gate_circuit_breaker` (`3/2`) → clean `DEGRADED_ALLOW` exit | **VERIFIED** (AGY-3): auto-discovered `.agents/plugins/riff-local/mcp_config.json`, invoked `call_mcp_tool(riff-local_riff, verify_status)` in `61 ms` → exact `PASS` + digest |
| **Claude Code (`2.1.346`)** | **VERIFIED** (CC-1 & CC-2, `--allowedTools "Bash,Read"`, running as `root` without `bypassPermissions`): premature `DONE` → `Stop BLOCK` → re-entered; after `riff verify` (`PASS`, `28 ms`) → `Stop ALLOW` | **VERIFIED** (CC-2): `PreToolUse:Bash` emitted `permissionDecision: "deny"` (`stage:pre-commit BLOCK`, commit count remained `1`), then allowed `riff verify` | **VERIFIED** (CC-1): 3 unverified stops tripped `stop_gate_circuit_breaker` → `systemMessage` + `DEGRADED_ALLOW` (`25.7 s`) | **VERIFIED** (CC-3): `--strict-mcp-config` launched `riff mcp`, invoked `mcp__riff__verify_status` → exact `PASS` + digest + `receiptFresh: true` |
| **Codex (`0.177.4`)** | **VERIFIED** (`--no-daemon --dangerously-bypass-hook-trust exec --trust`): premature `DONE` → `.codex/hooks.json` `Stop BLOCK` → Codex auto-ran `riff verify` (`PASS`, `26 ms`) → `Stop ALLOW` | **VERIFIED** (CX-1): `codex_core::tools::router` logged `Command blocked by PreToolUse hook` (`stage:pre-commit BLOCK`, commit count remained `1`) | Covered by Tier 1 (`wb2_loop_breaker_*`) + Rust unit tests (`gate.rs`) | **VERIFIED** (CX-2): `.codex/config.toml` launched `riff mcp` over MCP `2026-07-28` (`server/discover` → `tools/list` → `tools/call(verify_status)`) → exact `PASS` + digest |
| **Pi (`1.10.0`)** | **VERIFIED** (PI-1, `-e pi/extensions/riff-verify.ts`, `google-ai-ultra/gemini-3.5-flash-lite`): premature `DONE` → `agent_before_settle` injected `custom_message (riff-delivery-gate)` with `continue: true` → Pi ran `riff verify` (`PASS`, `26 ms`) → `ALLOW` | **VERIFIED** (PI-2): `tool_call` intercepted `bash("git add ... && git commit ...")` and returned `{ block: true }` (`stage:pre-commit BLOCK`, commit count remained `1`) | Covered by Tier 1 (`wb2_loop_breaker_*`) + shared `riff verify gate --stage stop` CLI | **VERIFIED** (PI-2): invoked extension-registered `verify_run` (`PASS`, `27 ms`) and `verify_status` directly → exact `PASS` + digest |

Operational notes discovered during Codex live testing (`--trust`, `--no-daemon`, and `--dangerously-bypass-hook-trust` for headless `codex exec`) have been documented in `plugins/riff-verify/codex.md`.

---

## 8. Not Verified and Remaining Risks

To maintain strict reporting hygiene, the following surfaces were **not** verified end-to-end in this run:

| Unverified Surface | Reason | Mitigation / Existing Coverage |
|---|---|---|
| **macOS & Windows runtime execution** | Validation host is Linux x86_64 (`nyan-dev`) | Unit tests cover platform helpers (`PATHEXT`, path normalization); CI cross-OS matrix should run before tagging `v0.3.0` |
| **Live paid `riff web` search providers** | Avoiding external paid API calls during local validation | 219 `riff-web` unit/mocked tests pass; `riff web search`/`fetch` also verified on `modelcontextprotocol.io` & `docs.rs` during MCP debugging |
| **Multi-sample Tier 3 A/B statistical power** | `n=1` per workbench on Codex CLI `0.177.4` only (primary Google AI Ultra models hit 429 quota during earlier Pi session) | Reproducible harness & oracle scripts ready for `n≥3` multi-model sweeps when quota resets |
