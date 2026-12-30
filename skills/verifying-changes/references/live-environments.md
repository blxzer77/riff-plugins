# Verifying live services, migrations, builds, and branches

Read this when verifying a long-running service or HTTP server, a browser UI, a
schema or data migration, a compiled or packaged artifact, or a fix on another git
branch. Skip it for straightforward local CLI or single-function checks. Verified
on 2026-12-30.

## Long-running services and HTTP servers

- **Bind a free port you own.** Start the service under test on an ephemeral or
  verified-free loopback port (or confirm no listener already holds the target
  port) so requests never hit a stale daemon from an earlier run.
- **Wait for readiness, not a fixed sleep.** Poll a health endpoint, listening
  socket, or startup log line with a bounded timeout instead of assuming `sleep`
  means ready. Capture stdout and stderr to a log file and inspect it after the
  run; silent 500s or tracebacks often hide behind a passing status code.
- **Prove persistence across a real restart.** For any write, update, or delete
  that must survive restarts, perform the mutation, stop the server, start a
  fresh server against the same data path or database, and read the state back.
  An in-memory check in the same process does not prove durability.
- **Stop only what you started.** Record the child PID and tie cleanup to exit
  (for example, a shell `trap` on `EXIT` or a `finally` block that terminates and
  waits on the process). Never kill unrelated processes on the host.

## Schema and data migrations

- **Copy a populated snapshot first.** Never run a migration in place against a
  checked-in fixture, shared database, or production dump. Copy the database
  (including any `-wal`/`-shm` sidecar files if present) into a temporary
  directory and run there.
- **Test against populated legacy rows, not empty tables.** A migration test on
  a newly created empty database misses backfills, `NOT NULL` / `CHECK` /
  foreign-key violations, and type-conversion failures. For example, SQLite
  `ALTER TABLE ADD COLUMN` updates schema metadata and serves the constant
  `DEFAULT` for existing rows on read rather than computing per-row backfills.
- **Verify re-run idempotency and read-back.** After the first run, query
  existing rows to confirm the migrated values, then run the exact same migration
  a second time on that already-migrated copy (or verify the documented failure
  mode) and confirm rows are neither duplicated nor corrupted.

## Checking another branch or someone else's fix

- **Keep the active checkout intact.** Prefer a throwaway detached worktree
  (`git worktree add --detach <tmp> <branch>`) to run the candidate branch
  without switching the main working tree, then remove it with
  `git worktree remove <tmp>` when done. If you must switch branches in place,
  record the starting branch or commit first (`git rev-parse --abbrev-ref HEAD`)
  and restore it before finishing.
- **Run the exact reporter artifact on both sides.** Run the failing input on
  the base branch first to establish the baseline, then run the identical command
  on the fix branch. Also run the author's own check on base: if it already
  passes on base, it is not evidence that the fix works.
- **Check cleanup before reporting.** Confirm the starting branch is active,
  `git status --porcelain` shows no leftover scratch files or mutated data
  fixtures, no temporary worktree remains, and any ticket stays open when the
  fix is insufficient or inconclusive.

## Compiled, bundled, and installed artifacts

- **Confirm what actually executes.** Check which binary or module path runs
  (`command -v`, module `__file__`, or binary timestamp vs. source timestamp).
  Rebuild, re-bundle, or reinstall through the project's real build command
  before running the entry point; unit tests importing source directly do not
  exercise packaged artifacts.
- **Check configuration precedence end to end.** Test the full order the runtime
  uses (CLI flags, environment variables, shipped or user config files, and
  compiled fallbacks). When changing a fallback default, run both with the
  shipped config file present and with it absent so neither layer silently
  reverts to the old value.

## Web UIs and browser-rendered pages

- **Explore the live rendered page before trusting static scripts alone.** Load
  the served bundle in an interactive real browser (preferring headed desktop
  Chrome so `@media (hover: hover)`, `(pointer: fine)`, window focus, and WebGL
  match end-user browsers), read the live accessibility/DOM snapshot, and test
  the controls, hover/popover menus, modals, empty/error states, and form
  validations actually rendered on screen instead of only replaying static
  selectors.
- **Check real browser execution, reload persistence, and role isolation.** HTTP
  200 from `curl` hides client `TypeError`s, failed fetches, blank Canvas/WebGL
  renders, and optimistic DOM updates that vanish on reload; verify in a real
  browser with console/network checks, a full reload after mutations, and separate
  browser contexts per role, then lock recurring paths into `.riff/verify.toml`
  when `riff` is present.
- **Inspect failure screenshots and keep external targets distinct.** Read the
  captured screenshot and `browser-report.md` on failure instead of guessing from
  status codes. A `--target-url` check proves that deployed instance, not local
  uncommitted edits—record local gaps under `Not verified`.
