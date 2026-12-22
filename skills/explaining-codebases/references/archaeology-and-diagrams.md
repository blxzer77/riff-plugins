# Git archaeology, staged diagrams, and ownership walkthroughs

Read this reference when answering "why was it built this way?" from git/PR history,
diagramming a system with 3+ moving parts, or explaining subsystem placement and
ownership. Skip it for a simple single-function walkthrough. Verified on 2026-12-21.

## Git archaeology (`why` from the record)

Answer motivation, threshold, and regression questions from recorded history first:

```sh
git log -L <start>,<end>:<file>                  # evolution of one function or constant
git log -S "<symbol_or_value>" -p --reverse      # introducing commit + later changes
git show --stat <sha>                            # full context of the introducing commit
```

- **Separate record from inference:** quote or paraphrase the commit message, PR
  note, or ADR with its SHA/path; label any unrecorded deduction explicitly as
  `inference`; state plainly when the history has no explanation.
- **Follow the trail past the first hit:** a formatting or refactor commit often
  hides the real introducing commit — follow `git log --follow` or inspect parent
  commits until you reach the actual behavioral introduction.

## Staged Mermaid build-up (3+ moving parts)

For systems with three or more components, avoid a single crowded diagram at the
end. Draw 2–4 compact Mermaid diagrams where each step redraws the previous step
and adds **one** new part or edge:

Step 1 — request ingress to queue:

```mermaid
flowchart LR
  API["api.py: submit_order"] --> Queue["queue.py: enqueue"]
```

Step 2 — add the background worker pulling from the queue:

```mermaid
flowchart LR
  API["api.py: submit_order"] --> Queue["queue.py: enqueue"]
  Queue --> Worker["worker.py: process_next"]
```

Step 3 — add the idempotent ledger write and duplicate return path:

```mermaid
flowchart LR
  API["api.py: submit_order"] --> Queue["queue.py: enqueue"]
  Queue --> Worker["worker.py: process_next"]
  Worker --> Ledger["ledger.py: record_once"]
  Ledger -. "duplicate key -> skip" .-> Worker
```

## Placement and ownership walkthroughs

When asked "where should X live?" or "which module owns Y?":

1. **Map current owners (`file:line`).** Name each existing package, the state it
   exclusively mutates, and the direction of dependencies between them.
2. **Trace the incoming capability against those seams.** Identify which module
   already owns the data or lifecycle decision X depends on.
3. **Give one recommendation with trade-offs.** State the recommended location,
   why the alternative locations leak state or create cycles, and any boundary
   constraint the implementer must preserve.
