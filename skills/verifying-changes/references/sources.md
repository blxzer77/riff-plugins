# Sources

pstack (`cursor/plugins`, MIT) prompted the skill; its practices are rewritten here
and checked against the sources below. Re-verified on 2026-12-04.

| Source | What this skill takes from it |
|---|---|
| Claude Code docs, "Best practices for Claude Code" (re-checked 2026-12-04) | Give the agent a pass/fail check to run; ask for evidence (the command it ran and its output), because "all tests pass" on its own tells you very little; prefer a checker who did not write the code |
| pstack `skills/principle-prove-it-works/SKILL.md` (`cursor/plugins` `bf0c7cd`, MIT; URL checked 2026-12-04) | Verify against the real artifact, not a proxy, a self-report or "it compiles"; script the check when you can |
| pstack `skills/blast-radius/SKILL.md` and `skills/poteto-mode/playbooks/bug-fix.md` (same commit) | Look for consumers a symbol search does not show; "inconclusive" or the wrong surface is not a pass |
| pstack `skills/create-verification-skill/SKILL.md` (`cursor/plugins` `3fa33bb`, MIT) | Observe what a dry run or test mode actually skips; ready means usable; kill only what you started and keep the evidence; list what a stand-in did that the real target will not |
| pstack `skills/poteto-mode/playbooks/shipping.md` (same commit) | A verdict from the author does not count; a verdict covers one patch; read the result back after a merge, because a command can report success when work was only queued |
| pstack `automations/benny/skills/reproduce-and-fix-issues/SKILL.md` and its `references/verify-existing-fix.md` (`cursor/plugins` `bf0c7cd`, MIT) | Run the same check on the base and on the fix with the reporter's data and environment; no baseline, no fix claim; confirmed, insufficient or inconclusive, naming the side that could not be measured; evidence shows the final state where broken and fixed differ |
| Git documentation, `git-worktree` (read 2026-12-04) | Inspect or test another branch in a throwaway detached worktree (`git worktree add --detach`) and remove it (`git worktree remove`) without disturbing the active checkout |
| SQLite documentation, `ALTER TABLE` (read 2026-12-04) | `ALTER TABLE ADD COLUMN` only edits schema text and supplies the constant `DEFAULT` on read for existing rows rather than backfilling row-specific values |

URLs:

- https://code.claude.com/docs/en/best-practices
- https://github.com/cursor/plugins/tree/main/pstack
- https://git-scm.com/docs/git-worktree
- https://www.sqlite.org/lang_altertable.html
