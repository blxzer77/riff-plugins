# ADR-0009: Autonomous Multi-Tab Browser Verification Engine, Route Coverage Guard, and Dual-Mode Web Auditing

- **Status:** accepted
- **Date:** 2026-12-28
- **Related:** [ADR-0002](0002-deterministic-verification-runtime-and-evidence-gate.md), [ADR-0006](0006-session-attribution-and-incremental-verification.md), [ADR-0007](0007-ephemeral-task-contracts-and-risk-gated-review.md)

## Context

`riff` v0.5.x provides deterministic workspace-digest-bound verification (`riff verify`), acceptance contracts (`riff contract`), and incremental 2-phase scheduling, including a lightweight `browser_dom` probe (`features/verify/src/browser.rs`). However, real multi-role Web applications (e.g., 40+ routes across anonymous, member, tenant-admin, and platform-admin consoles, lazy-loaded chunks, API-backed views, and Canvas/3D viewports) expose four gaps that prevent unattended coding agents from reliably validating user-facing functionality end to end:

1. **Cold-start bottleneck:** `browser_dom` launches and reaps a fresh Headless Chrome process per probe (~0.8–2 s each) and executes strictly serially. Sweeping 40+ pages serially takes ~60–90 s in browser cold starts alone, breaking fast inner-loop verification.
2. **Shallow runtime observability:** `browser_dom` only runs a single-page `eval_js` check and captures console/runtime errors. It misses HTTP 4xx/5xx API failures, broken lazy JS/CSS/WASM/GLB subresources, blank screens / stuck loading spinners, WebGL/Canvas blank renders, real user input/click flows, and failure screenshots that an unattended agent needs to self-diagnose without human intervention.
3. **No mechanical page-coverage guarantee:** Without a route-coverage check tied to source routes, unattended agents can add pages or modify navigation without adding verification coverage, silently shipping broken routes.
4. **Dual deployment & host-trust gap:** Real Web stacks often require either launching a local same-origin build against an isolated test database or targeting an already-running local/staging test URL. Allowing workspace manifests to declare arbitrary remote URLs directly would open SSRF / unintended production mutation risks, while requiring every project to cold-start its full datastore inside `.riff/tmp` is impractical for Postgres/Redis-backed apps.

The primary North Star for `riff-plugins` is **maximizing unattended autonomous task quality** so one engineer can supervise many concurrent agents with minimal manual intervention. This demands deterministic, fast, low-memory browser execution with zero-babysitting failure packets, combined with on-demand visual/exploratory review only where deterministic checks cannot judge layout quality.

## Decision

We will evolve `features/verify` in place—rather than adding a separate `features/browser` crate (which would duplicate service/digest/receipt plumbing or violate the acyclic sibling-feature rule) or bundling Node/Playwright into `riff` (which would break single static musl binary distribution)—around five cohesive mechanisms:

1. **Pooled, multi-tab pure-Rust CDP engine (`features/verify/src/browser/`):**
   - Split `features/verify/src/browser.rs` by change boundary into `cdp.rs` (RFC 6455 loopback WebSocket & CDP RPC), `pool.rs` (single shared Headless Chrome process per run + isolated `Target.createBrowserContext` per role profile + guaranteed Unix PGID reaping), `observer.rs` (Network 4xx/5xx & failed requests, Runtime/Console/Log errors, blank-screen/stuck-loading/forbidden-text sentinels, and Canvas/WebGL non-blank checks), `actions.rs` (real user interaction steps with visibility/actionability checks and on-demand PNG screenshot capture), `sweep.rs`, `flow.rs`, and `report.rs`.
   - Keep one Browser-level control WebSocket on `/devtools/browser/*` for context/target lifecycle while giving each concurrent worker tab its own dedicated loopback Page WebSocket (`/devtools/page/<targetId>`). This eliminates per-probe Chrome cold starts, avoids head-of-line blocking, isolates cookies/storage per role profile, and caps memory deterministically via `max_parallel_tabs` (clamped `1..=6`, default `min(4, cpus)`).
   - Keep `browser_dom` 100% backward-compatible on top of the shared pool.

2. **Backward-compatible `version = 1` manifest extensions (`harness.rs`, `probe.rs`, `runner.rs`):**
   - Add `[[browser_profiles]]` to cache per-role auth once per run (via fast `login_http` cookie/JSON-to-`localStorage` bootstrap, static cookies/headers/storage, or UI `login_steps`), supporting `${env:VAR:-default}` host-env interpolation with automatic redaction of injected secret values in all logs and receipts.
   - Add `kind = "browser_sweep"` (bounded multi-tab concurrent route audit with `routes` / `routes_file`, white-box network/console/blank-screen/canvas checks, per-route hard timeout, and `screenshot_on = "failure" | "always" | "never"`, defaulting to `"failure"` for zero-overhead passing pages).
   - Add `kind = "browser_flow"` (ordered multi-step user journey supporting `goto`, `click`, `fill`, `select`, `press`, `wait_for`, `reload`, `assert_text`, `assert_not_text`, `assert_selector`, `assert_url`, `assert_canvas_non_blank`, `eval`, and `screenshot`, with optional `fresh_context` and `cleanup_steps`).
   - Add `ServiceSpec.skip_if_env_set` and CLI `--target-url <url>` (binding `RIFF_TARGET_URL`) so one `.riff/verify.toml` seamlessly supports both auto-launched local same-origin services against an isolated test DB and targeting an already-running local or host-allowlisted URL. External-target runs (`--target-url` / `RIFF_TARGET_URL` / skipped local services) write run-scoped receipts (`externalTarget: true`) without overwriting `.riff/evidence/latest.json` or clearing local workspace delivery gates.

3. **Mechanical route-coverage guard (`[route_coverage]`):**
   - Support an optional `[route_coverage]` block specifying a deterministic `discovery_cmd` (emitting JSON array or newline-delimited routes), optional `ignore_routes`, and `tier` (default `full`).
   - During verification, compare discovered routes against concrete URLs **actually navigated** by executed browser probes during the run (static-first, unidirectional non-empty `:param` matching, preserving `/#/hash` routes). Any uncovered route fails verification with a synthetic `route_coverage` probe (`riff verify --full` repro) listing exact missing routes so unattended agents cannot silently omit new pages.

4. **Host-enforced remote target security boundary (`crates/riff-core/src/settings.rs`):**
   - Add `verify.browser` (`allowedHosts`, `allowRemoteFlows`, `maxParallelTabs`, `viewportWidth`, `viewportHeight`) strictly in `$RIFF_HOME/config.json` (never in workspace files), with structural `(host, Option<u16>)` matching and per-request CDP `Fetch` policy / origin-scoped header enforcement.
   - Default remains strict loopback-only (`127.0.0.1`, `localhost`, `::1`) with Chrome `--host-resolver-rules` blocking all other DNS. Non-loopback URLs are permitted only when explicitly listed in `verify.browser.allowedHosts`, and mutating operations against non-loopback hosts (`browser_flow`, `browser_dom` JS evaluation, `login_steps`, and non-GET/HEAD `login_http`) remain refused unless `allowRemoteFlows = true`.

5. **Dual-mode execution & zero-babysitting evidence (`scheduler.rs`, `evidence.rs`, `feedback.rs`, `report.rs`):**
   - **Dev regression mode (`riff verify`):** Runs `tier = "fast"` + `when_changed`-scoped sweeps/flows on the shared Chrome pool, capturing screenshots only on failure and returning byte-capped `FailurePacket` entries with failing route, error classification, screenshot path, and one-command repro (`riff verify --probe <id>`).
   - **Pre-release full audit mode (`riff verify --full`):** Runs all `fast + full` sweeps, flows, and `[route_coverage]`, persists `.riff/evidence/runs/<run_id>/browser-report.json` and `browser-report.md` (with screenshot paths for on-demand visual review by the active coding agent, Option A—no external vision API required in `riff`).
   - Record persisted screenshot/report paths in additive `ProbeReceipt.artifacts` and surface bounded artifact pointers in `FailureItem.artifacts` so unattended agents can inspect failure screenshots directly without manual intervention.

## Consequences

- **Good:** Eliminates per-probe Chrome cold starts while keeping memory bounded for multi-agent fleets; catches real runtime, network, chunk, auth, persistence, blank-screen, and uncovered-route regressions deterministically at zero LLM cost; keeps `riff` a single static binary with zero Node/Playwright runtime dependency; gives unattended agents self-contained failure evidence (error + route + screenshot + repro).
- **Bad:** Maintainers now own a focused pure-Rust CDP subset (`Target`, `Page`, `Runtime`, `Log`, `Network`, `Input`, `Emulation`, `Storage`) instead of delegating to Playwright—edge cases like Shadow DOM piercing or cross-origin iframes are intentionally out of scope for v1 and remain delegated to interactive browser tools (`agent-browser` / Playwright) during exploratory checks. Multi-tab concurrency also requires careful timeout and context-cleanup discipline to prevent flaky tests on slow dev builds.
- **Follow-up:** Update `skills/creating-verification-harnesses/SKILL.md` and `skills/verifying-changes/SKILL.md` with dual-mode Web audit guidance, and validate the engine end to end on `wz-gem` (43 routes × 4 roles) with real latency measurements and fault injection.

## Enforcement

- Unit tests covering manifest parsing/validation (`browser_profiles`, `browser_sweep`, `browser_flow`, `route_coverage`, `skip_if_env_set`), host allowlist / remote-flow security guards, `${env:...}` secret redaction, route-coverage diffing, and byte-capped `FailurePacket` artifact rendering (`cargo test --workspace --locked`).
- Real Headless Chrome end-to-end integration tests against an in-process multi-route, multi-role HTTP test server proving: single-Chrome reuse & concurrent multi-tab sweeping, per-profile cookie/storage isolation, console/HTTP-500/failed-subresource/blank-screen/forbidden-text/Canvas-blank fault detection, multi-step `click`/`fill`/`reload` persistence flows, failure screenshot creation, `route_coverage` uncovered-route rejection, and zero leaked Chrome processes on drop.
- Full repository checks (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `scripts/validate.py --strict`, `python3 -m unittest discover -s tests`).
