---
name: designing-modules
description: Enforces module boundaries. Use when splitting modules, refactoring cross-module interfaces, breaking cycles, swapping seams, or weighing packages vs services. Not for small edits or tech choice.
license: Apache-2.0
metadata:
  verified-on: "2026-12-21"
---

# Designing modules

A module hides a design decision that is likely to change behind an interface that
reveals as little as possible. That is what lets one part change without the rest
changing with it. A directory is not a module; a boundary exists only where callers
are kept from depending on what is behind it.

## Workflow

- [ ] **Read the existing structure first.** Find how the project already declares
      boundaries: package public APIs (`__init__` exports, `index` files, `pub`,
      exported names), `internal` or private directories, boundary-check
      configuration (import-linter, dependency-cruiser, ArchUnit, Packwerk, module
      visibility rules), per-directory ownership, and which module owns which data.
      Follow those conventions; do not introduce a second scheme.
- [ ] **Name what should change independently.** For a split or extraction, list
      the decisions likely to change (a pricing rule, a storage format, a provider)
      and the code that changes together today. Group by what changes together; one
      module per hidden decision, not one per noun or layer.
- [ ] **Define the public interface before moving code.** Sketch at least two
      structurally different interfaces before choosing (one call that takes the
      whole request vs. several small steps, for example); the first sketch
      usually mirrors today's code. Encode stateful domain rules in a data
      structure (state machine, discriminated union, table, or registry) rather
      than scattered conditionals or synced booleans, and apply **boundary
      discipline**: parse and validate raw inputs once at system edges —
      enforcing domain invariants (format, range, protocol, and state legality,
      not merely non-empty strings or compile-time types that vanish at runtime)
      — trust domain types inside, and keep business logic in pure functions
      called by thin shells. Decide what callers may use, keep everything else
      private, and
      give each module sole ownership of its data. Other modules reach that data
      only through the owner's interface — return values or read-only views rather
      than live references to mutable internals, and keep invariants inside the
      owning module instead of duplicating them in callers.
- [ ] **Move incrementally.** **Subtract before you add**: delete dead code,
      one-caller pass-through wrappers, and redundant internal validators before
      introducing the new shape. Sequence edits into small verifiable units where
      each step keeps the build and tests green; for non-trivial mechanical sweeps
      across many files, do the first unit by hand, then write a small rerunnable
      script or codemod and prove it by rerunning on that unit. Introduce the new
      interface, switch callers to it, then move the implementation and delete the
      old path. Check non-symbol consumers too (wire codecs, declarative
      config/rule field paths, template placeholders, string-dispatched handlers)
      and run an unmocked end-to-end check alongside unit tests. When every caller
      is in this repository, switch them all and
      delete the old interface in the same change, with no shim and no second
      path; keep a compatibility window only for callers you cannot change. Read
      `references/migration.md` for a replacement or an extraction that cannot be
      done in one change.
- [ ] **Check the boundary mechanically.** Run the project's boundary checks, or add
      the smallest one that would catch the likely regression (forbidden imports,
      no cycles, protected internals, data ownership). When adding, splitting, or
      renaming a module, update existing boundary configuration in the same change
      so the new module's internals are protected too. Read
      `references/boundary-checks.md`.
- [ ] **Stop when the next split has no reason.** A boundary without an
      independently changing decision, owner, or data only adds indirection.

## Choosing the scale

| Situation | Default | Move up when |
|---|---|---|
| Small codebase, one team, one deploy | One deployable with clear internal modules | Unrelated changes keep colliding in the same files |
| Growing codebase, shared deploy | Modular monolith: modules with public interfaces, owned data, and enforced boundaries | A module needs independent scaling, release cadence, failure isolation, or ownership by another team |
| A proven independent need | Extract only that capability as a service | — |

Start with a monolith even when you expect it to grow; service boundaries are hard
to get right early and much harder to move once drawn. Services do not fix a tangled
codebase: if modules breach each other in one process, they will breach each other
over the network, at higher cost. Read `references/scale.md` before proposing a new
service or package. When extracting a service or changing a major module or
data-ownership boundary in a repository that keeps ADRs, invoke `writing-adrs`
to record the decision in the same change.

## Gotchas

- Reaching into another module's internals or tables because it is the quickest way
  to the data is the most common way boundaries erode. Add or use a public function
  on the owning module instead, even if it is one line.
- A shared `utils` or `common` package that several modules import becomes a module
  everyone depends on and no one owns. Put a helper in the module that owns its
  concept and export it, or duplicate a few lines.
- An import cycle means neither module can be understood or changed alone. Break it
  by moving the shared concept into one side or by inverting the dependency through
  an interface, not by deferring the import inside a function or loading it
  dynamically by string name.
- Returning a live reference to mutable internal state (a raw store map, mutable
  record, or pointer into internal storage) lets callers bypass the interface and
  mutate owned data directly.
- Decoupling alone can harden a bad split: if a typical change still edits several
  modules, the boundary is in the wrong place. Measure by whether code that changes
  together lives together.
- Code that moved but is still reached through its old internal path or a leftover
  re-export shim has not been extracted. Update internal callers to the new public
  interface and remove the old access.
- **Reader-load test:** if a new reader cannot answer "where does X come from?" and
  "what can change X?" in under 30 seconds, collapse forwarding layers and shrink
  mutable state scope (return values > locals > fields > module state > globals).
- **Concurrent writers and crash recovery:** before adding a lock around shared
  state, ask whether actors can write separate files, keys, or branches merged on
  read (two writers updating different keys in one shared file is still shared
  mutation). Design state-changing commands and migrations to be **idempotent**:
  derive the next step from current observed state, detect stale leftovers after
  partial crashes, and write via temp file + atomic rename.

## References

- `references/boundary-checks.md` — read when adding or running a mechanical check on imports, cycles, or data access.
- `references/design-red-flags.md` — read when judging a proposed split or interface, or when a module is hard to change and you cannot say why.
- `references/migration.md` — read when replacing an implementation or extracting a module across several changes.
- `references/scale.md` — read before proposing a new package or service.
- `references/sources.md` — the published sources this skill follows.
- `assets/agents-snippet.md` — copy into the project's agent instruction file so everyday feature work respects module boundaries.
