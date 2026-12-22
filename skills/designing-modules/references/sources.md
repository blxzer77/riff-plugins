# Sources

Anthropic and the Claude Code team have not published guidance on where to draw
module boundaries; their material on large codebases covers loading context per
directory, not code structure. This skill therefore follows the primary sources
below. Pages were fetched on 2026-11-01 unless a newer date is noted below.

| Source | What this skill takes from it |
|---|---|
| D. L. Parnas, "On the Criteria To Be Used in Decomposing Systems into Modules", CACM 15(12), 1972 | Decompose by design decisions likely to change; each module hides one; interfaces reveal as little as possible |
| Martin Fowler, MonolithFirst (2015) | Start with a monolith built with modularity at the API and data boundaries; boundaries are hard to get right early; evidence is tentative |
| Martin Fowler, MicroservicePremium (2015) | Services only when the system is too complex as a monolith; in practice monolith boundaries are easily breached |
| James Lewis and Martin Fowler, Microservices (2014) | Remote calls are expensive and need coarser interfaces; moving code across service boundaries is hard |
| Martin Fowler, BoundedContext (2014) | One model per context; boundaries follow how people and teams use the language |
| Martin Fowler, StranglerFigApplication (2024) and BranchByAbstraction (2014) | Gradual replacement with the system working at every step; delete the old path |
| Shopify Engineering, "Deconstructing the Monolith" and "Under Deconstruction" | Components with a public API and exclusive data ownership; violations as access outside the public API; change locality; decoupling alone can harden a bad split; static checks over runtime tracing |
| Simon Brown, "Modular monolith" | Poorly built monoliths will not become good services; use language access control to enforce boundaries |
| import-linter docs (`protected`, `private_modules`, `independence`, `acyclic_siblings`, `forbidden`, `layers`; fetched 2026-12-05), dependency-cruiser `96a1dd3`, ArchUnit `0aa50c0`, Shopify Packwerk README (fetched 2026-12-05) | Contract types for protected internals, private leading-underscore modules, independence, acyclic siblings, forbidden and layered imports; static constant checks and `packwerk-extensions` public API checks |
| Go 1.4 release notes, "Internal packages" (fetched 2026-12-05) | `go` command enforces `internal/` package visibility to code rooted at the parent of `internal/` |
| The Rust Reference, "Visibility and privacy" (fetched 2026-12-05) | Items private by default; scoped visibility via `pub`, `pub(crate)`, `pub(super)`, and `pub(in path)` |
| John Ousterhout, CS 190 lecture notes "Modular Design" (Stanford, Winter 2018; fetched 2026-11-16) | Deep and shallow classes; information leakage; temporal decomposition as a common cause of leakage; pass-through methods |
| pstack `skills/architect/references/design-red-flags.md` and `principle-migrate-callers-then-delete-legacy-apis` (`cursor/plugins` `bf0c7cd`, MIT; read 2026-11-16) | Shapes that mislead a contributor who sees one file: split ownership, two ways to do one task, importable internals, hand-synced lists; move internal callers and delete the old interface in one change |
| pstack `principle-{model-the-domain,boundary-discipline,make-operations-idempotent,separate-before-serializing-shared-state,minimize-reader-load,subtract-before-you-add,sequence-verifiable-units,build-the-lever}` (`cursor/plugins` `aa9d1df`, MIT; read 2026-12-21) | Domain data structures over scattered conditionals; validate once at boundaries with pure inner logic; idempotent convergence from observed state with atomic rename; eliminate sharing before locking; 30-second reader-load test; subtract before adding; verifiable units and rerunnable sweep scripts |

URLs:

- https://www.cs.colostate.edu/~france/CS314/Readings/Parnas-decomposition.pdf
- https://martinfowler.com/bliki/MonolithFirst.html
- https://martinfowler.com/bliki/MicroservicePremium.html
- https://martinfowler.com/articles/microservices.html
- https://martinfowler.com/bliki/BoundedContext.html
- https://martinfowler.com/bliki/StranglerFigApplication.html
- https://martinfowler.com/bliki/BranchByAbstraction.html
- https://shopify.engineering/deconstructing-monolith-designing-software-maximizes-developer-productivity
- https://shopify.engineering/shopify-monolith
- https://simonbrown.je/modular-monolith/
- https://github.com/import-linter/import-linter
- https://import-linter.readthedocs.io/en/stable/
- https://import-linter.readthedocs.io/en/stable/contract_types/protected/
- https://import-linter.readthedocs.io/en/stable/contract_types/private_modules/
- https://github.com/sverweij/dependency-cruiser
- https://github.com/TNG/ArchUnit
- https://github.com/Shopify/packwerk
- https://go.dev/doc/go1.4
- https://doc.rust-lang.org/reference/visibility-and-privacy.html
- https://web.stanford.edu/~ouster/cgi-bin/cs190-winter18/lecture.php?topic=modularDesign
- https://github.com/cursor/plugins/tree/main/pstack
