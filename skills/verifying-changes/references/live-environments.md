# Verifying live services, migrations, builds, and branches

Read this when verifying a long-running service or HTTP server, a browser UI, a
live-app handoff to a human, a schema/data migration, a compiled/packaged
artifact, or a fix on another git branch. Skip for simple local CLI or
single-function checks. Verified on 2026-12-30.

## Long-running services, HTTP servers, and live-app handoffs

- **Bind a free port you own.** Start the server under test on an ephemeral
  loopback port so requests never hit a stale daemon and verification never kills
  an already-running interactive dev server.
- **Wait for readiness, not a fixed sleep.** Poll a health endpoint, listening
  socket, or startup log line with a bounded timeout; capture stdout/stderr to a
  log file and inspect it for silent 500s or tracebacks.
- **Prove persistence across a real restart.** Perform the write/update/delete,
  stop the server, start a fresh instance against the same data path or database,
  and read the state back.
- **Live-App Handoff Preflight (before inviting a human to use the app):**
  - Open and complete the actual login URL/flow (not a bypassed dev stub).
  - Verify seeded test accounts, roles, and credits/quotas are present.
  - Check CORS and `Origin` headers against the exact scheme/host/port the human
    will visit.
  - Execute a real live request through **every** configured external or LLM API
    key (confirming auth, quota, and model/endpoint validity).
  - Confirm the interactive dev server(s) remain running and responsive *after*
    verification finishes and temporary verify processes are torn down.
- **Stop only what you started.** Record child PIDs/PGIDs and clean them up via
  `trap` or `finally`; never kill unrelated host processes.

## Schema and data migrations

- **Copy a populated snapshot first.** Never migrate in place against a
  checked-in fixture, shared DB, or prod dump; copy the DB (including `-wal`/`-shm`
  sidecars) into a temp directory first.
- **Test populated legacy rows and re-run idempotency.** Query existing rows
  after run 1 (empty tables hide backfills, `NOT NULL`/`CHECK`/FK failures, and
  SQLite `ALTER TABLE ADD COLUMN` constant defaults), then run the migration a
  second time on that migrated copy and confirm zero duplication or corruption.

## Checking another branch or someone else's fix

- **Keep the active checkout intact.** Use a throwaway detached worktree
  (`git worktree add --detach <tmp> <branch>`, removed afterward with
  `git worktree remove <tmp>`) instead of switching branches in place.
- **Run the reporter's artifact on both sides.** Run the failing input on base
  first, then on the candidate branch, and run the author's own check on base to
  ensure it actually fails without the fix.
- **Spec-First Blind Verifier (optional for high-stakes changes):** Inspect only
  the acceptance spec/ticket, contract, and running artifact on base vs. branch
  before opening the implementation diff, eliminating confirmation bias.
- **Clean up before reporting.** Confirm starting branch is active,
  `git status --porcelain` is clean, no temp worktrees remain, and any ticket
  stays open when the fix is insufficient or inconclusive.

## Compiled, bundled, and installed artifacts

- **Confirm what actually executes.** Check `command -v`, module `__file__`, or
  artifact timestamps; rebuild/reinstall via the real build command before
  running the entry point.
- **Check configuration precedence end to end.** Test CLI flags, env vars,
  shipped config files (both present and absent), and compiled fallbacks.

## Web UIs and browser-rendered pages

- **Inspect the live rendered page in a real browser.** Prefer headed desktop
  Chrome (matching `@media (hover: hover)`, `(pointer: fine)`, window focus, and
  WebGL), exercise actual rendered controls, hover/dialog/validation states, and
  reload persistence rather than replaying static selectors or `curl` alone.
- **Verify console/network health, role isolation, and visual failures.** Assert
  zero uncaught `pageerror`, `console.error`, or unexpected 4xx/5xx requests,
  isolate roles in separate browser contexts, read failure screenshots and
  `browser-report.md` directly on failure, and treat `--target-url` runs as
  deployment checks separate from uncommitted local edits.
