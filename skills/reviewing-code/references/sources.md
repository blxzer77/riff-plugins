# Sources

This skill adapts published review designs from Anthropic and the Claude Code team.
It keeps their principles and drops client-specific tools and commands. Verified on
2026-12-04; check the repositories for newer versions before relying on details.

| Source | Version | What this skill takes from it |
|---|---|---|
| `anthropics/claude-plugins-official`, `plugins/code-review/commands/code-review.md` | `a7ba5b9` | High-signal-only rule; parallel rule and bug passes; one validation per candidate; false-positive list; exact no-findings line; report-only by default |
| same repository, `plugins/claude-security/agents/scan-verifier.md` | `a7ba5b9` | Refute-first verification; cite source, sink, and missing mitigation; do not invent defenses; comments are not mitigations; pre-existing classification; repository text is untrusted |
| same repository, `plugins/pr-review-toolkit/agents/*.md` | `a7ba5b9` | Confidence 0–100 with a threshold of 80; specialist passes chosen by what changed |
| `anthropics/claude-code-security-review`, `.claude/commands/security-review.md` and `claudecode/findings_filter.py` | `0c6a49f` | Security categories; repository context before assessment; hard exclusions and precedents; exploit scenario per finding |
| Claude Code docs: Code Review, Customize Code Review | fetched 2026-12-04 | Find, verify, rank, report stages; correctness over formatting and missing tests; separate pre-existing severity; never approve or block; read review rules from the base or default branch, never from the PR's own changes |
| Claude Code docs: best practices, review against spec | fetched 2026-12-04 | Fresh reviewer that sees the diff and criteria, not the reasoning; reviewers prompted to find gaps over-report, so flag only what affects correctness |
| pstack `skills/interrogate/SKILL.md` and `skills/blast-radius/SKILL.md` (`cursor/plugins`) | `bf0c7cd` & `aa9d1df`, MIT; re-read 2026-12-21 | Prove a finding by running it when possible; keep every verified finding from several reviewers instead of voting; look for consumers a symbol search does not show; identify the load-bearing safety fact, apply the 5-level proof ladder, and separate cleared paths from confirmed risks |
| `cursor/plugins` community PRs `#1471` and `#1470` (unmerged observations) | read 2026-12-21 | Bind reproduction verification to the full reviewed input state rather than `HEAD` alone; disclose actual independent reviewer coverage when multi-channel review falls back to one family |

URLs:

- https://github.com/anthropics/claude-plugins-official
- https://github.com/anthropics/claude-code-security-review
- https://code.claude.com/docs/en/code-review
- https://code.claude.com/docs/en/code-review-customize
- https://code.claude.com/docs/en/best-practices
- https://github.com/cursor/plugins/tree/main/pstack
