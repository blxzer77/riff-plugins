---
status: proposed
date: "2026-12-13"
---

# 0002. Bind runtime verification receipts to workspace content digests and enforce delivery gates

## Context and problem

`verifying-changes` and `creating-verification-harnesses` instruct agents in prose to run the real entry point on isolated data, verify state persistence across restarts, clean up spawned processes by PID, and re-run verification after the last edit. In evaluation runs (`sources/pstack.yaml`), agents skipped loading verification skills on a majority of turns or edited files after running checks without re-verifying. We need a deterministic mechanism across Claude Code, Codex, Antigravity, Pi, and Git that proves real runtime verification occurred on the exact delivered workspace snapshot without trapping blocked agents in infinite continuation loops.

## Decision drivers

- **Snapshot freshness**: Any 1-byte edit to tracked or untracked non-ignored files after verification must invalidate prior receipts, while writing evidence files themselves must not invalidate the digest.
- **Zero leaked processes**: Background servers and child workers started during verification must be reaped reliably even on probe failure or timeout.
- **Host protocol fidelity**: Claude Code (`decision: "block"`), Codex (`decision: "block"` or empty exit 0, no plain text), Antigravity (required `decision: "continue"` to block stop vs. `"allow"` to permit stop), and Pi (`agent_before_settle` `continue: true`) use incompatible wire schemas.
- **Deadlock freedom**: Unconfigured repositories must incur zero friction, and genuinely blocked environments must terminate within a bounded retry budget.

## Considered options

1. Build `riff verify` in Rust (using pure-Rust `toml 1.2`, Unix `process_group(0)` reaping, ephemeral loopback ports, and Merkle+porcelain `workspace_digest` receipts) paired with host-specific `riff hook stop`/`pretooluse`, Pi extension hooks, and a bounded per-digest loop-breaker.
2. Ship POSIX shell helper scripts inside `skills/verifying-changes/scripts/` and rely on prompt instructions to run them.
3. Block unconditionally in `Stop` hooks whenever `cargo test` or `pytest` has not run in the transcript.

## Decision

We will build `riff verify` and `riff verify gate` in `features/verify`, requiring content-hash harness trust under `$RIFF_HOME`, binding `.riff/evidence/latest.json` to a staging-invariant SHA-256 `workspace_digest` (`HEAD^{tree}` + sorted `git --no-optional-locks status --porcelain=v1 -z -uall --no-renames` `symlink_metadata`/content hashes excluding `.riff/evidence/`, plus partial-staging rejection at commit time), reaping Unix subprocess trees by process group (`-pgid` polled to `ESRCH`, with direct-child fallback on Windows), and enforcing delivery gates via stdin-`cwd`-resolved host hooks with both per-digest (2) and monotonic total (4) continuation caps in `$RIFF_HOME/state/gates/<session>.json`, because only this design satisfies **snapshot freshness**, **zero leaked processes** on Unix, **host protocol fidelity**, and **deadlock freedom**.

## Consequences

- Good: Post-verification edits, stale servers on fixed ports, orphan child processes, and unit-test-only false confidence are caught mechanically across all four target agents and `git pre-commit`.
- Bad: Projects must opt in with a `.riff/verify.toml` (or `.riff/contract.toml`) file to activate hard delivery blocking, adding a small authoring step per project or task.
- Follow-up: Provide `riff verify init` templates for common CLI, HTTP service, database migration, and browser UI archetypes.

## Confirmation

Verified by bounded BFS state-space tests on the `(Digest × Receipt × StopGate × LoopBreaker)` state machine, orphan-grandchild fault-injection tests, 1-byte post-verify edit tests, and per-host hook wire-format unit tests.

## Options in detail

### Option 1: Rust `riff verify` runtime + digest-bound receipts + loop-bounded host hooks

- Good, because process groups, port allocation, HTTP/restart/migration/DOM probes, and digest computation behave deterministically across shells and OSes.
- Bad, because adding `toml 1.2` and process lifecycle code increases Rust binary maintenance scope.

### Option 2: Bundled shell scripts + prompt rules

- Good, because scripts ship inside skill folders without rebuilding `riff`.
- Bad, because agents still skip invoking them, Windows lacks POSIX `setsid`/`trap` parity, and prose cannot block `Stop` or `git commit`.

### Option 3: Transcript-parsed unit-test Stop hook

- Good, because it requires no `.riff/verify.toml`.
- Bad, because transcript formats are unstable across agent releases (explicitly documented as unstable by Claude Code and Codex) and passing unit tests do not prove real entry points work.
