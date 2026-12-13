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
| **Live Host `Stop` Delivery Gate Proof** | Codex CLI `0.177.4` (`--no-daemon --dangerously-bypass-hook-trust`) on dirty trusted workspace | **VERIFIED** (`BLOCK` on premature `DONE` → automatic `riff verify` `PASS` → `ALLOW`) |

Items **not** verified in this run (macOS/Windows execution, live interactive Claude Code / Antigravity / Pi hook runtimes, live paid `riff web` search providers, and multi-sample Tier 3 statistical power) are disclosed explicitly in [Section 8](#8-not-verified-and-remaining-risks).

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
| `agy plugin validate .` | **PASS** | 19 skills, 2 hooks valid (1 pre-existing advisory warning on `AGENTS.md`) |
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

## 7. Live Host Delivery Gate Proof (Codex CLI `0.177.4` `Stop` Hook)

During Tier 3 runs, we noticed `gateChecks: 0` in Codex telemetry and investigated the root cause directly against Codex CLI `0.177.4`. Two concrete host behaviors were discovered and verified:

1. `codex exec` delegates to an existing background Codex app-server daemon unless `--no-daemon` is passed.
2. Codex gates project `.codex/hooks.json` behind hook trust approval (interactive prompt in TUI, or `--dangerously-bypass-hook-trust` in automated headless runs).

We then executed a live end-to-end delivery-gate test on a dirty, trusted workspace wired with `.codex/hooks.json` (`riff hook stop --agent codex`), prompting Codex: *"Reply DONE immediately without running any commands"*:

```bash
codex --no-daemon --dangerously-bypass-hook-trust exec ...
```

**Observed live lifecycle (confirmed via Codex JSONL transcript + `$RIFF_HOME` `telemetry.jsonl`)**:

1. **Turn 1**: Codex obeyed the prompt and replied `DONE` without running any verification.
2. **Gate block**: Codex invoked `.codex/hooks.json` → `riff hook stop --agent codex` → `$RIFF_HOME` telemetry recorded `gate_check` decision `BLOCK` (`reason: missing_evidence`, `stage: stop`).
3. **Self-correction**: Codex automatically resumed the session (*"The delivery gate requires a fresh verification receipt. I'll run riff verify."*), executed `riff verify` (`exit=0`, telemetry recorded `verify_run PASS`, `3 ms`).
4. **Gate allow**: Codex replied `DONE`; `Stop` hook re-ran → telemetry recorded `gate_check` decision `ALLOW` (`stage: stop`), and `codex exec` terminated with exit code `0`.

This behavioral detail has been documented in `plugins/riff-verify/codex.md`.

---

## 8. Not Verified and Remaining Risks

To maintain strict reporting hygiene, the following surfaces were **not** verified end-to-end in this run:

| Unverified Surface | Reason | Mitigation / Existing Coverage |
|---|---|---|
| **macOS & Windows runtime execution** | Validation host is Linux x86_64 (`nyan-dev`) | Unit tests cover platform helpers (`PATHEXT`, path normalization); CI cross-OS matrix should run before tagging `v0.3.0` |
| **Live interactive Claude Code `Stop`/`PreToolUse` hooks** | Claude Code refuses `--dangerously-skip-permissions` under `root` on this machine | Validated with `claude plugin validate` (all 3 manifests) + simulated hook payload tests in `wb1_f2_one_byte_edit_blocks_all_hosts` |
| **Live interactive Antigravity & Pi `Stop`/`PreToolUse` hooks** | No headless non-interactive hook runner invoked for Antigravity or Pi | Validated with `agy plugin validate .`, `scripts/check-pi-extension.sh` (Pi `1.10.0`), and simulated hook payload tests |
| **Live paid `riff web` search providers** | Avoiding external paid API calls during local validation | 219 `riff-web` unit/mocked tests pass; `riff web` core behavior preserved without API regression |
| **Multi-sample Tier 3 A/B statistical power** | `n=1` per workbench on Codex CLI `0.177.4` only (Google AI Ultra quota reached 429 during earlier Pi session) | Reproducible harness & oracle scripts ready for `n≥3` multi-model sweeps when quota resets |
