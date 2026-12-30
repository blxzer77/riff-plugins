# Riff Engineering Suite for Kettu

Unifies the `riff-plugins` software development stack into a single native Kettu plugin across all your computers, designed around **"Open Field Inside, Hard Mechanical Walls at the Edges"**:

- **Full Engineering Skill Suite**: root-cause debugging, strict TypeScript, behavioral testing, module boundaries, data/schema evolution, acceptance contracts, `.riff/verify.toml` harnesses, landing/CI hygiene, ADRs, pragmatic design/code reviews, TLA+ invariant checking, performance measurement, primary-source web research, and LLM application engineering.
- **`riff` MCP Server (`stdio`)**: exposes deterministic verification, acceptance contract, review, web lookup, diagnostics, and insights tools across every enabled agent in Kettu.
- **7 Adaptive Development Workflows (`format: 2`, bilingual `en` / `zh-CN`)**:
  - **Fast 2-Stage Frontier Loops** (default for daily delivery — no cold-session framing or duplicate verify roundtrips):
    - `Feature Delivery` (`feature-delivery` / 功能需求快速无人值守交付): high-freedom autonomous build + `.riff/task-contract.toml` + mechanical self-verify -> single fresh heterogeneous read-only audit (pragmatic merge-blocker bar, Round 2+ scope freeze, 3-round redesign circuit-breaker).
    - `Bugfix Closed Loop` (`bugfix-closed-loop` / 缺陷快速复现与根因修复闭环): isolated reproduction + root-cause fix + Bug-Cluster Whole-Flow Sweep + mechanical self-verify -> fresh heterogeneous read-only audit.
  - **Strict Multi-Stage Pipelines** (reserved for high-blast-radius migrations, cutovers, harness bootstrap, release gates, and empirical evals):
    - `Refactor & Schema Evolution` (`refactor-and-migration` / 模块重构与数据安全演进): consumer mapping & baseline pinning -> incremental split or 2x-idempotent migration -> fresh compatibility/rollback verification -> read-only architecture audit.
    - `SDK & Dependency Cutover` (`sdk-upgrade-cutover` / 上游 SDK 升级与临时补丁清理): breaking-delta & shim inventory -> full caller cutover & shim purge -> populated-data auth/session-restart & browser verification -> clean-cutover audit.
    - `Bootstrap Verification Harness` (`bootstrap-verify` / 接入与修复端到端验证基建): read-only survey -> `.riff/verify.toml` + `.gitignore` (`allowed_paths` guarded) live proof -> anti-vacuity audit.
    - `Pre-Release Full Audit` (`release-audit` / 上线前全站巡检与发布门禁): live topology & pre-verified rollback check + `riff verify --full` / `--target-url` smoke -> isolated `.riff/**` drift repair -> Go/No-Go report with one crisp Tier-2 authorization gate.
    - `Skill & Agent Evaluation Loop` (`skill-and-agent-eval` / Skill 与 Agent 能力迭代评测闭环): `riff insights` & oracle baseline -> minimal high-freedom authoring -> `scripts/eval_suite.py` L0-L3 paired benchmarks -> anti-overfitting audit.
- **5 Cross-Agent Slash Commands**: `/verify`, `/audit-web`, `/contract`, `/audit-diff`, `/diagnose`.
- **4 Portable Development Roles**: `Autonomous Builder` (3-tier autonomy), `Independent Auditor` (pragmatic merge-blocker bar & 3-round circuit-breaker), `E2E & Browser Verifier` (`.riff/verify.toml`-first & Live-App Handoff Preflight), and `Systems & Module Architect` (high-freedom repo-grounded architecture).
- **Live `Riff Verify` Side Pane, Host Health Page & Git Guard**: inspect worktree/project verification receipts, contract/weakening findings, and `browser-report.md` in the session side panel, trigger incremental or `--full` runs, check per-host `riff doctor` health, and block `git push --force`, direct pushes to `main`/`master`, and `--no-verify` bypasses in interactive sessions (paired with host-level `riff hook` enforcement for CLI and background sessions).

## Host Prerequisites

Install the single static `riff` binary onto `PATH` (for example `/usr/local/bin/riff` or `~/.local/bin/riff`) on each host that executes sessions, and keep search API keys strictly local in `~/.riff/config.json` (`0600`). Chrome or Chromium is required on hosts running `browser_sweep` / `browser_flow` probes.
