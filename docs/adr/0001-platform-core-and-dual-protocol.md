---
status: proposed
date: "2026-12-13"
---

# 0001. Split platform core from features and serve CLI, hooks, and dual-revision stdio MCP from one binary

## Context and problem

In `riff 0.2.2`, `crates/riff/src/main.rs` delegates directly to `riff_web::cli::main`, and `features/web` owns platform-wide facilities (`$RIFF_HOME`, `config.json`, session locks, `DecisionProvider`, `riff prompt`, and `riff hook`). Adding deterministic runtime verification (`riff verify`), cross-agent diagnostics (`riff doctor`), and local telemetry (`riff insights`) across Claude Code, Codex, Antigravity, and Pi requires deciding how features share state and how multiple coding agents invoke them without duplicating logic or breaking static musl builds.

## Decision drivers

- **Acyclic module boundaries**: `features/verify` must not depend on `features/web` (or vice versa).
- **Single static binary**: `.github/workflows/release.yml` builds static `musl` binaries on Linux alongside macOS and Windows archives without runtime dynamic library dependencies.
- **Cross-agent reach**: Claude Code (`2.1.346`), Codex (`0.177.3`), Antigravity (`1.5.30`), and Pi (`1.10.0`) differ in hook wire formats and support both shell CLIs and MCP stdio servers across MCP revisions `2025-03-26` and `2026-07-28`.
- **Zero regression**: Existing `riff web`, `riff init`, `riff prompt`, and `riff hook` behavior and byte-stable outputs must remain intact.

## Considered options

1. Extract `crates/riff-core`, keep `features/web` and `features/verify` sibling crates, and expose both CLI/hooks and a dual-revision stdio `riff mcp` server from `crates/riff`.
2. Ship separate binaries or Node/Python sidecar MCP wrappers per feature and per host agent.
3. Keep adding verification, doctor, and MCP modules directly inside `features/web`.

## Decision

We will extract `crates/riff-core` as the shared platform kernel, place verification in a sibling `features/verify` crate, and serve CLI commands, multi-agent lifecycle hooks, and a dual-revision newline-delimited JSON-RPC 2.0 stdio MCP server (`riff mcp`, supporting both `initialize` for `2024-11-05`/`2025-03-26` and `server/discover` for `2026-07-28`) from the single `riff` binary, because this satisfies **acyclic module boundaries**, **single static binary**, **cross-agent reach**, and **zero regression** simultaneously.

## Consequences

- Good: Every coding agent gets identical budgets, SSRF protections, workspace digests, and byte-capped outputs whether it invokes `riff` via shell CLI, lifecycle hooks, Pi TypeScript extensions, or MCP stdio.
- Bad: Maintainers of `crates/riff` own a custom minimal JSON-RPC MCP stdio loop instead of offloading protocol framing to an external Node/Python SDK, and must test both stateful (`initialize`) and stateless (`2026-07-28` `server/discover`) handshakes.
- Follow-up: Generalize `scripts/gen-manifests.py` and `.github/workflows/release.yml` to validate multiple `plugins/*/source.json` descriptors against `Cargo.toml`.

## Confirmation

Enforced by Cargo's crate graph (`features/web` and `features/verify` cannot import each other), `cargo test --workspace --locked`, `scripts/gen-manifests.py --check`, and integration tests driving `riff mcp` with both `2025-03-26` and `2026-07-28` JSON-RPC frames.

## Options in detail

### Option 1: `riff-core` + sibling feature crates + unified CLI/hook/MCP binary

- Good, because one static binary distributes every capability and enforces strict compile-time feature isolation.
- Bad, because refactoring imports out of `features/web` requires careful re-exports to preserve existing test compatibility.

### Option 2: Separate binaries or Node/Python MCP wrappers

- Good, because official Node or Python MCP SDKs come pre-packaged.
- Bad, because users and CI targets would need matching Node/Python environments alongside `riff`, breaking the single-file static install contract of `install.sh`.

### Option 3: Keep everything in `features/web`

- Good, because no Cargo workspace edits are needed initially.
- Bad, because verification, git diff parsing, and process-group management become coupled to HTTP search providers and HTML snapshots, violating module boundary discipline.
