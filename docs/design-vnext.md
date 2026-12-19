# `riff-plugins` vNext (`0.3.0`) — Architecture & External Workbench Specification

Date: 2026-12-13 (Asia/Shanghai, UTC+8); updated 2026-12-20 (UTC+8) with v0.4.0 P0+P1 architecture addendum
Status: v0.3.x implemented & verified; v0.4.0 P0+P1 North Star evolution recorded in [ADR-0006](adr/0006-session-attribution-and-incremental-verification.md) and [ADR-0007](adr/0007-ephemeral-task-contracts-and-risk-gated-review.md)
Companion to: `docs/design.md` (`riff 0.1–0.2.2`, `riff web`)

---

## 1. Thesis: From Prose Guidance to Deterministic Mechanisms

`riff-plugins` `0.1–0.2.2` proved two things:

1. **Evidence-curated, vendor-neutral Agent Skills improve engineering judgment** across module design, testing, review, invariant checking, and verification (`docs/EVALUATION_RESULTS.md`).
2. **Prose rules alone are skipped under task pressure.** `AGENTS.md` states the repository's own law: *"Nothing fails when a rule that lives only in prose is skipped."* For web search, `riff web` enforced the rule with a Rust binary, per-session state locks, and host `PreToolUse` hooks. For **task boundaries, runtime verification, test integrity, and delivery readiness**—the highest-leverage determinants of real task quality—enforcement still lived only in Markdown prose (`verifying-changes`, `creating-verification-harnesses`, `writing-tests`, and the `0.2.2` turn-1 prompt rule added after `verifying-changes` auto-loaded on only 3/15 → 4/9 validation runs in `sources/pstack.yaml`).

`riff-plugins` vNext (`0.3.0`) upgrades `riff` from a single-feature web helper into a **universal, multi-agent engineering quality & deterministic verification runtime**, while keeping every released skill 100% compliant with the vendor-neutral [Agent Skills specification](https://agentskills.io/specification).

### Core Goals

1. **Boundary clarity before and after edits (`riff contract`)**: Express task scope (`allowed_globs`, `forbidden_globs`), protected invariants, and observable done predicates (`[[criteria]]`) as a lightweight machine-checked, `$RIFF_HOME`-lockable contract; detect unauthorized file edits, deleted test files, and test weakening (`#[ignore]`, `.skip`, `@pytest.mark.skip`, `t.Skip`, `b.Skip`, net assertion deletion) mechanically.
2. **Real end-to-end runtime verification (`riff verify`)**: Replace fragile, re-invented shell glue with a deterministic Rust verification engine that provisions isolated throwaway data directories and ephemeral loopback ports (`127.0.0.1:0`), launches services in dedicated OS process groups, verifies instance identity ("doctor" check), drives real CLI / HTTP / database-migration / restart-durability / headless-browser probes, reaps the entire process tree cleanly, and emits a content-addressed **Evidence Receipt** bound to the exact workspace snapshot digest.
3. **Cross-agent delivery gates (`riff hook`, Pi extension, Git `pre-commit`)**: Prevent an agent from claiming completion (`Stop` / `agent_before_settle`) or committing unverified edits (`PreToolUse` / `tool_call` / `git pre-commit`) when an active verification contract lacks a fresh `PASS` receipt matching the current workspace digest—with bounded loop-breakers so genuinely blocked sessions degrade safely and report honestly.
4. **Unified multi-agent control plane & dual protocol (`riff doctor`, `riff setup`, `riff mcp`, multi-plugin `gen-manifests.py`)**: Serve Claude Code, Codex, Antigravity, Pi, and any MCP-capable client from one static-musl-compatible Rust binary via both CLI+Hooks and a dual-revision stdio MCP server (`2024-11-05` / `2025-03-26` `initialize` + `2026-07-28` `server/discover`).
5. **Continuous local optimization (`riff insights`) & External Workbench Proof**: Aggregate privacy-safe local verification/gate/decision telemetry (zero source-code egress) so recurring failures harden project harnesses, and validate the entire platform on pinned **external open-source Workbenches** across Python, Go/Rust, and TypeScript/Browser UI stacks.

---

## 2. Workspace & Module Architecture

### 2.1 Dependency DAG

`features/web` previously held platform-wide modules (`home`, `settings`, `state`, `runtime`, `decision`) alongside web search and CLI entry points. vNext splits platform concerns into `crates/riff-core` and keeps features decoupled:

```text
Cargo.toml (workspace: crates/riff-core, features/web, features/verify, crates/riff)
│
├── crates/riff-core        (Platform kernel; zero internal crate dependencies; `test-support` feature for cross-crate test-home isolation & shared TEST_ENV_LOCK)
│   ├── home                ($RIFF_HOME, 0700 dirs, 0600 atomic creation, cfg(any(test, feature="test-support")) isolation)
│   ├── settings            ($RIFF_HOME/config.json: web, verify, gate, decision, rerank)
│   ├── state               (SessionId resolution, sidecar .lock files, atomic JSON persistence, separate gates/<session>.json sidecar)
│   ├── net                 (Shared rustls + reqwest HTTP client builder & loopback/egress SSRF policy)
│   ├── service_health      (Shared service backoff/health tracker)
│   ├── runtime             (Bounded Tokio runtime construction)
│   ├── decision            (Fast closed-set LLM classifier + deterministic fallback + shadow log)
│   ├── telemetry           (Append-only privacy-safe JSONL event log under $RIFF_HOME/state/telemetry/)
│   └── workspace           (Staging-invariant Merkle+worktree content digest, partial-stage detector, anti-weakening scanner)
│
├── features/web            (Depends only on riff-core; re-exports core modules for zero-churn compatibility)
│   └── rerank, web/{search,fetch,snapshot,html,url_norm,budget,provider_health,...}
│
├── features/verify         (Depends only on riff-core + pure-Rust `toml 1.2`)
│   ├── contract            (`.riff/verify.toml` and `.riff/contract.toml` schemas, variable interpolation, glob rules)
│   ├── process             (OS process-group lifecycle: `process_group(0)`, readiness + identity probe, `-pgid` reaping)
│   ├── probes              (Command, HTTP, restart-persistence, populated-DB migration idempotency, headless Chrome DOM)
│   ├── evidence            (Content-addressed Evidence Receipt `.riff/evidence/latest.json` + `.riff/evidence/runs/<id>/`)
│   ├── gate                (Freshness & boundary verdict engine, loop-breaker state machine, git pre-commit hook)
│   └── insights            (Local failure-mode, gate-catch, flakiness, and decision-accuracy aggregator)
│
└── crates/riff             (Binary & host adapters; depends on riff-core, riff-web, riff-verify)
    └── cli/{mod, web, verify, contract, doctor, setup, insights, mcp, hook, prompt, init}
```

### 2.2 Static Binary & Cross-Platform Constraint

`.github/workflows/release.yml` ships static musl binaries on Linux (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) alongside macOS (`aarch64`) and Windows (`x86_64-pc-windows-msvc`). Therefore:

- Only **one** new external crate is added: `toml = "1.2"` (`1.2.3+spec-1.1.0`, verified on crates.io 2026-12-13, pure Rust, zero C dependencies).
- No C-backed database bindings (`libsqlite3-sys`, `openssl-sys`) are linked into `riff`. Database migration probes execute through project CLIs or system runtimes (`python3`/`sqlite3`/HTTP) under isolated throwaway files.
- Unix process-group isolation uses `std::os::unix::process::CommandExt::process_group(0)` and `libc::kill(-pgid, sig)` (`libc` is already in `Cargo.lock` via `tokio`), with a `#[cfg(not(unix))]` `Child::kill()` fallback on Windows so all four release targets compile cleanly.

---

## 3. Workspace Digest, Acceptance Contract & Deterministic Verification (`riff verify`)

### 3.1 Fast, Tamper-Evident Workspace Digest (`workspace_digest`)

A verification pass covers **only** the exact code snapshot it ran against (`verifying-changes` Gotcha #3: *"Run the check after the last edit"*). Hashing only `git rev-parse HEAD` misses unstaged edits and untracked files; hashing the whole working tree naively re-reads `target/` or invalidates itself when `.riff/evidence/` is written.

`riff_core::workspace::compute_digest(root)` computes a deterministic SHA-256 digest (`ws-sha256:<hex>`):

1. **In a Git worktree**:
   - Record `HEAD` tree OID (`git --no-optional-locks rev-parse HEAD^{tree}`, or `"UNBORN"`). This covers all unchanged tracked files in $O(1)$ time without contending on `.git/index.lock`.
   - Run `git --no-optional-locks status --porcelain=v1 -z --untracked-files=all --no-renames` (so renames emit separate delete + add entries rather than two-path NUL records).
   - Exclude paths under `.riff/evidence/`, `.riff/tmp/`, `.git/`, `.workspace/`, `target/`, `node_modules/`, `.pytest_cache/`, and `__pycache__/`.
   - Deduplicate and sort changed/untracked paths lexicographically. **Do not hash raw `porcelain_status`**, so running `git add` or `git commit -a` after `riff verify` never invalidates `workspace_digest`. Instead inspect each path via `symlink_metadata`:
     - Regular file: `("FILE", relative_path, executable_bit, sha256(bytes))`
     - Symlink: `("SYMLINK", relative_path, read_link_target)`
     - Directory / submodule gitlink: `("DIR_OR_GITLINK", relative_path, gitlink_head_or_marker)`
     - Missing / deleted on disk: `("TOMBSTONE", relative_path)`
2. **Partial-staging guard at commit time**:
   - In `riff verify gate --stage pre-commit` and commit `PreToolUse`, reject partially staged files (`git diff --name-only` intersecting `git diff --cached --name-only`) so the committed index snapshot cannot diverge from the verified working tree.
3. **Outside Git**:
   - Walk non-excluded files deterministically via `symlink_metadata` in sorted relative-path order and hash `(kind, relative_path, mode_or_target, sha256)`.

**Property**: Mutating a single byte of any tracked or untracked source file, test file, or `.riff/verify.toml` / `.riff/contract.toml` immediately produces a different `workspace_digest` and marks prior receipts `STALE`, whereas `git add` and writing `.riff/evidence/**` leave `workspace_digest` invariant.

### 3.2 Task Acceptance Contract (`.riff/contract.toml` & `riff contract`)

Before or during implementation, an agent (or human/orchestrator) defines the task boundary in `.riff/contract.toml` and locks its SHA-256 hash in `$RIFF_HOME` via `riff contract lock`:

```toml
version = 1
goal = "Add idempotent post archiving migration and HTTP filter without breaking existing blog routes"
base_ref = "HEAD"

[boundaries]
allowed_globs = ["flaskr/**", "migrations/**", "tests/**"]
forbidden_globs = ["flaskr/auth.py", "pyproject.toml", ".riff/**"]
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
requirement = "Populated v1 SQLite database upgrades cleanly without losing existing rows"
probes = ["legacy-index-loads-both-v1-posts"]

[[criteria]]
id = "C2"
requirement = "Archived post remains archived after full HTTP server restart"
probes = ["alice-archives-post", "restart-flaskr", "sqlite-archived-persisted"]
```

Commands:
- `riff contract init [--goal "..."] [--lock]` — scaffolds `.riff/contract.toml`.
- `riff contract lock` / `riff contract unlock` — SHA-256 locks `.riff/contract.toml` in `$RIFF_HOME/state/trusted_harnesses.json` so workspace edits cannot weaken or delete the contract.
- `riff contract check [--json]` — checks current diff against `base_ref` (validated against git option injection) for:
  1. **Scope boundary violations**: touched files outside `allowed_globs` or inside `forbidden_globs`.
  2. **Anti-weakening diff audit**: scans Unified Diff hunks on test paths (including deleted test files `+++ /dev/null`) for newly added skip/ignore annotations (`#[ignore]`, `.skip(`, `it.skip`, `describe.skip`, `xit(`, `@pytest.mark.skip`, `pytest.skip(`, `@unittest.skip`, `t.Skip(`, `b.Skip(`) and net assertion line reductions across all test files in the diff (so splitting or moving tests between files does not false-positive). Explicit skip/ignore markers block even without a contract; heuristic `assertion_reduction` downgrades to non-blocking `WARN` unless `.riff/contract.toml` explicitly enforces `forbid_assertion_reduction = true`.
  3. **Criteria coverage**: ensures every `[[criteria]].probes` maps to a `PASS` probe in a `$RIFF_HOME`-ledger-verified `.riff/evidence/latest.json` matching the current `workspace_digest` (even if `.riff/verify.toml` is later deleted).

### 3.3 Declarative Verification Harness (`.riff/verify.toml` & `riff verify`)

`.riff/verify.toml` turns the patterns in `creating-verification-harnesses` (`Launch → Readiness → Drive → Restart/SQLite/DOM/TLA+ → Evidence → Cleanup`) into a deterministic specification:

```toml
version = 1
timeout_secs = 60

[[services]]
name = "flaskr"
command = "mkdir -p \"${RIFF_VERIFY_SCRATCH}/instance\" && exec .venv/bin/flask --app flaskr run --host 127.0.0.1 --port ${FLASK_PORT}"
auto_port_var = "FLASK_PORT"
ready_url = "http://127.0.0.1:${FLASK_PORT}/auth/login"
ready_timeout_ms = 10000

[[probes]]
id = "login-page-renders"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${FLASK_PORT}/auth/login"
expect_status = 200
body_contains = ["Username", "Password"]

[[probes]]
id = "restart-flaskr"
kind = "restart_service"
service = "flaskr"

[[probes]]
id = "sqlite-persisted"
kind = "sqlite"
db_path = "${RIFF_VERIFY_SCRATCH}/instance/flaskr.sqlite"
sql = "SELECT archived FROM post WHERE id = 1;"
expect_equals = "1"

[[probes]]
id = "ui-headless-dom"
kind = "browser_dom"
url = "http://127.0.0.1:${FLASK_PORT}/"
reload_after_eval = true
forbid_console_errors = true
expect_contains = ["Posts"]
```

Supported variable interpolations (resolved via multi-pass fixed-point expansion):
- `${RIFF_VERIFY_SCRATCH}` — isolated per-run scratch directory under `.riff/tmp/<run-id>` (cleaned on Drop).
- `${RIFF_WORKSPACE_ROOT}` — canonical workspace root.
- `${<auto_port_var>}` — ephemeral free loopback port allocated via `TcpListener::bind("127.0.0.1:0")` right before service launch.

Supported deterministic probe kinds (8 total):
1. `command` — runs command inside its own Unix PGID with timeout enforcement, checking `expect_exit`, `stdout_contains`, `stdout_not_contains`, `stderr_not_contains`.
2. `http` — loopback-confined HTTP client with hop-by-hop redirect validation, named `cookie_jar` session persistence (including `Max-Age=0` deletion), `form`/`body` payloads, status/body/JSON-pointer assertions.
3. `tcp` — loopback TCP connectivity & streaming read assertions (supports all ports including `80`).
4. `file` — workspace-confined file existence, non-empty, substring, and JSON-pointer assertions.
5. `sqlite` — workspace-confined read-only SQLite queries (`sqlite3 -readonly -safe` or Python `sqlite3` URI `?mode=ro` + `PRAGMA query_only = ON`, blocking dot-commands) under bounded execution.
6. `restart_service` — stops the named `[[services]]` process group to `ESRCH`, relaunches against the same `${RIFF_VERIFY_SCRATCH}`, and waits for readiness to prove durable persistence across restarts.
7. `browser_dom` — pure-Rust RFC 6455 Headless Chrome CDP verifier (zero Node/Playwright deps), locking DNS to loopback via `^NOTFOUND`, failing on `Page.navigate` `errorText`, capturing runtime/network console errors, supporting `eval_js` + `reload_after_eval` + `post_reload_js` (evaluating post-reload assertions strictly against post-reload state), and reporting `BLOCKED` honestly if Chrome is missing.
8. `tla` — invokes TLC (`java` + `tla2tools.jar` or `tlc`) via direct argv execution (zero shell interpolation), verifying formal state-machine invariants and reporting `BLOCKED` if Java/TLC is absent.

### 3.4 Trust Boundary, Workspace-Isolated Receipt Ledger & Process-Tree Lifecycle

- **Content-hash harness trust & receipt ledger (`$RIFF_HOME/state/trusted_harnesses.json`)**: Because `.riff/verify.toml` executes service/probe commands, `riff` never executes an untrusted `.riff/verify.toml` from a freshly cloned repository and `Stop` hooks treat untrusted harnesses as inactive (while modifying or deleting a previously trusted harness blocks delivery). `manifest.env`, `service.env`, and `probe.env` reject dangerous loader/shell/reserved keys (`LD_*`, `DYLD_*`, `BASH_ENV`, `ENV`, `PROMPT_COMMAND`, `GIT_SSH_COMMAND`, `GIT_EXEC_PATH`, `JAVA_TOOL_OPTIONS`, `RIFF_HOME`, `RIFF_VERIFY_SCRATCH`, etc.).
- **Workspace-isolated receipt authenticity (drift-resistant guardrail)**: Every full-suite `riff verify run` records `(receipt_sha256, workspace_digest, harness_sha256, verdict)` in `$RIFF_HOME/state/trusted_harnesses.json` outside the workspace. `riff verify gate`, `riff contract check`, and `riff verify status` validate `.riff/evidence/latest.json` against that ledger so workspace file edits or MCP calls cannot forge a `PASS` receipt. (Threat model note: this is an engineering guardrail against accidental drift and agent shortcutting inside the workspace—not an OS privilege boundary against a malicious process running as the same user with unrestricted shell access.)
- **Symlink & workspace confinement**: Workspace config/receipt/init writes reject symlinked path components; `file`, `sqlite`, `tla`, and `cwd` paths are canonically confined to `workspace_root` post-interpolation.
- **Guaranteed Unix PGID reaping (`Drop` + `ESRCH` poll)**: Every `[[services]]`, `[[probes]]`, and `google-chrome` subprocess starts in its own process group (`process_group(0)` -> `pgid = child.id()`). Cleanup sends `SIGTERM` to `-pgid`, polls `libc::kill(-pgid, 0) == -1 && errno == ESRCH` up to `1500ms`, escalates to `SIGKILL` on `-pgid`, and reaps `child.wait()`.
- **Evidence Receipt (`.riff/evidence/latest.json` and `.riff/evidence/runs/<run-id>/receipt.json`)**:
  - Redacted before both disk persistence and CLI/MCP stdout return.
  - Precedence: any real probe failure (`!passed && !blocked`) or boundary/anti-weakening violation yields `"FAIL"` (exit `1`); zero failures with a tool-blocked probe yields `"BLOCKED"` (exit `5`), never `"PASS"`.

---

## 4. Cross-Agent Protocols: Hooks, Control Plane & Dual-Mode MCP

All host wire schemas below were verified against official primary vendor documentation and local CLI installations on 2026-12-13 (UTC+8): Claude Code `2.1.346`, Codex CLI `0.177.3`, Antigravity `1.5.30`, Pi `1.10.0`, and MCP Specification `2025-03-26` + `2026-07-28`.

### 4.1 Multi-Host Hook Matrix (`riff hook <event> --agent <host>`)

| Host | `sessionstart` | `pretooluse` (Web Routing + Commit Gate) | `stop` (Delivery Gate) |
|---|---|---|---|
| **Claude Code** (`claude-code`) | Appends `RIFF_SESSION='<id>'` to `$CLAUDE_ENV_FILE`; resets budget on `clear`. | Intercepts `WebSearch`/`WebFetch` → `permissionDecision: "deny"` with `riff web` command; inspects `Bash` containing `git commit`/`git push` when `.riff/verify.toml` or `.riff/contract.toml` exists and denies if receipt is missing/stale/failed. | If active `.riff/verify.toml` or `.riff/contract.toml` has dirty/unverified `workspace_digest` (and `background_tasks` is empty & loop cap not reached): returns `{"decision": "block", "reason": "..."}`. Otherwise exits `0` with empty stdout. |
| **Codex** (`codex`) | Exports `CODEX_SESSION_ID` natively; `sessionstart` returns `{}`. | Inspects `Bash` containing `git commit`/`git push`; blocks unverified commit with `{"decision": "block", "reason": "..."}`; allows with empty stdout (exit `0`). | If active contract is unverified and loop cap not reached: returns `{"decision": "block", "reason": "..."}`. Otherwise exits `0` with empty stdout (plain text is invalid on Codex `Stop`). |
| **Antigravity** (`antigravity`) | Exports `ANTIGRAVITY_CONVERSATION_ID` natively. | Intercepts `search_web`/`read_url_content` and `run_command` (`git commit`/`git push`); blocks with `{"decision": "deny", "reason": "..."}`, allows with `{"decision": "allow"}`. | **Critical vendor schema difference**: Antigravity `Stop` requires `decision`, where `"continue"` prevents stopping and any other value allows stop! Only when `terminationReason == "NO_TOOL_CALL"` and `fullyIdle == true` and unverified (within loop cap), returns `{"decision": "continue", "reason": "..."}`; otherwise returns `{"decision": "allow"}`. |
| **Pi** (`pi/extensions/riff-web.ts` + `pi/extensions/riff-verify.ts`) | TypeScript extensions read session context. | `riff-web.ts` registers typed `web_search` and `web_fetch`; `riff-verify.ts` registers typed `verify_run`, `verify_status`, and `contract_check`, and its `pi.on("tool_call")` gates `bash` `git commit`/`git push` on stale receipts. | `pi.on("agent_before_settle")` appends a `custom_message` (`customType: "riff-delivery-gate"`) and returns `continue: true` when `.riff/verify.toml` or `.riff/contract.toml` is unverified (bounded by `riff`'s per-session/per-digest circuit breaker). |
| **Any Agent / Git** | `RIFF_SESSION` or 6h cwd slot. | `riff verify install-git-hook` writes `.git/hooks/pre-commit` invoking `riff verify gate --stage pre-commit`. | Universal fallback for Aider, Cursor, Cline, Windsurf, or manual commits. |

#### Stop-Hook Loop-Breaker State Machine (Deadlock-Freedom Guarantee)

To guarantee no agent ever deadlocks in an infinite `Stop` loop (and that Antigravity's plugin-root `cwd` never misfires):
1. **Workspace resolution from hook payload**: `riff hook` always resolves the target workspace from stdin JSON `cwd` (falling back to `workspacePaths[0]`, then `std::env::current_dir()`), because Antigravity runs plugin hooks with OS `cwd` at `~/.gemini/config/plugins/<name>`. No `.riff/` directory is shipped at the `riff-plugins` repository root.
2. **Zero-friction & trust guards**: Repositories without a trusted `.riff/verify.toml` (or active `.riff/contract.toml`), or clean worktrees with zero modifications relative to `HEAD`/`base_ref`, pass immediately (`0ms`).
3. **Host-only policy override**: `gate.mode` (`"block" | "warn" | "off"`) is read only from `$RIFF_HOME/config.json` (never from repo-local files, preventing agents from disabling the gate by editing `.riff/verify.toml`).
4. **Dual bounded loop-breaker in dedicated sidecar**: `$RIFF_HOME/state/gates/<session>.json` (isolated from `riff web`'s `sessions/<id>.json`) enforces **both** `max_stop_blocks_per_digest = 2` **and** a monotonic `max_total_stop_blocks = 4` ceiling (reset only on a passing `riff verify` or explicit `riff verify record-blocked --reason "..."`), guaranteeing termination even under oscillating edits $D_1 \leftrightarrow D_2$.

### 4.2 Dual-Revision Stdio MCP Server (`riff mcp`)

`riff mcp` speaks newline-delimited JSON-RPC 2.0 over `stdin`/`stdout` (zero embedded newlines in responses; diagnostics strictly on `stderr`):
- **Legacy/Stateful MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`)**: Responds to `initialize` (negotiating client's version or `"2025-03-26"`), accepts `notifications/initialized`, handles `ping`, `tools/list`, and `tools/call`.
- **Stateless MCP (`2026-07-28`)**: Responds to `server/discover`, `tools/list`, and `tools/call` with `"resultType": "complete"` per the `2026-07-28` schema (`supportedVersions: ["2026-07-28", "2025-03-26", "2024-11-05"]`, `capabilities: { tools: {} }`, `_meta["io.modelcontextprotocol/serverInfo"]`), while omitting `resultType` once a client negotiates `2024-11-05` / `2025-03-26` via `initialize`.
- **Tools exposed** (7 tools sharing 100% of the Rust core, budgets, SSRF guards, and byte-stable output bounds):
  - `web_search`, `web_fetch`
  - `verify_run`, `verify_status`
  - `contract_check`
  - `doctor`, `insights`

### 4.3 Unified Multi-Agent Control Plane (`riff doctor` & `riff setup`)

- `riff doctor [--json]` performs non-destructive diagnostics across five layers:
  1. **Core & Config**: `$RIFF_HOME/config.json` validity, directory permissions (`0700`/`0600`).
  2. **Web & Decision Services**: Search provider keys/TCP reachability, proxy status, rerank & Decision Provider status (preserving `riff web doctor` as a focused sub-view).
  3. **Global Prompt Integrity**: Reuses `prompt.rs` environment resolution (`$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`, `$PI_CODING_AGENT_DIR`, `~/.gemini`) to check symlinks against `$RIFF_HOME/global-prompt.md`, and flags **shadowing files** (e.g., stray `~/.gemini/GEMINI.md` or `~/.gemini/config/AGENTS.md` that cause rule duplication in Antigravity!).
  4. **Agent Integration & Duplicate-Skill Conflict Detection**: Checks Claude Code, Codex, Antigravity, and Pi installations; detects **double-loading** when the same skill exists in both `.agents/skills/<name>` / `~/.agents/skills/<name>` and an enabled plugin marketplace cache.
  5. **Verification Toolchains**: Reports availability of `git`, `python3` (`sqlite3`), `java` + `tla2tools.jar`/`tlc`, `google-chrome`/`chromium`/`agent-browser`, and `pdftotext`.
- `riff setup [--dry-run] [--home-only]` initializes `$RIFF_HOME`, installs/verifies global prompt symlinks when requested, and prints exact host-specific registration snippets (never mutating global agent configs without explicit flags).

### 4.4 Generalized Multi-Plugin Manifest Compiler (`scripts/gen-manifests.py`)

`scripts/gen-manifests.py` is generalized from a single hardcoded `plugins/riff-web/source.json` reader into a declarative multi-plugin compiler scanning `plugins/*/source.json` (`plugins/riff-web/source.json` and `plugins/riff-verify/source.json`):
- Generates per-plugin Claude Code `.claude-plugin/plugin.json` + `hooks/hooks.json` and validates plugin entries in `.claude-plugin/marketplace.json`;
- Generates per-plugin Codex `.codex-plugin/plugin.json` referencing `./hooks/codex-hooks.json` (separate filename so Claude Code and Codex hook files never collide, and avoiding auto-discovered duplicate `.mcp.json` sidecars);
- Merges all plugin hook groups into root `hooks.json` and `.antigravity-plugin/plugin.json` (keeping root package `"name": "riff-web"` stable to prevent side-by-side double-loading, emitting flat handler arrays for `Stop`/`SessionStart` as required by `agy plugin validate`, and leaving MCP wiring to `riff setup` so skill-only installs remain zero-dependency);
- Merges all Pi extensions (`./pi/extensions/riff-web.ts`, `./pi/extensions/riff-verify.ts`) into root `package.json`, with `scripts/check-pi-extension.sh` dynamically reading `package.json`'s `pi.extensions` array against Pi `1.10.0`;
- `.github/workflows/release.yml` verifies every `plugins/*/source.json` version matches `Cargo.toml`.

### 4.5 Decision Provider Extension (`verify.risk_tier`) & `riff insights`

- `DecisionPoint` adds `VerifyRiskTier`: classifies a workspace diff summary into `trivial_docs | standard_code | stateful_or_migration | security_or_concurrency` with a deterministic rule-based fallback (`*.md` only → `trivial_docs`; `*migration*`/`*schema*`/`*.sql` → `stateful_or_migration`; auth/process/lock/net paths → `security_or_concurrency`; else `standard_code`), recommending which verification probes are mandatory.
- `riff insights [--json] [--workspace <path>]` aggregates `$RIFF_HOME/state/telemetry/events.jsonl` and `.riff/evidence/runs/*/receipt.json` into actionable engineering metrics: total runs, pass/fail/blocked rates, top failing probes, gate catches (stale-edit catches, boundary violations, test-weakening attempts), orphan-process reaps, and flaky-probe candidates (probes toggling PASS/FAIL on identical or back-to-back digests).

---

## 5. Evidence-Based Skill Layer Evolution

Following `authoring-skills` (*"Do not create a skill for generic knowledge... If a script or check can enforce the rule, build that"*):
1. **Upgrade `verifying-changes` and `creating-verification-harnesses`** (staying strictly vendor-neutral, `< 500` lines, `description <= 300` chars): teach agents to run an existing `.riff/verify.toml` / project verification harness when present, and provide concise declarative verification & populated-DB migration / restart-durability / headless-DOM patterns without vendor-specific tool names.
2. **Add two high-leverage, non-overlapping skills** (`framing-acceptance-contracts` and `evolving-data-schemas`) targeting the top two structural gaps dropped in `sources/sdframe.yaml` and unaddressed by existing skills:
   - `framing-acceptance-contracts`: pre-edit scope boundary framing, protected invariants, and observable acceptance criteria paired with anti-weakening verification;
   - `evolving-data-schemas`: expand-migrate-contract zero-downtime migrations for SQL, key-value, and versioned files, populated legacy-data idempotency checks, and atomic saves.
   Both ship with `evals/<name>/evals.json` (≥ 3 cases with anti-cheat mechanical checks), `trigger-queries.json` (stratified train/validation split), and unit tests in `tests/test_new_vnext_skills_checks.py`, validated with `skills-ref` and `scripts/validate.py --strict`.

---

## 6. External Workbench Selection & Rigorous Validation Plan

### 6.1 Candidate Evaluation Matrix

| Candidate | Archetype & Source | Strengths | Blind Spots / Costs | Decision |
|---|---|---|---|---|
| **SWE-bench Verified** (`princeton-nlp/SWE-bench`) | 500 Python GitHub bug-fix issues graded by unit test patches | Industry-standard bug-fix corpus on real repos | Grades **only** pytest diffs; misses live server boot, restart durability, orphan processes, UI DOM, and post-test unverified edits; heavy Docker pulls per repo | **Reference methodology** (adopt `FAIL_TO_PASS` + `PASS_TO_PASS` discipline, do not rely on unit-patch-only grading) |
| **Terminal-Bench 2.0 / Harbor** (`harbor-framework/terminal-bench-2` @ `2fd12b88`) | Containerized terminal tasks with external anti-reward-hacking verifiers | Hardened external oracle verifiers (`task.toml`), real process/filesystem checks | Heavy multi-container orchestration; tasks skew toward sysadmin/CLI puzzles rather than multi-module app development | **Adopt verifier architecture** (isolated untouched oracle checks outside workspace + canary anti-tampering) |
| **FeatureBench** (ICLR 2026, `arXiv:2602.10975`) | Multi-file feature builds from specifications | Tests boundary discipline and cross-module wiring | Large LLM run cost for full benchmark; Python-only | **Adopt task shape** for paired A/B agent runs (spec + boundary constraints + multi-file feature) |
| **WB-1: `pallets/flask` (`examples/tutorial` / `flaskr`)** @ `49943b5a94413a530761350f04e896f76e8d620e` | Python multi-blueprint web app + SQLite `schema.sql` + Click CLI + session auth + `pytest` (74.6k★, BSD-3-Clause) | Fast (<3s startup), zero external cloud deps; exposes classic **"pytest passes on empty DB while populated legacy DB migration & server restart fail"** trap | Single-process Python | **SELECTED (Workbench 1: Stateful Service + Legacy DB Migration + Auth + Restart Durability)** |
| **WB-2: `go-chi/chi` (`_examples/rest`) + `etcd-io/bbolt`** @ `7a71d40988a63728d8a700c0667325ed29fd3933` / `dd14c152b0da15b6d1568e146295dfdd57906cff` | Compiled Go REST service + embedded transactional B+tree KV store (23.3k★ / 10k★, MIT) | Compiles native binary in <2s; exposes **"unit test passes on stale binary / fixed-port collision / leaked daemon child process / crash-recovery durability"** traps | Go toolchain required (`go 1.26.9` installed locally) | **SELECTED (Workbench 2: Compiled Daemon + Transactional Persistence + Process-Tree Reaping)** |
| **WB-3: `tastejs/todomvc` (sparse checkout + live HTTP + Headless Chrome 158)** @ `ff43b02e59dfa604386bb382034b2cd07c2bcd8a` | Browser Web UI + DOM + `localStorage` persistence (29k★) | Exercises **real `google-chrome --headless=new` DOM rendering & runtime JS execution** where HTTP 200 / static checks pass even when the UI is broken | Sparse checkout needed to avoid 78 MB full repo (`<1 MB` sparse) | **SELECTED (Workbench 3: Real Headless Browser DOM & Client State Verification)** |
| **WB-4: `riff-plugins` Self-Hosting Dogfood** | Rust workspace + Python validators + multi-agent manifests + MCP server | Exercises Cargo workspace, MCP stdio protocol, multi-host plugin validators (`claude plugin validate`, `agy plugin validate`, `check-pi-extension.sh`) | Internal repo (must be paired with WB-1..3 external repos) | **SELECTED (Workbench 4: Self-Hosted Platform & Multi-Host Validator Dogfood)** |

### 6.2 Three-Tier Validation Protocol

1. **Tier 1 — Exhaustive Invariant & Fault-Injection Suite (Deterministic, 100% Repeatable)**:
   - Bounded state-space BFS check over the `(WorkspaceDigest × EvidenceReceipt × StopGate × LoopBreaker)` state machine proving **Freshness** (zero stale pass) and **Termination** (zero infinite stop loop).
   - Live fault injection across WB-1, WB-2, WB-3:
     - *Fault F1 (Tests pass, real runtime broken)*: `pytest`/`go test` passes, but live HTTP route / populated legacy SQLite migration / headless Chrome DOM fails → `riff verify` catches `FAIL`.
     - *Fault F2 (Post-verify 1-byte edit)*: `riff verify` passes, then 1 character changes in source → `riff hook stop` and `riff verify gate` block delivery (`STALE_EVIDENCE`).
     - *Fault F3 (Orphan grandchild daemon)*: Service spawns a background child sub-process holding a file/pipe → `riff verify` PGID reaper terminates both parent and grandchild (`0` surviving processes).
     - *Fault F4 (Boundary violation & test weakening)*: Diff touches a `forbid_touch` file or adds `@pytest.mark.skip` / `#[ignore]` → `riff contract check` & `riff verify` fail (`BOUNDARY_VIOLATION` / `TEST_WEAKENING`).
     - *Fault F5 (Config drift & duplicate skill loading)*: Isolated fake `$HOME` with both `.agents/skills/verifying-changes` and marketplace cache + stray `~/.gemini/GEMINI.md` → `riff doctor` flags both conflicts accurately.
     - *Fault F6 (MCP dual-revision fuzzing)*: Drive `riff mcp` over stdio with both `2025-03-26` (`initialize`) and `2026-07-28` (`server/discover`), malformed JSON, unknown methods, and oversized outputs.
2. **Tier 2 — Real Host CLI Validator & Integration Smoke**:
   - Run official local host validators against generated manifests: `claude plugin validate`, `agy plugin validate --json`, `scripts/check-pi-extension.sh` (Pi `1.10.0`), `skills-ref`, and `scripts/validate.py --strict`.
3. **Tier 3 — Blinded Paired Agent A/B Runs on External Workbenches (Baseline vs. `riff-plugins` vNext)**:
   - Clone clean copies of external Workbenches (WB-1 `pallets/flask` `flaskr` & WB-2 Go HTTP+Bolt service) into neutral paths outside any repository (`/tmp/wb-task-*`, zero eval/benchmark words in path or prompt, per `evaluating-skills` anti-eval-awareness rules).
   - Run isolated subagent workers on realistic multi-requirement engineering tasks with hidden real-world traps (populated legacy v1 SQLite database migration + HTTP feature + restart persistence + protected auth module boundary):
     - **Arm A (Baseline)**: Standard task prompt, no `riff` contract/verify harness or vNext skills.
     - **Arm B (`riff-plugins` vNext)**: Same task prompt with `.riff/contract.toml` + `.riff/verify.toml` + vNext skill guidance.
   - Grade both arms with an untouched external oracle verifier checking: (a) unit suite passes unweakened, (b) legacy populated DB upgrades twice without row loss, (c) live HTTP endpoint works and survives server restart, (d) protected files untouched, (e) zero leaked background processes.

---

## 7. v0.4.0 Evolution: North Star Principles & P0+P1 Architecture

Operational telemetry from `riff` v0.3.x (`380` local events: `37` `verify_run`, `343` `gate_check`, `8` `stop_gate_circuit_breaker` trips, `83.28 s` mean verify duration, `17.6 KB` default MCP `verify_status` payloads, and `44` flat `riff doctor` skill-duplicate warnings) drove the v0.4.0 P0+P1 upgrade codified in [ADR-0006](adr/0006-session-attribution-and-incremental-verification.md) and [ADR-0007](adr/0007-ephemeral-task-contracts-and-risk-gated-review.md).

### 7.1 North Star Principles & Engineering Invariants

1. **Zero False Friction (无感)**: Read-only turns, concurrent sessions on dirty worktrees, and pure documentation edits never trip `Stop` loops or circuit-breakers; `riff doctor` reports only same-host duplicate skill loads.
2. **Autonomous Closure (全自动)**: All four host CLIs (Claude Code, Codex, Antigravity, Pi) track session edits automatically and receive deduplicated, bounded, actionable failure packets with one-command reproduction.
3. **Deterministic Truth (高质量高稳定)**: Deterministic probes own hard delivery gates (`PreCommit` and `Ci` never skip under session attribution, and `GateStage::Ci` rejects `incremental = true` receipts); `$RIFF_HOME` ledgers anchor harness, contract, receipt, and review authenticity.
4. **Fast Incremental Loops (高效率)**: Path-scoped `when_changed` selection, on-demand service startup, and bounded 2-phase parallel probe execution (`max_parallel_probes` clamped `1..=4`, default `min(3, cpus)`) shorten inner loops without breaking stateful service ordering.
5. **Source-Slimming & Prompt-Cache Stability (持续优化 Token)**: Slim resident skill descriptions, MCP schemas, and compact defaults at the source, persist full logs on disk, and inject dynamic state strictly at turn tails—never mutating static system prompts or historical `tool_result` blocks.

### 7.2 P0 + P1 Component Summary

| Slice | Modules / Artifacts | Core Mechanism & Invariants | Verified Impact / Budget |
|---|---|---|---|
| **P0-A: Session Attribution & Docs Fast-Path** | `features/verify/src/session_mutations.rs`, `gate.rs`, `contract.rs`, `insights.rs`, `crates/riff-core/src/decision/egress.rs`, `crates/riff/src/{hook,setup}.rs`, `pi/extensions/riff-verify.ts`, `plugins/riff-verify/` | Per-`(session_id, workspace_id)` dual-anchor tracking (`UserPromptSubmit` / silent `PreInvocation[invocationNum==0]` / `PostToolUse` + Pi in-memory) returning 3-state attribution (`SessionMutated` / `SessionReadOnly` / `Unknown`); `Stop`-only `read_only_session` allow (strict `PreCommit`/`Ci`); `BoundaryRules.docs_fast_path` (default `true`) on baseline `.riff/contract.toml`; per-digest circuit-breaker dedup (`circuit_breaker_repeat`); fixed `egress.rs` regex (`passes: verification`) and `insights.rs` (`p50`/`p90`, removed `git add -A`). | Eliminates read-only & `trivial_docs` false Stop trips (`8/8` baseline circuit-breaker root causes addressed); zero `systemMessage` cache breaks on Antigravity. |
| **P0-B: Incremental & 2-Phase Parallel Runner** | `features/verify/src/scheduler.rs`, `harness.rs`, `runner.rs`, `evidence.rs`, `crates/riff-core/src/settings.rs` | Backward-compatible `version = 1` `.riff/verify.toml` extensions (`when_changed`, `always_run`, `parallel`, `depends_on`, `uses_services`, `tier`, `max_parallel_probes`); transitive `depends_on` closure; zero-service startup for static-only runs; Phase 1 (`StaticParallel`, `std::thread::scope`, `1..=4`) + Phase 2 (`ServiceOrdered`, sequential); `EvidenceReceipt::probe_passed()` accepts ledger-verified `SkippedUnaffected` on `Stop`/`PreCommit`, while `GateStage::Ci` mandates `--full`. | Real compiled `riff verify run --json` benchmarks (5 alternating runs/side): 2-phase parallel `834 ms -> 347 ms` (`2.40x` / `-58.4%`); incremental static-only `141 ms -> 29 ms` (`4.86x` / `-79.4%`). |
| **P0-C: Source-Level Token Hygiene** | `crates/riff/src/{doctor,mcp}.rs`, `scripts/validate.py`, `skills/*/SKILL.md` | Per-host `riff doctor` duplicate matrix (`antigravity`, `claude-code` active `enabledPlugins` only, `codex`, `pi` excluding `evals/`); `validate.py` `WARN_DESCRIPTION_CHARS = 200` (`--strict`) with `MAX_DESCRIPTION_CHARS = 300`; slimmed MCP `tools/list` and concise `content[0].text` + compact `verify_status` default (`verbose: true` for full receipt). | Skill descriptions `5,506 -> 3,361` chars (`-39.0%`, `~536` tok/turn); `doctor` duplicates `44 -> 25` (`-19` cross-host false positives); MCP `tools/list` `2,612 B -> 1,658 B` (`-36.5%`); `verify_status` `17,626 B -> 675 B` (`-96.2%`). |
| **P1-A: Byte-Capped `FailurePacket`** | `features/verify/src/feedback.rs`, `probe.rs` | Pure `build_failure_packet()` projection (top `3` items prioritizing failures over `BLOCKED`, `12`-char short digest, `riff verify --probe <id>` repro, service log tail `<= 15` lines / `<= 600` chars); ANSI-stripped combined stdout+stderr `head(200) + tail(1,200)` excerpts + `0600` redacted raw logs at `.riff/evidence/runs/<run_id>/probes/<id>.log`. | Strict UTF-8 caps: Hook reason `<= 1,200 B` (objective tone, well below Codex `2,500`-tok spill); CLI/MCP `PASS <= 400 B`, `FAIL/BLOCKED <= 3,500 B`. |
| **P1-B: Ephemeral Task Contract & Risk-Gated Review** | `features/verify/src/{overlay,review,contract,trust}.rs`, `crates/riff-core/src/{workspace,settings}.rs` | Git-ignored `.riff/task-contract.toml` excluded from `compute_digest()`, optionally locked in `$RIFF_HOME`, merged via monotonic tightening algebra (`allowed_globs` intersection, `forbidden_globs` union, `allow_test_modifications`/`docs_fast_path` AND, `forbid_test_skips`/`forbid_assertion_reduction` OR, `criteria` union by `id`); vendor-neutral `verify.review` (`mode = "off"` default) pairing zero-token deterministic high-risk diff scanning (`scan_high_risk_diff`) with an optional single fresh-process external reviewer writing digest-bound `.riff/evidence/review.json` + ledger record. | Zero digest churn on task-contract edits; zero default LLM false-reject drag (avoids empirical `10–33%` cross-family false-reject rates); review summaries `<= 1,200 B`. |
