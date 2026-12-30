# Git archaeology, ownership walkthroughs, and optional diagrams

Read this when tracing "why was it built this way?" in git/ADR history, mapping
multi-package ownership, or visualizing complex flows (3+ moving parts). Skip
for quick single-file explanations. Verified on 2026-12-30.

## Git archaeology (`why` from the record)

Check recorded history before speculating from current code:

```sh
git log -L <start>,<end>:<file>                  # evolution of one function or constant
git log -S "<symbol_or_value>" -p --reverse      # introducing commit + later edits
git show --stat <sha>                            # full context of introducing commit
```

- **Separate record from inference:** cite commit SHAs, PR notes, or ADR paths
  for recorded facts; label any unrecorded deduction explicitly as `inference`
  and state plainly when history has no explanation.
- **Look past refactors:** follow `git log --follow` or inspect parent commits
  when a formatting or rename commit hides the behavioral introduction.

## Placement and ownership walkthroughs

When asked "where should X live?" or "which module owns Y?":

1. Map current owners (`file:line`): state each package exclusively mutates and
   dependency direction between them.
2. Trace the new capability against those seams to find the existing owner.
3. Recommend one location with concrete trade-offs (what leaks or couples if
   placed elsewhere) and any boundary constraint to preserve.

## Optional diagrams for complex flows

When a multi-component flow (3+ collaborating parts) genuinely benefits from a
visual, keep Mermaid diagrams compact; if a single diagram gets crowded, split it
into incremental steps (adding one component or failure edge per step) instead of
one dense box-and-arrow tangle. Skip diagrams when concise prose or a table is
clearer.
