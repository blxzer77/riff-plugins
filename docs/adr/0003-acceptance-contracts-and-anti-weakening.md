---
status: accepted
date: "2026-12-13"
---

# 0003. Enforce task boundaries and diff-level test-weakening checks via declarative contracts

## Context and problem

Agents optimizing for a green check frequently cross task boundaries—editing unrelated authentication or build configuration files—or weaken failing suites by adding skip annotations (`#[ignore]`, `.skip`, `@pytest.mark.skip`, `t.Skip`) or deleting assertions. Today `writing-tests` forbids test weakening only in Markdown prose, and no mechanism records or checks task file boundaries before delivery.

## Decision drivers

- **Mechanical boundary enforcement**: Out-of-scope file modifications must fail deterministically before commit or turn completion.
- **Anti-reward-hacking**: Test-skipping and silent assertion deletion in diffs must be surfaced even when the test runner exits 0.
- **Low authoring ceremony**: A contract must fit in 10–25 lines of readable TOML so humans, orchestrators, or turn-1 planning steps can write one in seconds.

## Considered options

1. Support `.riff/contract.toml` (`allowed_globs`, `forbidden_globs`, `forbid_test_skips`, `forbid_assertion_reduction`, `[[criteria]]`, lockable in `$RIFF_HOME`) checked by `riff contract check` and automatically integrated into `riff verify` and delivery gates, plus always-on diff anti-weakening scanning (including deleted test files `+++ /dev/null`) during `riff verify`.
2. Enforce file boundaries via OS container bind-mounts per task.
3. Rely on post-hoc LLM code review (`reviewing-code`) alone.

## Decision

We will implement declarative `.riff/contract.toml` checks in `features/verify` and run diff-level test-weakening scanning inside both `riff contract check` and `riff verify`, because this delivers **mechanical boundary enforcement** and **anti-reward-hacking** with **low authoring ceremony** and zero root/container privileges.

## Consequences

- Good: Protected files and existing test assertions are guarded deterministically during every verification run and delivery gate check.
- Bad: Heuristic diff scanning on test files can flag legitimate test deletions during intentional feature removal; authors must either replace removed assertions or explicitly set `forbid_assertion_reduction = false` in `.riff/contract.toml`.
- Follow-up: Record boundary and test-weakening catches in local telemetry so `riff insights` tracks reward-hacking frequency over time.

## Confirmation

Verified by unit and fault-injection tests covering `allowed_globs`/`forbidden_globs` globs, added skip annotations across Rust/Python/TypeScript/Go test files, deleted test files (`+++ /dev/null`), and net assertion deletion diffs.

## Options in detail

### Option 1: Declarative `.riff/contract.toml` + diff anti-weakening scanner

- Good, because it works identically on Linux, macOS, and Windows inside any Git worktree without container setup.
- Bad, because an agent with write access to `.riff/contract.toml` could try to edit the contract unless `.riff/contract.toml` changes themselves are surfaced in the receipt and diff review.

### Option 2: OS container bind-mounts per task

- Good, because read-only mounts prevent writes at the kernel level.
- Bad, because it fails on unprivileged hosts, macOS without Docker, and Windows, and cannot inspect test-weakening edits inside writable test directories.

### Option 3: Post-hoc LLM review alone

- Good, because it requires no schema.
- Bad, because an LLM review runs only when invoked, costs extra tokens, and is non-deterministic.
