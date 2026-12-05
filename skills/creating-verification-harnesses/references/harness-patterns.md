# Harness patterns: services, state, auth, and failure triage

Read this when building a verification skill for a background service or app
with auth or seeded state, or when maintaining a failing verify skill that mixes
drift with suspected product bugs. Skip it for a simple short-lived CLI.
Verified on 2026-12-04.

## Cross-shell state and reliable commands

- **Persist run state in a predictable file, not shell exports.** Many agents
  execute each command in a fresh shell session, so `export VERIFY_DIR=...` or
  `export APP_URL=...` disappears between steps. Write the run directory, base
  URL, PID, and throwaway credentials to a predictable gitignored state or
  pointer file (for example `.verify-evidence/current.env` to `source` per step)
  or wrap the lifecycle in an executable helper script under `scripts/`.
- **Do not let pipelines hide failures.** `cmd | tee "$VERIFY_DIR/evidence/out"`
  returns `0` even when `cmd` fails unless `pipefail` is enabled. Prefer
  redirecting directly to a file (`cmd > "$file"`) and printing it afterward, or
  setting `set -euo pipefail` inside a helper script.
- **Create directories before writing.** Have Launch create both the throwaway
  data directory and the evidence directory (`mkdir -p "$VERIFY_DIR/data"
  "$VERIFY_DIR/evidence"`), and create any persistent evidence target folder
  before copying files out of `$VERIFY_DIR`.

## Ports, readiness, and teardown

- **Allocate a free loopback port per run.** Hardcoded ports collide when two
  runs overlap or an earlier run crashed. Pick an ephemeral free port at launch
  and record the bound URL in the run state file.
- **Poll readiness while checking liveness.** Poll the Doctor endpoint with a
  bounded timeout instead of a fixed `sleep`, and check `kill -0 "$pid"` on each
  iteration so a crashed process fails fast and prints its captured log.
- **Stop only recorded PIDs and keep evidence.** Record every child PID or
  container ID started by the run. In a helper script, attach cleanup to
  `trap ... EXIT INT TERM`; in step-by-step instructions, verify the process
  exited, copy evidence out of `$VERIFY_DIR` first, and remove `$VERIFY_DIR`
  afterward. Keep generated evidence folders out of commits (for example via
  `.gitignore`) unless the repository tracks them.

## Auth, seeded data, and multi-component apps

- **Use ephemeral non-default credentials.** When the app supports a token or
  password flag, generate a per-run throwaway token instead of hardcoding a
  shared dev/staging secret or leaving auth disabled.
- **Seed a throwaway copy, never `./data`.** Copy sample fixtures or run schema
  setup into `$VERIFY_DIR/data`, and have Doctor check both the running version
  and the resolved data path so the run proves it is not talking to `./data` or
  a shared instance.

## Triaging mixed failures when maintaining a verify skill

Run every mapped feature live before editing anything so all failures are
classified together:

- **Doc drift** (endpoint, command, or version changed intentionally in product
  code/README/tests): update the verify skill and feature map, then rerun live.
- **Harness gap** (the app works, but the recipe has a tooling defect such as a
  missing directory, hardcoded port, startup race, or cross-shell env loss): fix
  the recipe or helper script, then rerun live.
- **Product bug** (the app violates its own documented contract or regressed):
  - **Keep the feature recipe's assertion intact** — never delete the step or
    weaken the expected output so the verify skill appears green.
  - **Do not edit product code** while maintaining the verify skill.
  - **Preserve the failing evidence** (command output, HTTP response, server
    log) after cleanup and report the product bug separately from the drift and
    harness fixes.
