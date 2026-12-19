---
status: accepted
date: "2026-12-20"
---

# 0007. Enforce byte-capped failure feedback, monotonic ephemeral task contracts, and risk-gated independent review

## Context and problem

Alongside the friction, latency, and resident-token fixes in [ADR-0006](0006-session-attribution-and-incremental-verification.md), three gaps remained in `riff`'s failure-repair, task-contract, and high-risk review workflows ([ADR-0002](0002-deterministic-verification-runtime-and-evidence-gate.md), [ADR-0003](0003-acceptance-contracts-and-anti-weakening.md)):

1. **Unbounded, low-signal failure feedback**: Auditing `41` production `BLOCK`/`DEGRADED_ALLOW` messages showed a `738.6`-char mean and `4,541`-char max caused by duplicate `stale_evidence`/`missing_evidence` lines across `gate.rs` and `contract.rs`, repeated `74`-char SHA-256 hashes, unbounded `{:?}` path dumps, and an `egress.rs` regex falsely redacting `passes: verification` (`5/41` blocks). Meanwhile, `probe.rs` kept only the *first* `1,500` chars—truncating tail assertions in `cargo test`/`pytest`/`tsc` while leaking ANSI codes—and `PASS` runs printed every command verbatim. Primary specs and research confirm the cost: [Codex CLI](https://learn.chatgpt.com/docs/hooks.md) spills hook output above `~2,500` tokens; [Claude Code](https://code.claude.com/docs/en/hooks) requires objective factual hook phrasing to avoid prompt-injection defenses; [Anthropic](https://www.anthropic.com/research/building-c-compiler) ([tool use](https://www.anthropic.com/research/writing-tools-for-agents), [advanced tool use](https://www.anthropic.com/research/advanced-tool-use)) showed concise summaries plus disk logs cut cost `~12x` (`$5.01 -> $0.40`); and [TENET (2026-07)](https://arxiv.org/html/2509.24148v3) measured `~100k` extra input tokens during verbose test-repair loops.
2. **Task-specific criteria vs. tracked repository contracts**: Writing per-task `allowed_globs` or `[[criteria]]` into tracked `.riff/contract.toml` churns git history and invalidates `workspace_digest`; omitting them leaves task-level scope unenforced. [Anthropic's long-running harness study](https://www.anthropic.com/research/harness-design-long-running-apps) showed temporary file-based sprint contracts align acceptance criteria before coding.
3. **High-risk review vs. cross-family LLM false-reject rates**: Deterministic probes do not catch every security, concurrency, or migration defect, yet 2026 empirical benchmarks prove cross-family LLM review must not be a default hard gate:
   - [Song (2026-10)](https://arxiv.org/html/2610.01471v2) (`900` sessions / `150` seeded defects) found fresh-context review (`CCR`) and frontier cross-model review (`XMR`) had only `41.2%` Jaccard overlap (`1 CCR + 1 frontier XMR` reached `56.7%` vs. `42.7%` for `2 CCR`, `p=.006`), but lightweight cross-family models scored worse (`F1 24.0–27.0%` vs. `28.6%`), cross-model review carried `~9.4%` bias false positives, and repeated same-context self-review inflated false positives `+62%` with zero recall gain.
   - [Shen et al. (2026-12)](https://arxiv.org/html/2611.33639v2) (`1,800` evals / `12` models / `6` families / `90` Django patches) showed no single AI review setup works as a hard gate: Opus 5.5 `high` missed `41%` of buggy patches (`max` added zero catches), while strict cross-family reviewers (e.g., Gemini 4 Neon `high`) missed only `10%` of buggy patches while falsely rejecting **`33%` of correct patches**.
   - Anthropic's Opus 4.5 -> 4.6 ablation found routine-task evaluators are pure overhead (conditional end-of-task QA paid off only past a model's reliable boundary at `~8.3%` of cost), and [Cursor Bugbot](https://cursor.com/blog/building-bugbot) lifted fix adoption `52% -> >70%` by filtering lint/doc noise and fetching context dynamically.

## Decision drivers

- **Actionable, cache-safe channel budgets**: Failure feedback must deliver root cause, single-probe repro command, ANSI-stripped head+tail excerpts, and disk log paths inside strict UTF-8 byte caps in objective tone.
- **Monotonic baseline integrity**: Ephemeral task contracts must tighten boundaries and criteria without dirtying git, mutating `workspace_digest`, or weakening any baseline `.riff/contract.toml` rule.
- **Vendor-neutral, risk-gated independent review**: High-risk changes deserve a zero-token deterministic hazard checklist plus an opt-in fresh-process external reviewer—never default LLM hard-blocking or same-context self-review loops.

## Considered options

1. Build a byte-capped `FailurePacket` projection with persisted probe logs, a git-ignored `.riff/task-contract.toml` overlay governed by a monotonic tightening algebra, and a vendor-neutral `riff verify review` pipeline defaulting to `mode = "off"` (zero-token deterministic high-risk checklist + optional fresh-process external verifier).
2. Enforce cross-family LLM review as a default `Stop`/`PreCommit` hard gate and stream raw probe stdout/stderr into hook reasons and MCP outputs.
3. Edit tracked `.riff/contract.toml` directly per task and rely on manual human review with unbudgeted probe output.

## Decision

We will adopt Option 1 across `features/verify` and `crates/riff-core`, because it delivers high-signal bounded feedback and non-weakening per-task contracts while keeping independent review aligned with empirical precision/recall limits:

1. **Byte-capped actionable `FailurePacket` & persisted logs** (`feedback.rs`, `probe.rs`, `gate.rs`, `egress.rs`):
   - Project `EvidenceReceipt` via `build_failure_packet()` into at most `3` `FailureItem`s (prioritizing failures over `BLOCKED` probes + `truncated_items`), with `12`-char digest, `<= 160`-char headline, `riff verify --probe <id>` repro, `<= 800`-char tail excerpt, service log tail (`<= 15` lines / `<= 600` chars), and disk log path.
   - Update `probe.rs` to strip ANSI escapes (`strip_ansi`), combine stdout+stderr, and keep `head(200 ch) + tail(1,200 ch)` (`head_tail_excerpt`) while persisting full ANSI-stripped, `redact_text`-redacted logs at `.riff/evidence/runs/<run_id>/probes/<sanitized_id>.log` (`0600`, symlink-safe).
   - Enforce strict UTF-8 byte caps: Hook `Stop`/`PreCommit` reason **`<= 1,200 B`** (`render_hook_reason`, objective factual tone, deduplicated violations, max `5` listed paths—well under Codex's `2,500`-token spill limit); CLI/MCP **`PASS <= 400 B`** and **`FAIL/BLOCKED <= 3,500 B`** (`render_cli_summary`). Fix `egress.rs` so `passes: verification` is never mis-redacted.
2. **Monotonic ephemeral task-contract overlay** (`overlay.rs`, `contract.rs`, `trust.rs`, `workspace.rs`):
   - Exclude git-ignored `.riff/task-contract.toml` from `compute_digest()` so overlay lifecycle edits never invalidate `workspace_digest`.
   - Reuse the `version = 1` `AcceptanceContract` TOML schema (`parse_contract`), support optional `$RIFF_HOME` ledger locking (`task_contract_sha256`, `task_contract_locked_at`), and provide symlink-safe `clear_task_contract()`.
   - Enforce a **monotonic tightening merge algebra** `merge_contracts(baseline, task)` that can *only* tighten baseline `.riff/contract.toml`: `allowed_globs` intersection (paths must match both sets), `forbidden_globs` union, `allow_test_modifications` AND, `forbid_test_skips`/`forbid_assertion_reduction` OR, `docs_fast_path` AND, and `criteria` union by `id` (merging required `probes` on shared IDs without dropping baseline probes).
3. **Vendor-neutral, risk-gated independent review** (`review.rs`, `trust.rs`, `settings.rs`):
   - Add `verify.review` (`mode: "off" | "advisory" | "enforce"`, default **`"off"`**, optional `command`, `timeout_secs`, `risk_tiers`) in `$RIFF_HOME/config.json`—never default-enforcing LLM review given Shen et al.'s `33%` false-reject rate and Song's `9.4%` cross-model bias rate.
   - Run a **zero-token deterministic high-risk diff checklist** (`scan_high_risk_diff`) over added lines (`+`) flagging `unsafe {`/`unsafe fn`, TLS verification disables (`danger_accept_invalid_certs`, `verify=False`, `InsecureSkipVerify`), auth/JWT signature bypasses, and destructive SQL (`DROP TABLE`, `TRUNCATE TABLE`, unbounded `DELETE FROM`) in `<= 160`-char findings.
   - When `verify.review.command` is configured, run it in a **single fresh process** (avoiding vendor lock-in and Song's `+62%` same-context self-review FP spike) with a bounded JSON stdin payload (diff `<= 16 KB`, zero secrets) and bounded timeout, persisting digest-bound `.riff/evidence/review.json` (`0600`) anchored in `$RIFF_HOME`'s ledger (`latest_review_sha256`/`latest_review_digest`/`latest_review_verdict`) and rendering summaries `<= 1,200 B`.

## Consequences

- Good: Hook reasons stay `<= 1,200 B` in objective prose, tail test assertions surface immediately with one-command repro and full redacted disk logs, tasks enforce scoped criteria without dirtying `.riff/contract.toml` or breaking `workspace_digest`, and high-risk diffs gain zero-token hazard checks plus opt-in fresh-context review without exposing routine commits to `10–33%` LLM false rejections.
- Bad:
  - *Agents and developers debugging >3 simultaneous failures* pay an extra file read of `.riff/evidence/runs/<run_id>/probes/<id>.log` because inline `FailurePacket` output caps items at `3` and elides middle stdout lines.
  - *Task orchestrators* cannot use `.riff/task-contract.toml` to relax an overly broad baseline rule (relaxation requires editing and re-locking `.riff/contract.toml`), and forgetting `task-clear` leaves stale task rules active.
  - *Security-critical teams* do not get automatic semantic LLM review out of the box (`mode = "off"` default; deterministic scanner checks only syntactic hazards), so enabling `advisory`/`enforce` with an external frontier reviewer shifts API cost, latency, and residual false positives onto those opting in.
- Follow-up: Wire `FailurePacket` into `cli.rs`/`gate.rs`/`mcp.rs`, expose `riff contract task-lock`/`task-clear` and `riff verify review` CLI subcommands, and measure review precision in `riff insights` before revisiting defaults.

## Confirmation

Enforced by unit and behavioral tests in `feedback.rs` and `probe.rs` (ANSI stripping, `200+1,200` head+tail slicing, UTF-8 byte caps `<= 1,200 B`/`<= 400 B`/`<= 3,500 B`, top-3 failure-over-blocked ordering, `0600` symlink-safe logs); `workspace.rs`, `overlay.rs`, `contract.rs`, and `trust.rs` (`.riff/task-contract.toml` digest exclusion, monotonic merge invariants across every field, lock/tamper/clear); `review.rs` and `settings.rs` (`mode = "off"` default, deterministic scanner precision, fresh-process external verifier stub + digest-bound `review.json` + ledger check); plus `cargo test --workspace --locked` and `python3 scripts/validate.py --strict`.

## Options in detail

### Option 1: Byte-capped `FailurePacket` + monotonic `.riff/task-contract.toml` + opt-in risk-gated review

- Good, because every channel obeys strict byte/token budgets, overlays are mathematically non-weakening, and independent review stays vendor-neutral and grounded in empirical false-reject bounds.
- Bad, because maintainers own a second contract file lifecycle and digest-bound `review.json` ledger integration.

### Option 2: Default cross-family LLM hard gate + raw stdout/stderr streaming

- Good, because reviewers inspect full raw output and cross-family models can catch some semantic bugs tests miss.
- Bad, because strict cross-family reviewers falsely reject up to `33%` of correct patches ([Shen et al., 2026-12](https://arxiv.org/html/2611.33639v2)), same-context retries add `+62%` false positives ([Song, 2026-10](https://arxiv.org/html/2610.01471v2)), and raw logs breach Codex's `2,500`-token spill cap.

### Option 3: Mutate tracked `.riff/contract.toml` per task + manual review only

- Good, because only one contract file exists and zero review code is maintained.
- Bad, because per-task edits churn tracked git files and invalidate `workspace_digest`, unbudgeted output hides tail assertions, and obvious added hazards (`unsafe`, disabled TLS, `DROP TABLE`) go unflagged.
