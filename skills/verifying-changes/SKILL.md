---
name: verifying-changes
description: Proves edits or claims work live. Use when checking if an edit, config, or claimed fix/ticket really works. Not for authoring verify.toml harnesses, landing PRs/CI setup, tests, reviews, or debugging.
license: Apache-2.0
metadata:
  verified-on: "2027-01-01"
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
- **Spec-First Blind Verifier (anti-circularity).** For high-stakes features or
  verifying another agent's work independently, separate contract and behavioral
  test authoring from implementation—give the blind verifier **only** the
  acceptance spec/ticket, public interfaces, contract, and running artifact
  before reading the implementation diff—so checks prove intent rather than
  rationalizing the code.
- **Honest verdicts and clean teardown.** Label each claim `verified`,
  `not verified` (including stand-in/fake gaps), or `inconclusive` (not a pass).
  Restore the starting branch, leave checked-in fixtures untouched, stop only
  processes you started, and remove temporary worktrees/copies.

## Closing beyond-unit-test oracle gaps

Unit tests and `HTTP 200` smoke checks leave three recurring blind spots; close
each explicitly whenever the surface applies:

- **UI geometry, stuck loading states, and asset waterfall latency.** Passing
  DOM selectors miss rendered UX breaks. On web UI changes, verify non-overlapping
  interactive controls (`check_no_overlap`), unclipped layout
  (`check_no_clipped_overflow`), absence of post-settle stuck spinners or loading
  copy (`forbid_stuck_text`), zero broken images or blank placeholder
  cards/canvases (`forbid_empty_cards`, `check_canvas_non_blank`), and bounded
  asset/API waterfall latency (`max_request_ms`). Read `browser-report.md`
  (`visual_findings`, `top_slow_requests`) and failure screenshots directly.
- **Runtime and structured error logs behind `HTTP 200`.** GraphQL errors,
  swallowed async rejections, fallback-to-empty handlers, background worker
  crashes, and failed upstream/LLM calls routinely return `HTTP 200` while
  logging errors server-side. After exercising a flow, inspect read-only runtime
  observability—run `riff observe` (built-in `browser_report` plus configured
  `[[observability]]` log files, commands, or allowlisted HTTP JSON endpoints)
  or tail service stderr/structured logs—and treat silent server/worker error
  spikes as real failures.
- **Downstream consumer canaries before publishing shared libraries/SDKs.**
  Internal package tests do not catch breaking default configs, missing exports,
  module-format mismatches, or type regressions in real consumer repos. Before
  publishing a shared SDK/library or changing shared defaults, pack the
  candidate artifact and run downstream verification (`riff verify canary` when
  `[[downstream_canaries]]` is configured, or installing the packed tarball into
  a throwaway consumer checkout and running its build + behavioral tests) before
  pushing to any registry.

## Report

Lead with any mismatch if expected behavior did not appear; do not report done.
Include: files changed, verified claims (`command -> observed output`), edges and
tests checked, `Not verified` (with reason/stand-in gaps), and `Inconclusive` (if
any).

## Gotchas

- Passing unit tests prove only what they assert; shipped config files, env vars,
  or DB rows often override code defaults.
- `HTTP 200` and present DOM nodes do not prove clean server logs or unclipped,
  non-overlapping, finished UI renders—check runtime logs (`riff observe`) and
  visual/waterfall browser evidence.
- Publishing a shared library/SDK with only internal tests green misses breaking
  defaults and export bugs in consumer repos; run downstream canaries first.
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
