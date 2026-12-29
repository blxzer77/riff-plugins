# Riff Engineering Suite for Kettu

Unifies the entire `riff-plugins` software development stack into a single native Kettu plugin across all your computers:

- **21 Engineering Skills**: root-cause debugging, strict TypeScript, regression testing, module boundary design, data/schema evolution, acceptance contracts, end-to-end & real-browser verification harnesses, ADR authoring, design/code reviews, invariant checking (TLA+), performance measurement, primary-source web research, and LLM application design.
- **`riff` MCP Server (`stdio`)**: exposes `verify_run`, `verify_status`, `contract_check`, `web_search`, `web_fetch`, `insights`, and `doctor` across every enabled agent in Kettu.
- **7 Development Workflows (`format: 2`, bilingual `en` / `zh-CN`)**:
  - `Feature Delivery` (`feature-delivery` / 功能需求无人值守交付): scope & `.riff/task-contract.toml` -> full-stack implementation & tests -> fresh-session real-entry/browser verification -> read-only independent code audit.
  - `Bugfix Closed Loop` (`bugfix-closed-loop` / 缺陷复现与根因修复闭环): isolated reproduction & root-cause proof (`Cannot reproduce` drops cleanly instead of guessing) -> red-to-green regression test & minimal fix -> fresh-session identical re-verification -> read-only audit.
  - `Refactor & Schema Evolution` (`refactor-and-migration` / 模块重构与数据安全演进): consumer mapping & characterization/snapshot pinning -> incremental module split or expand-contract migration (rerun-idempotent on populated copies) -> compatibility verification -> architecture boundary audit.
  - `SDK & Dependency Cutover` (`sdk-upgrade-cutover` / 上游 SDK 升级与临时补丁清理): breaking-delta & workaround inventory -> full caller cutover & monkey-patch/shim removal -> populated-data auth/session-restart & browser verification -> clean-cutover read-only audit.
  - `Bootstrap Verification Harness` (`bootstrap-verify` / 接入与修复端到端验证基建): read-only repository survey -> isolated `.riff/verify.toml` (`allowed_paths` guarded, keeping repositories free of untracked `.agents/`/`AGENTS.md` meta-files) -> anti-vacuity audit.
  - `Pre-Release Full Audit` (`release-audit` / 上线前全站真浏览器巡检): `riff verify --full` multi-role browser & route-coverage audit -> isolated `.riff/**` drift repair -> Go/No-Go release report.
  - `Skill & Agent Evaluation Loop` (`skill-and-agent-eval` / Skill 与 Agent 能力迭代评测闭环): baseline & oracle check -> minimal vendor-neutral Skill/Agent authoring -> isolated paired A/B benchmark & routing check -> anti-overfitting read-only audit.
- **5 Cross-Agent Slash Commands**: `/verify`, `/audit-web`, `/contract`, `/audit-diff`, `/diagnose`.
- **4 Portable Development Roles**: `Autonomous Builder`, `E2E & Browser Verifier`, `Independent Auditor`, `Systems & Module Architect` (portable across agents so `review_of` automatically selects heterogeneous reviewers when available).
- **Live `Riff Verify` Side Pane, Host Health Page & Git Guard**: inspect worktree/project verification receipts, contract/weakening findings, and `browser-report.md` in the session side panel, trigger incremental or `--full` runs, check per-host `riff doctor` health, and block `git push --force`, direct pushes to `main`/`master` (including bare `git push` while checked out on `main`/`master`), and `--no-verify` bypasses in interactive sessions (note: Kettu's `session.permissionRequested` and `session.beforeTool` hooks fire on direct user sessions; keep lightweight host `riff hook` entries enabled for CLI and background workflow step enforcement).

## Host Prerequisites

Install the single static `riff` binary onto `PATH` (for example `/usr/local/bin/riff` or `~/.local/bin/riff`) on each host that executes sessions, and keep search API keys strictly local in `~/.riff/config.json` (`0600`). Headless Chrome or Chromium is required on hosts running `browser_sweep` / `browser_flow` probes.
