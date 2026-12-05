# Boundary checks

Verified on 2026-12-05. Tools and contract types from the sources in `sources.md`.

A boundary that is not checked erodes: it is too easy for the next change to import
whatever is closest. Prefer a static check over runtime call tracing; it is fast
enough to run on every change and reports the exact offending import.

## What to check

| Rule | Catches |
|---|---|
| Protected internals: only the owning module may import `<module>.internal` (or private `_` submodules) | Reaching past a module's public interface |
| No cycles among sibling modules (including single-file modules and deferred imports) | Modules that cannot be understood or changed alone |
| Independence: listed modules may not import each other, directly or indirectly | Features coupled through each other |
| Forbidden: lower layers or shared code may not import a feature module | Dependencies pointing the wrong way |
| Data ownership: a module queries only the tables or collections it owns | Shared-database coupling |

## Tools by ecosystem

- Python: import-linter contracts (`protected`, `private_modules`, `independence`,
  `acyclic_siblings`, `forbidden`, `layers`). Give each protected module its own
  `protected` contract (or use `private_modules` for leading-underscore submodules);
  listing several modules in one `protected` contract with a combined allow-list lets
  those siblings import each other's internals.
- JavaScript and TypeScript: dependency-cruiser rules such as forbidding imports
  between feature folders and detecting circular dependencies.
- Java and JVM: ArchUnit tests for layers, cycles, and package access.
- Ruby: Packwerk static constant-reference dependency checks (with
  `packwerk-extensions` for public API boundaries).
- Go: place non-public packages under an `internal/` directory; the `go` command
  enforces that only packages rooted at the parent of `internal/` may import them.
- Rust: items are private by default; expose only the module's surface with `pub`,
  and scope internal helpers with `pub(crate)`, `pub(super)`, or `pub(in path)`.
- Other languages with access control: make internals non-exported or
  package-private so the compiler enforces the boundary.

When the project has no tool and adding one is not appropriate, a short test that
parses imports and asserts the rule is enough, and is better than none. Make sure
the test inspects function-local (deferred) imports, relative imports, single-file
sibling modules, and string-literal dynamic imports (such as `import_module` or
`__import__`), checks table ownership if modules share a database, and proves it
fails on a synthetic violation.

## Making checks useful

Run the check in normal CI. Report the offending file, the import or table, and the
rule it breaks. Update boundary configuration whenever you add, split, or rename a
module so new internals are not left unprotected. Record intentional exceptions in
the configuration with a reason rather than weakening the rule.
