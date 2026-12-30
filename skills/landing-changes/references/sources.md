# Sources

This skill distills PR landing, review-comment triage, bounded CI self-healing,
and branch/retirement hygiene practices from primary engineering references and
production coding-agent telemetry. Verified on 2026-12-30.

| Source | What this skill takes from it |
|---|---|
| `RecursionFoundry/recursion-foundry-ci` (checked 2026-12-30) | Commit-SHA-bound CI inspection and approvals, bounded automated CI retry caps, and hard safety halts on unauthorized workflow/CI definition changes |
| `openai/symphony` `SPEC.md` (checked 2026-12-30) | Concrete proof-of-work PR summaries pairing verified evidence with explicit `Not verified` gaps |
| `obra/superpowers` (`receiving-code-review`, `finishing-a-development-branch`; checked 2026-12-30) | Anti-sycophancy verification of incoming review comments in source before editing; disciplined branch/worktree cleanup on landing |
| `riff-plugins` ADR-0007 (`.riff/task-contract.toml`, `riff contract task-clear`, `retired_globs`) | Ephemeral task-contract cleanup, monotonic anti-weakening boundaries, and human-locked feature retirement hygiene |

URLs:

- https://github.com/RecursionFoundry/recursion-foundry-ci
- https://github.com/openai/symphony
- https://github.com/obra/superpowers
