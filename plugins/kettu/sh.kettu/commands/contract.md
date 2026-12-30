---
description: Frame and lock a machine-checkable task acceptance contract (.riff/task-contract.toml) before coding
arguments:
  - name: goal
    help: The feature, bug fix, or refactor requirement to scope
skills: [framing-acceptance-contracts]
mcp: [riff]
---
Frame a concise task acceptance contract for the following requirement before editing production code:

{{goal}}

1. Inspect the affected entry points, callers, tests, `.riff/verify.toml` (if present), and any baseline `.riff/contract.toml`; separate the underlying goal from any prescribed mechanism before locking scope.
2. Write git-ignored `.riff/task-contract.toml` following `framing-acceptance-contracts` (narrow `allowed_globs`, explicit freeze/forbidden globs, anti-weakening flags, and observable criteria including an unchanged-behavior clause where relevant; record reversible forks in `.riff/decisions.tsv`).
3. Lock and validate the contract with `riff contract task-lock` (`contract_task`), then run `riff verify run` and `riff contract check` after final edits.
