# Sources

pstack (`cursor/plugins`, MIT) prompted the skill; its swarm protocol is rewritten
here in tool-neutral terms. Re-verified on 2026-12-04.

| Source | What this skill takes from it |
|---|---|
| Anthropic, "Building effective agents" (2024), section "Parallelization" (re-checked 2026-12-04) | Two forms: sectioning (independent subtasks in parallel) and voting (the same task several times); aggregate programmatically |
| pstack `skills/swarm/SKILL.md` (`cursor/plugins` `3fa33bb`, MIT; URL checked 2026-12-04) | Frame the done predicate and the shape (slices, race, mixed); declare the race rule before spawning; own writable output per worker; standalone briefs naming exact SHAs and method; PASS / ISSUES / BLOCKED with every provable issue; proceed with N-1 on dropout; one retry for a result missing required fields, then a gap; gaps are not passes; one consolidated report |
| pstack `skills/arena/SKILL.md`, `skills/interrogate/SKILL.md` (same commit) | Races repeat one brief and pick a base; coverage is a partition, not a race |
| pstack `skills/poteto-mode/worker.md` (`cursor/plugins` `2f87c85`, MIT; read 2026-12-21) | The kickoff brief's acceptance bar is the whole bar; workers do not add unrequested gates or expand scope, and surface irreversible blockers explicitly |
| pstack `skills/principle-separate-before-serializing-shared-state/SKILL.md` (`cursor/plugins` `aa9d1df`, MIT; read 2026-12-21) | Eliminate shared write targets first (separate per-worker outputs merged on read); two writers touching one state file is still shared mutation, and instructions are not concurrency control |
| Git documentation, `git-worktree` and `git-merge-tree` (read 2026-12-04) | Isolate candidate branches with throwaway `git worktree add --detach` / `remove`; check pairwise merge conflicts without touching the index or working tree via `git merge-tree --write-tree` (Git 2.38+) |

URLs:

- https://www.anthropic.com/research/building-effective-agents
- https://github.com/cursor/plugins/tree/main/pstack
- https://git-scm.com/docs/git-worktree
- https://git-scm.com/docs/git-merge-tree
