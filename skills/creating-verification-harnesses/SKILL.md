---
name: creating-verification-harnesses
description: Creates and maintains .riff/verify.toml verification harnesses (or scripted fallbacks). Use when a repo lacks runnable E2E verification or a harness drifted. Not for unit tests or CI.
license: Apache-2.0
metadata:
  verified-on: "2027-01-01"
---

# Creating verification harnesses

Give the repository one deterministic, repeatable way to boot on throwaway data,
exercise real user entry points, capture surviving evidence, and clean up only
what it started. Prefer `.riff/verify.toml` over prose runbooks so verification
is machine-enforced without cluttering product repositories.

## Core invariants

- **`.riff/verify.toml` first when `riff` is available.** Author `.riff/verify.toml`
  directly (start from `riff verify init` or write the manifest from observed
  project commands). Do **not** create `.agents/skills/verify-*`, `AGENTS.md`
  wrapper runbooks, or per-feature Markdown doc files when `riff` is available.
  Fall back to a minimal scripted verification doc/helper only when `riff` is
  unavailable.
- **Inspect the repository before authoring.** Derive real build/start commands,
  ports, env vars, seed/auth setup, and user-facing entry points (CLI, HTTP, DB,
  browser UI) directly from the code; ask only what the code cannot answer.
- **Isolate data and ports non-destructively.** Point every service and probe at
  throwaway data (`${RIFF_VERIFY_SCRATCH}` or temp dirs) and ephemeral loopback
  ports (`auto_port_var`). Never drive real data, shared databases, or kill
  pre-existing interactive dev servers on fixed ports.
- **Configure incremental scheduling, tiers, opt-in caching, and host safety.**
  - Scope probes and services with `when_changed` globs, `depends_on`,
    `uses_services`, and `max_parallel_probes`.
  - For suites exceeding ~90 seconds, split `tier = "fast"` (smoke/targeted
    checks for edit loops) from `tier = "full"` (complete pre-merge/release
    coverage).
  - **Opt-in per-probe caching (`cache = true`, `inputs` closure):** caching
    defaults to `false` so stateful/impure commands never return stale results.
    Enable `cache = true` only on pure, deterministic `kind = "command"` probes
    (typecheck, lint, unit tests, architecture checks) and declare the complete
    `inputs` file/glob closure (sources, lockfiles, configs, helper scripts);
    when `inputs` is omitted, `riff` falls back to `when_changed` or full
    `workspace_digest`. Never cache live-service, network, or stateful probes.
  - Mark CPU/RAM-intensive build, compile, or browser probes with `heavy = true`
    and set top-level `min_free_mem_gb` where host memory pressure matters so
    concurrent runs serialize safely.
- **Add visual/waterfall browser assertions for web UIs.** Read
  `references/web-browser-harnesses.md` and use `browser_dom`, `browser_sweep`,
  `browser_flow`, `[[browser_profiles]]`, `[route_coverage]`, and
  `skip_if_env_set = "RIFF_TARGET_URL"`. On `browser_sweep` and `browser_flow`,
  layer visual and latency gates onto console/HTTP checks: `check_no_overlap`
  (bounding-box intersection of visible interactive controls),
  `check_no_clipped_overflow`, `forbid_stuck_text` (post-settle loading/spinner
  copy), `forbid_empty_cards` (broken images or empty placeholder cards/canvases),
  `max_request_ms` (network waterfall budget), and optional bounded
  `visual_check_cmd` (receives `RIFF_SCREENSHOT_PATH`, `RIFF_ROUTE_URL`,
  `RIFF_PROBE_ID`).
- **Enforce architecture-fitness checks mechanically.** Encode dependency-cycle
  detection and layer-boundary walls as pure, cacheable `kind = "command"`
  probes (`tier = "fast"`, `cache = true`, explicit `inputs`) rather than prose
  rules—for example JS/TS `depcruise` or lint-architecture scripts, Python
  `import-linter` / `ruff` boundary checks, or Rust acyclic workspace crate
  checks (`cargo clippy --workspace --all-targets`).
- **Declare read-only observability sources and downstream canaries.**
  - Add `[[observability]]` sources (`browser_report`, `log_file`, `command`,
    `http_json`) so `riff observe` gives agents bounded, secret-redacted runtime
    logs behind `HTTP 200` responses without mutating state. Keep `http_json`
    URLs read-only GET on loopback or allowlisted hosts and pass credentials
    only by env var name (`auth_env`), never literal secrets.
  - For shared libraries/SDKs, add `[[downstream_canaries]]` (`name`,
    `repo_dir`, `cmd`, optional `pack_cmd`, `env`, `when_changed`, `timeout_ms`)
    so `riff verify canary` packs and verifies the candidate package against
    real consumer repositories before registry publish.
- **Trust and `.gitignore` hygiene.**
  - Keep `.riff/verify.toml` tracked, and ensure `.gitignore` ignores ephemeral
    runtime state: `.riff/evidence/`, `.riff/task-contract.toml`, and
    `.riff/decisions.tsv`.
  - Run `riff verify trust` after creating or intentionally updating
    `.riff/verify.toml` so `riff verify run` executes without `ModifiedHarness`
    errors.
- **Prove live once before handing over.** Run `riff verify run` (or the fallback
  script end-to-end) on throwaway data and confirm: real entry points ran,
  evidence survived cleanup, real data stayed untouched, and zero child processes
  were left behind. A harness nobody ran is a draft.

## Canonical `.riff/verify.toml` keys

`.riff/verify.toml` strictly rejects unknown fields (`version = 1` at top level,
with optional `timeout_secs`, `max_parallel_probes`, `min_free_mem_gb`, `[env]`):

| Table | Exact keys |
|---|---|
| `[[services]]` | `name`, `command` (not `cmd`), `ready_url` or `ready_tcp`, `ready_timeout_ms`, `auto_port_var`, `when_changed` (optional: `cwd`, `env`, `port`, `skip_if_env_set`) |
| `[[probes]]` (common) | `id`, `kind`, `uses_services`, `depends_on`, `when_changed`, `tier` (`"fast"` / `"full"`), `heavy` (optional: `always_run`, `parallel`, `remediation`, `max_duration_ms`) |
| `kind = "command"` | `cmd`, `expect_exit`, `stdout_contains` (`[...]`), `stdout_not_contains`, `stderr_not_contains`, `cwd`, `env`, `timeout_ms`, `cache`, `inputs` (`[...]`) |
| `kind = "http"` | `url`, `method`, `headers`, `body`, `form`, `expect_status`, `body_contains` (`[...]`), `body_not_contains`, `json_pointer_equals`, `timeout_ms` |
| `browser_sweep` / `browser_flow` (visual & waterfall) | Shared: `check_no_overlap`, `check_no_clipped_overflow`, `forbid_stuck_text`, `forbid_empty_cards`, `max_request_ms`, `visual_check_cmd`; `browser_sweep` only: `check_canvas_non_blank` (`browser_flow` uses step `{ action = "assert_canvas_non_blank" }`) |
| `[[observability]]` | `id`, `kind` (`"browser_report"` / `"log_file"` / `"command"` / `"http_json"`), `path`, `cmd`, `url`, `auth_header`, `auth_env`, `timeout_ms`, `max_bytes` |
| `[[downstream_canaries]]` | `name`, `repo_dir`, `cmd`, `pack_cmd`, `env`, `when_changed`, `timeout_ms` |

`timeout_ms` is also accepted on `tcp`, `browser_dom`, `browser_sweep`,
`browser_flow`, `tla`, and `mutation` probes (not `file`, `sqlite`, or
`restart_service`; see `references/harness-patterns.md` for additional kinds).

Minimal validated skeleton (`command` on `[[services]]`, `cmd` on `kind = "command"`,
`body_contains = [...]` string array on `kind = "http"`):

```toml
version = 1
max_parallel_probes = 2

[[services]]
name = "api"
command = "python3 -m app --port ${PORT} --data ${RIFF_VERIFY_SCRATCH}/data"
auto_port_var = "PORT"
ready_url = "http://127.0.0.1:${PORT}/health"
ready_timeout_ms = 10000
when_changed = ["src/**"]

[[probes]]
id = "unit-smoke"
kind = "command"
cmd = "python3 -m unittest discover -s tests"
stdout_contains = ["OK"]
tier = "fast"
cache = true
inputs = ["src/**", "tests/**", "pyproject.toml"]
when_changed = ["src/**", "tests/**"]

[[probes]]
id = "arch-fitness"
kind = "command"
cmd = "lint-imports"
tier = "fast"
cache = true
inputs = ["src/**", "pyproject.toml"]
when_changed = ["src/**", "pyproject.toml"]

[[probes]]
id = "health-http"
kind = "http"
url = "http://127.0.0.1:${PORT}/health"
expect_status = 200
body_contains = ["ok"]
uses_services = ["api"]
depends_on = ["unit-smoke"]
tier = "fast"
heavy = false
```

## Maintaining a broken or drifted harness

1. Run the existing harness live as written on throwaway data first.
2. Classify each failure:
   - **Drift** (app behavior changed intentionally): update the harness manifest
     or script, re-trust (`riff verify trust`), and rerun live.
   - **Harness gap** (app works, probe/readiness/isolation is defective): fix the
     harness, re-trust, and rerun live.
   - **Product bug** (app violates its contract or regressed): keep the failing
     assertion and evidence intact—never weaken probes or edit product code to
     turn a harness audit green.
3. Read `references/harness-patterns.md` when maintaining background services,
   auth/seeded state, non-`riff` scripted fallbacks, or mixed drift vs. bugs.

## Gotchas

- README default commands often write to `./data` or a shared dev database; verify
  defaults before the first launch.
- `.riff/verify.toml` rejects unknown fields: `[[services]]` takes `command`
  (not `cmd`) and `when_changed`; `kind = "command"` probes take `cmd` and
  `stdout_contains = [...]`; `kind = "http"` probes take `url`, `expect_status`,
  and `body_contains = [...]` (string array).
- Enabling `cache = true` with an incomplete `inputs` closure (omitting
  lockfiles, lint/tsconfigs, or helper scripts) causes false cache hits; omit
  `inputs` when unsure, and never cache stateful or network probes.
- Never put literal API keys in `[[observability]]`; reference an env var via
  `auth_env` and keep `http_json` sources strictly read-only GET on loopback or
  allowlisted hosts.
- A `/health` 200 does not prove the instance is yours; confirm version and
  throwaway data path or bind an isolated ephemeral port (`auto_port_var`).
- For SPAs, `curl` HTTP 200 proves only that the HTML shell served—drive a real
  browser to catch console/page errors, failed fetches, overlapping controls,
  stuck loading states, blank canvases, slow asset waterfalls, and reload
  persistence failures.
- In non-`riff` scripted fallbacks, kill only recorded child PIDs (never by
  process name), persist run state across shells in a temp env file, and avoid
  `cmd | tee` masking non-zero exits without `pipefail`.

## References

- `references/harness-patterns.md` — read for background services, auth/seeded
  state, fast/full tier splitting, non-`riff` scripted fallbacks, or mixed
  drift/bug triage; skip for simple short-lived CLIs.
- `references/web-browser-harnesses.md` — read only for browser UIs (SPAs,
  multi-role web apps, or canvas/WebGL pages); skip for CLIs, libraries, or APIs.
- `references/sources.md` — the guidance this skill follows.
- `assets/agents-snippet.md` — always-on verification harness snippet for project
  agent instruction files.
