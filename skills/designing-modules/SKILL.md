---
name: designing-modules
description: Enforces module boundaries. Use when splitting modules, refactoring cross-module interfaces, breaking cycles, swapping seams, or weighing packages vs services. Not for small edits or tech choice.
license: Apache-2.0
metadata:
  verified-on: "2026-12-22"
---

# Designing modules

A module hides a changing decision behind a minimal public interface. A directory
is not a module; a boundary exists only when callers cannot depend on internals.

## Workflow

- [ ] **Read existing structure first.** Discover declared boundaries (`__init__`/
      `index`/`pub` exports, `internal/` dirs, import-linter / dependency-cruiser /
      ArchUnit / Packwerk configs, data/table ownership) and follow them instead
      of inventing a second scheme.
- [ ] **Group by what changes together.** List decisions likely to change (pricing
      rule, storage format, provider); give one module per hidden decision, not
      one per noun or layer.
- [ ] **Design the public interface before moving code.**
      - Sketch >=2 structurally different interfaces (the first usually mirrors
        current code).
      - Encode stateful rules in data (state machine, discriminated union, table,
        registry) instead of scattered conditionals or synced booleans.
      - **Boundary discipline:** parse and validate raw inputs once at edges—
        enforcing runtime domain invariants (format, range, protocol, state
        legality, not just non-empty strings or compile-time types erased at
        runtime)—trust domain types inside, and keep business logic in pure
        functions under thin shells.
      - Give each module sole ownership of its data: return values or read-only
        views (never live references to mutable internals) and keep invariants in
        the owner, not duplicated in callers.
- [ ] **Move incrementally.**
      - **Subtract before adding:** delete dead code, single-caller pass-through
        wrappers, and redundant internal validators first.
      - Sequence small green steps; for multi-file mechanical sweeps, do the
        first unit by hand, then run a rerunnable script/codemod proved on it.
      - Check **non-symbol consumers** (wire codecs, declarative config/rule
        field paths, template placeholders, string-dispatched handlers) and run
        an **unmocked end-to-end check** alongside unit tests.
      - Switch all in-repo callers and delete the old interface/shims in the same
        change; keep a compatibility window only for external callers (read
        `references/migration.md` for multi-change migrations).
- [ ] **Check the boundary mechanically.** Run or add the smallest check catching
      forbidden imports, cycles (including deferred/dynamic), protected
      internals, and data/table ownership; update boundary configs in the same
      change (read `references/boundary-checks.md`).
- [ ] **Stop when the next split has no independent reason.** Start with a
      modular monolith; extract a service only for proven independent scaling,
      release, failure, team, or isolation needs (`references/scale.md`), and
      invoke `writing-adrs` for major boundary/service changes in repos with ADRs.

## Gotchas

- Never reach into another module's internals or SQL tables; export a public
  function on the owning module instead.
- Avoid shared `utils`/`common`/`core` grab-bags; place helpers in the concept's
  owning module (or duplicate a few lines).
- Break import cycles by moving the shared concept or inverting via an interface—
  never by deferring an import inside a function or loading dynamically by string.
- Returning live references to mutable internals lets callers bypass invariants.
- If typical changes still touch multiple modules, the split is in the wrong place.
- Leftover re-export shims or old internal imports mean extraction is incomplete.
- **Reader-load test (<30s):** if a reader cannot quickly see "where X comes from"
  and "what mutates X", collapse forwarding layers and shrink mutable state scope
  (return values > locals > fields > module state > globals).
- **Concurrent writers & crash recovery:** prefer separate per-actor files/keys
  merged on read over shared-file locks (two writers editing different keys in
  one shared file is still shared mutation). Make state-changing commands and
  migrations **idempotent**: derive next steps from observed state, detect stale
  leftovers after partial crashes, and write via temp file + atomic rename.

## References

Read only when the matching condition applies; skip unrelated references.

- `references/boundary-checks.md` — adding/running mechanical import, cycle, or data-access checks.
- `references/design-red-flags.md` — judging a proposed split or diagnosing hard-to-change modules.
- `references/migration.md` — multi-change extractions or compatibility windows.
- `references/scale.md` — weighing monolith vs package vs service extraction.
- `references/sources.md` — published sources this skill follows.
- `assets/agents-snippet.md` — always-on boundary snippet for project agent docs.
