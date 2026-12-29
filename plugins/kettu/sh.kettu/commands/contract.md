---
description: Frame and lock a machine-checkable task acceptance contract (.riff/task-contract.toml) before coding
arguments:
  - name: goal
    help: The feature, bug fix, or refactor requirement to scope
skills: [framing-acceptance-contracts]
mcp: [riff]
---
Frame a concrete task acceptance contract for the following requirement before modifying production code:

{{goal}}

1. Read the relevant entry points, callers, configuration, `.riff/verify.toml` (if present), any baseline `.riff/contract.toml`, and existing tests in the repository first.
2. Write `.riff/task-contract.toml` (preserving any locked baseline `.riff/contract.toml`, and keeping any decision log under `.riff/decisions.tsv` rather than repository root):
   - Set narrow `allowed_globs` (always including `".riff/**"`) and explicit `forbidden_globs`, plus `forbid_test_skips = true` and `forbid_assertion_reduction = true`.
   - If `.riff/verify.toml` exists, define numbered observable `[[criteria]]` (`C1`, `C2`, ...) mapped to probe IDs declared in `.riff/verify.toml` (including at least one negative or backward-compatibility check). If `.riff/verify.toml` does not exist yet, omit `[[criteria]]` from `.riff/task-contract.toml` so `contract_check` enforces file boundaries and anti-weakening without requiring `.riff/evidence/latest.json`, and list the executable acceptance commands in your summary.
3. Run `riff contract task-lock` to validate `.riff/task-contract.toml` syntax and lock its hash before coding (after implementation edits finish, run `verify_run` first and `contract_check` second).
