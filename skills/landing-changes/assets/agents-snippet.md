## Landing changes

- Verify incoming PR review comments in source before editing; disprove false
  positives with cited evidence and never weaken tests or CI to appease feedback.
- Bind CI fixes to the current head SHA, never modify `.github/workflows/**`
  without authorization, and fail closed after bounded retries.
- Re-run full verification (`riff verify run --tier full` + `riff contract check`)
  after the final rebase, attach proof-of-work + `Not verified`, keep product
  repos free of stray agent meta-files, and delete merged branches/worktrees.
