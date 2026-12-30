## Debugging

- Reproduce a reported failure before editing code (inspect `.riff/evidence/`
  probe logs/screenshots and `riff verify run --probe <id>` when available), and
  keep a test that fails first for the reported reason.
- Treat the reporter's guess as a hypothesis; refute upfront when evidence disagrees.
- Fix where the wrong state is produced, not where it surfaces—never widen a
  `catch`, add blind retries, or drop bad input to hide symptoms.
- When >=2 related defects appear in one user flow, sweep the whole flow and
  batch-fix the remaining cluster; run `git bisect` only in a detached worktree.
- Verify with the original failing reproduction and report before/after evidence.
