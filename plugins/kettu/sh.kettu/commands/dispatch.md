---
description: Assemble a redacted, structured cross-repo handoff packet and dispatch it to a target project session or Bot
arguments:
  - name: target_repo
    help: Target repository name, project key, or path receiving the handoff
  - name: goal
    help: Concrete outcome the target repository session should deliver
  - name: non_goals
    help: Optional scope boundaries or frozen areas to leave untouched
    required: false
skills: [framing-acceptance-contracts, landing-changes]
mcp: [riff]
---
Assemble a compact, redacted cross-repo handoff packet and dispatch it cleanly instead of making the user copy-paste prompts or session UUIDs across windows.
Target repository: {{target_repo}}
Goal: {{goal}}
Non-goals (if specified): {{non_goals}}

1. Collect authoritative source context from the current repository before dispatching: `sourceRepo`, `sourceBranch`, `sourceSha` (`git rev-parse --short HEAD`), and verified `contractOrEvidence` (latest `.riff/evidence/latest.json` receipt digest, `riff verify canary` command, or landed commit/PR reference).
2. Populate a structured handoff packet with `sourceRepo`, `sourceBranch`, `sourceSha`, `targetRepo`, `goal`, `contractOrEvidence`, concrete observable `acceptanceCriteria`, and `nonGoals` (aligned with `buildCrossRepoHandoffPacket`). Scrub every API key, bearer token, credentialed URL, private key, password, or raw internal session UUID before dispatch and verify zero secrets remain.
3. Dispatch the redacted `handoffPrompt` directly to the target project session or Bot (`start_session` / `handoff_to_bot` when available; otherwise emit the single ready-to-run redacted handoff packet verbatim) and report the target repo, pinned source SHA, acceptance criteria, and any `Not verified` cross-repo integration checks.
