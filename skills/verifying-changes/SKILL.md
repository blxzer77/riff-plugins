---
name: verifying-changes
description: Proves edits or claims work live. Use when checking if an edit, config, or claimed fix/ticket really works. Not for authoring verify.toml harnesses, landing PRs/CI setup, tests, reviews, or debugging.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Verifying changes

"Done" means the requested behavior actually happens at its real entry point—not
that code compiled, tests passed, or the diff looks right. Exercise the real path
after the final edit and state plainly what you could not exercise.

## Core invariants

- **Verify the real entry point and everything deciding it.** Trace configs, env
  vars, duplicate constants, middleware, templates, and feature flags; rebuild,
  reinstall, or restart so the running artifact reflects your latest edit. For a
  web UI, inspect the served app in a real browser (preferring headed desktop
  Chrome) and verify reload persistence plus console/network health rather than
  relying on `curl` or unit tests alone. Read `references/live-environments.md`
  for live servers, browser UIs, migrations, packaged artifacts, or another
  branch.
- **Follow strict `riff` verification order and trust rules.** When
  `.riff/verify.toml` and `riff` (or `verify_run`) are present:
  - Iterate fast with `riff verify run --probe <id>` (does not overwrite
    `latest.json`) or `riff verify run --tier fast`.
  - Only edit `.riff/verify.toml` when authorized and within contract scope;
    editing it invalidates its trust hash (`ModifiedHarness` exit 4), so re-trust
    with `riff verify trust` before re-running.
  - After the **very last** edit, run **`riff verify run` FIRST** (or
    `riff verify run --tier full` / `--full` for pre-merge/release checks) to
    mint a fresh receipt, then run **`riff contract check` SECOND** with zero
    edits in between. Inspect any failure screenshots or `browser-report.md`. An
    external `--target-url` check proves that target, not uncommitted local code.
- **Live-App Handoff Preflight.** Before handing a running local or staging app
  to a human to use:
  1. Confirm the real login flow and URL work end-to-end.
  2. Confirm seeded test accounts and required credits/quotas exist.
  3. Confirm CORS / `Origin` matches the exact URL the user will open.
  4. Run a live call through **every** configured external or LLM API key.
  5. Confirm interactive dev servers stay alive *after* verification finishes
     (use isolated ephemeral verify ports; never kill the user's dev server).
- **Same check on both sides for any fix.** Reproduce the reported symptom on
  base with the reporter's exact input, command, and environment, then run the
  identical check on the fix. No baseline reproduction = `inconclusive`; still
  failing = insufficient. Exercise implied edges (legacy behavior, limits,
  expected failures, failures that must not be swallowed, and `--dry-run`
  non-mutation).
- **Opt-in Spec-First Blind Verifier.** For high-stakes changes or verifying
  another agent's work with an independent worker, give the verifier **only** the
  acceptance spec/ticket, contract, and running artifact first—before reading the
  implementation diff—so checks prove intent rather than rationalizing the code.
- **Honest verdicts and clean teardown.** Label each claim `verified`,
  `not verified` (including stand-in/fake gaps), or `inconclusive` (not a pass).
  Restore the starting branch, leave checked-in fixtures untouched, stop only
  processes you started, and remove temporary worktrees/copies.

## Report

Lead with any mismatch if expected behavior did not appear; do not report done.
Include: files changed, verified claims (`command -> observed output`), edges and
tests checked, `Not verified` (with reason/stand-in gaps), and `Inconclusive` (if
any).

## Gotchas

- Passing unit tests prove only what they assert; shipped config files, env vars,
  or DB rows often override code defaults.
- "Should work" is a prediction—either run it or list it under `Not verified`.
- Confirm another author's check actually fails on base before accepting it as
  proof (for your own change, break it once to confirm the check catches it).
- Test migrations on **copies** of populated legacy data and re-run for
  idempotency; empty DBs hide backfill and duplicate-column bugs.

## References

- `references/live-environments.md` — read for live servers, browser UIs,
  live-app handoff preflight, schema/data migrations, packaged artifacts, or
  verifying another git branch; skip for simple local CLI or function checks.
- `references/sources.md` — guidance this skill follows.
- `assets/agents-snippet.md` — always-on verification snippet for project agent
  instruction files.
