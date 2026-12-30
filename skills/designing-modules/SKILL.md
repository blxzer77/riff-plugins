---
name: designing-modules
description: Enforces module boundaries. Use when splitting modules, refactoring cross-module interfaces, breaking cycles, swapping seams, or weighing packages vs services. Not for small edits or tech choice.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Designing modules

A module hides a changing decision behind a minimal public interface. A
directory is not a module; a boundary exists only when callers cannot depend on
internals.

## Core invariants

- **Follow existing declared boundaries first.** Discover existing export walls
  (`__init__`/`index`/`pub`, `internal/`, import-linter / dependency-cruiser /
  ArchUnit / Packwerk configs, data/table ownership) instead of inventing a
  second scheme.
- **Group by what changes together.** Assign one module per hidden decision
  likely to change (pricing rule, storage format, provider)—not one per noun or
  layer. Stop splitting once the next split has no independent reason to change.
- **Keep public interfaces minimal and data-owned.**
  - Design a minimal public surface around the hidden decision rather than
    mirroring accidental legacy structure.
  - Encode stateful rules in data (state machine, discriminated union, table,
    registry) rather than scattered conditionals or synced booleans.
  - **Validate at edges, trust inside:** parse raw inputs once at module
    boundaries—enforcing runtime domain invariants (format, range, protocol,
    state legality, not just non-empty checks or erased compile-time types)—and
    keep core logic in pure functions under thin shells.
  - **Sole data ownership:** return values or read-only views (never live
    references to mutable internals) and enforce invariants in the owning
    module, never duplicated in callers.
- **Refactor cleanly without leftover shims.**
  - Subtract dead code, single-caller pass-through wrappers, and redundant
    internal validators before adding new seams.
  - Keep intermediate changes green and use deterministic transforms for
    multi-file mechanical sweeps.
  - Audit **non-symbol consumers** (wire codecs, config/rule field paths,
    templates, string-dispatched handlers) and run an **unmocked end-to-end
    check** alongside unit tests.
  - Migrate all in-repo callers and delete old interfaces/shims in the same
    change; keep a compatibility window only for external callers
    (`references/migration.md`).
- **Enforce boundaries mechanically.** Run or add the smallest check catching
  forbidden imports, cycles (including deferred/dynamic), protected internals,
  and table ownership (`references/boundary-checks.md`). Start with a modular
  monolith; extract a service only for proven independent scaling, release,
  failure, team, or isolation needs (`references/scale.md`), and record major
  boundary/service decisions via `writing-adrs` when the repo uses ADRs.

## Gotchas

- Never reach into another module's internals or SQL tables; export a public
  function on the owning module instead.
- Avoid shared `utils`/`common`/`core` grab-bags; place helpers in the concept's
  owning module (or duplicate a few lines).
- Break import cycles by moving the shared concept or inverting via an
  interface—never by deferring an import inside a function or loading by string.
- If typical changes still cross multiple modules, or a reader cannot trace
  "where X comes from / what mutates X" in <30s, the split or forwarding layers
  are wrong—collapse pass-through wrappers and shrink mutable state scope
  (return values > locals > fields > module state > globals).
- **Concurrent writers & crash recovery:** prefer separate per-actor files/keys
  merged on read over shared-file locks. Make state-changing commands and
  migrations **idempotent**: derive next steps from observed state, clean up
  stale crash leftovers, and write via temp file + atomic rename.

## References

Read only when the matching condition applies; skip unrelated references.

- `references/boundary-checks.md` — adding/running mechanical import, cycle, or
  data-access checks.
- `references/design-red-flags.md` — judging a proposed split or diagnosing
  hard-to-change modules.
- `references/migration.md` — multi-change extractions or compatibility windows.
- `references/scale.md` — weighing monolith vs package vs service extraction.
- `references/sources.md` — published sources this skill follows.
- `assets/agents-snippet.md` — always-on boundary snippet for project agent docs.
