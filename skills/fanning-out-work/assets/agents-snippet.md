## Fan-out work

- List every slice before starting; account for every slice in the final summary.
- Freeze shared interfaces before parallel writes; give every writer its own git
  worktree and disjoint `.riff/task-contract.toml` `allowed_globs`.
- State exact verification commands and skill invariants in every worker brief;
  serialize heavy builds (`heavy = true` / host lock) to respect RAM limits.
- Require explicit verifier-fix ack/re-verify handshakes until clean or `BLOCKED`,
  rebase sequentially onto base, and re-run full verification post-merge.
- Keep `PASS`, `ISSUES`, and `BLOCKED` separate; gaps and `BLOCKED` are not passes.
