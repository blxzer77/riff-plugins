# Harness patterns: services, scheduling, fallbacks, and failure triage

Read this when configuring background services, auth/seeded state, fast/full
tiers, non-`riff` scripted fallbacks, or maintaining a failing harness with mixed
drift and product bugs. Skip it for simple short-lived CLIs. Verified on 2026-12-30.

## `.riff/verify.toml` scheduling, tiers, and host safety

- **Non-destructive ephemeral ports and scratch paths.** Declare
  `auto_port_var = "PORT"` on managed services and point state at
  `${RIFF_VERIFY_SCRATCH}` so `riff verify run` never collides with or kills an
  already-running interactive dev server.
- **Incremental triggers and dependency wiring.** Attach `when_changed` path globs
  to services and probes, wire probe ordering with `depends_on`, and declare
  `uses_services` so `riff verify` skips unaffected services during tight edit
  loops. Bound concurrency with top-level `max_parallel_probes`.
- **Split fast vs. full tiers for slow repos (>90s).** Mark fast unit/build/smoke
  probes `tier = "fast"` (invoked via `riff verify run --tier fast`) and expensive
  integration/browser sweeps `tier = "full"` (invoked via `riff verify run --tier full`
  or `--full` before landing).
- **Serialize heavy builds and check memory.** Set `heavy = true` on heavy
  compile/test/browser probes and optional top-level `min_free_mem_gb` so parallel
  worktrees queue cleanly through `riff`'s host heavy-job lock instead of
  exhausting host RAM.
- **Trust and `.gitignore`.** Track `.riff/verify.toml`; ignore `.riff/evidence/`,
  `.riff/task-contract.toml`, and `.riff/decisions.tsv`. Run `riff verify trust`
  after authoring or intentionally updating `.riff/verify.toml`.

### Additional `[[probes]]` kinds (exact keys)

All probe kinds share `id`, `kind`, `when_changed`, `always_run`, `parallel`,
`depends_on`, `uses_services`, `tier` (`"fast"`/`"full"`), `heavy`, `remediation`,
and `max_duration_ms`. Beyond `command`, `http`, and browser kinds:

- `tcp`: `addr`, `send`, `expect_contains` (string), `timeout_ms`.
- `file`: `path`, `exists`, `non_empty`, `contains` (`[...]`), `not_contains`, `json_pointer_equals`.
- `sqlite`: `db_path`, `sql`, `expect_contains` (`[...]`), `expect_equals`.
- `restart_service`: `service` (name from `[[services]]`).
- `mutation`: `cmd`, `cwd`, `env`, `timeout_secs`, `timeout_ms`, `min_kill_rate`.
- `tla`: `spec`, `config`, `workers`, `timeout_ms`.

## Auth, seeded data, and multi-component apps

- **Use ephemeral non-default credentials.** Generate per-run throwaway tokens or
  seeded test accounts instead of hardcoding shared dev/staging secrets or
  disabling auth.
- **Seed a throwaway copy, never `./data`.** Copy sample fixtures or run schema
  setup into `${RIFF_VERIFY_SCRATCH}` (or `$VERIFY_DIR/data`), and confirm the
  running instance reports the expected version and throwaway data path.

## Scripted fallback hygiene (only when `riff` is unavailable)

When `riff` is not installed, keep one minimal executable script/doc in the repo
rather than scattering per-feature Markdown files:

- **Persist run state in a temp file, not shell exports.** Fresh shell steps drop
  `export VAR=...`; store run dir, base URL, PID, and temp creds in a gitignored
  pointer file or inside one self-contained helper script.
- **Never let pipelines hide failures.** Use `set -euo pipefail` or redirect
  output to a file directly instead of `cmd | tee ...` without `pipefail`.
- **Allocate free loopback ports and poll readiness with liveness checks.** Poll
  readiness with a bounded timeout while verifying `kill -0 "$pid"` so crashes
  fail fast and surface logs.
- **Stop only recorded child PIDs and keep evidence.** Attach `trap ... EXIT INT TERM`
  to terminate only spawned child PIDs/PGIDs, preserving captured evidence after
  cleanup.

## Triaging mixed failures when maintaining a harness

Run every probe/recipe live before editing anything so failures are classified
together:

- **Doc/app drift** (endpoint, CLI flag, or version changed intentionally): update
  the manifest/script, re-trust if `.riff/verify.toml` changed, and rerun live.
- **Harness gap** (app works, probe has a startup race, port collision, or missing
  dir): fix the harness, re-trust, and rerun live.
- **Product bug** (app violates its contract or regressed): keep the failing
  assertion intact, do not edit product code, preserve failing evidence/logs, and
  report the bug separately from harness fixes.
