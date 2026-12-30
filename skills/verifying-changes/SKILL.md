---
name: verifying-changes
description: Proves changes work by running them for real. Use when confirming edits, defaults, or config work, someone claims a fix is done, or tests pass unconfirmed. Not for tests, reviews, or debugging.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Verifying changes

"Done" means the requested behavior actually happens at its real entry point—not
that code compiled, tests passed, or the diff looks right. Exercise the real path
after the final edit and state plainly what you could not exercise.

## Workflow

- [ ] **State the observable result** and the real entry point a user or caller
      uses (e.g., CLI command, HTTP endpoint, caller function).
- [ ] **Find everything deciding that result:** configs, env vars, duplicate
      constants, middleware, templates, feature flags, other-language callers.
- [ ] **Run the real entry point after the last edit** and read its output (run
      existing tests separately). Ensure the running binary/bundle/package/server
      reflects your edit—rebuild, reinstall, or restart as the project requires.
      For a web UI, open the served page in a real browser (preferring headed
      desktop Chrome when a local display or CDP browser is available), inspect
      the live rendered snapshot/DOM and screenshots, and dynamically exercise
      the actual controls, hover/dropdown states, dialogs, validation edges, and
      reload persistence rendered on the page rather than blindly replaying only
      pre-written selectors. Read `references/live-environments.md` only for a
      live server, browser UI, schema/data migration, compiled/packaged artifact,
      or someone else's branch.
- [ ] **Run the project's deterministic harness if present.** When
      `.riff/verify.toml` exists and `riff` (or `verify_run`) is available, fold
      any newly added user-facing route or critical flow into `.riff/verify.toml`
      if needed, then run `riff verify` (which defaults to auto-headed Chrome
      when available; pass `--full` for pre-release or full-site browser checks)
      after the last edit for a fresh diff-bound receipt and inspect any failure
      screenshots or `browser-report.md`; an external `--target-url` check does
      not replace verifying uncommitted local changes. Otherwise run the
      project's verify skill or entry-point commands directly.
- [ ] **Exercise implied edges:** preserved old behavior (`--format table`), both
      sides of limits, expected failures (503, reset), and failures it must not
      swallow (400).
- [ ] **Fake only unreachable dependencies** (production storage, paid APIs,
      hardware) with a local fake/server and list stand-in gaps under `Not
      verified`.
- [ ] **Report with evidence:** command + observed output per claim, plus `Not
      verified`.

## What counts as evidence

- **Verdict per claim:** `verified`, `not verified`, or `inconclusive`
  (`inconclusive` is not a pass).
- **Same check on both sides.** For any fix (yours or someone else's), reproduce
  the reported symptom on the old/base code with the reporter's exact input,
  command, and environment, then run the identical check on the fix. No baseline
  reproduction = `inconclusive`; still failing = insufficient. Capture the
  differing final state, not setup output.
- **Inspect safe modes & persistence.** For `--dry-run`/`--check`, verify files,
  git refs/tags, stored data, and network calls stayed untouched. After merges,
  deploys, or migrations, read state back (and restart to confirm durability).
- **Re-run after the final edit** and prefer an independent checker when
  available.
- **Leave the environment clean:** restore the original branch, keep checked-in
  data files untouched, stop only processes you started, and remove temp copies
  or worktrees.

## Report

```text
Changed: <files and what each change does>
Verified: <claim> -- <command or call> -> <output that shows it>
Also checked: <edges, old behavior kept, tests run and their result>
Not verified: <claim, and why: real service, other OS, production data, stand-in gaps>
Inconclusive: <claim, what was tried, what would settle it>
```

Lead with any mismatch if expected behavior did not appear; do not report done.

## Gotchas

- Passing tests prove only what they assert; code defaults are often overridden
  by shipped config files, env vars, or DB rows.
- "Should work" is a prediction—either run it or put it under `Not verified`.
- Confirm someone else's check actually fails on the old code (for your own
  change, break it once to confirm the check catches it).
- Test migrations on **copies** of populated legacy data and rerun them for
  idempotency; empty DBs hide backfill and duplicate-column bugs.
- For a web UI, HTTP 200 from `curl` or passing unit tests does not prove the
  page works for users—load the served page in a real browser, check console and
  network errors plus rendered text, and reload after mutations to confirm
  persistence.

## References

- `references/live-environments.md` — read for live servers, browser UIs,
  schema/data migrations, compiled/packaged artifacts, or verifying another git
  branch; skip for simple local CLI or function checks.
- `references/sources.md` — guidance this skill follows.
- `assets/agents-snippet.md` — always-on verification snippet for project agent docs.
