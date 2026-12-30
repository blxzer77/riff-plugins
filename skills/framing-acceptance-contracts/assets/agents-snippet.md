## Acceptance contracts

- For multi-file, refactors, or unattended tasks, lock scope and observable
  criteria in git-ignored `.riff/task-contract.toml` (`riff contract task-lock`)
  before editing; reserve tracked `.riff/contract.toml` for human-locked repo
  baselines and `retired_globs` waivers.
- Log reversible non-obvious decisions in `.riff/decisions.tsv`, never widen
  `allowed_globs` silently, and never weaken tests or skip assertions.
- Run `riff verify run` first and `riff contract check` second after the final
  edit, then clear ephemeral task contracts (`riff contract task-clear`) on land.
