# Acceptance Contract Patterns

Read when mapping multi-part features, bugfixes, refactors, or collaborative PRs
into scope globs, unchanged-behavior clauses, and executable probes. Verified on
2026-12-30.

## Choosing allowed, forbidden, and retired path globs

Start from the narrowest directory slice owning the feature's entry point, logic,
and tests in `.riff/task-contract.toml`:

- **Feature in one module:** `allowed_globs = ["src/orders/**", "tests/orders/**", ".riff/**"]`
- **Cross-cutting CLI flag:** `allowed_globs = ["src/cli/**", "src/export/**", "tests/**", ".riff/**"]`
- **Behavior-preserving refactor:** `allowed_globs = ["src/parser/**", ".riff/**"]`
  with `allow_test_modifications = false` when existing black-box tests cover the
  public contract.

Always lock high-blast-radius and collaborative freeze zones in `forbidden_globs`:

- CI and release pipelines (`.github/**`, deployment manifests)
- Lockfiles and dependency manifests (`Cargo.lock`, `package-lock.json`, `go.mod`)
  unless dependency changes were explicitly authorized
- Unrelated auth, billing, or migration directories
- **UI/UX or path freeze zones** on external or collaborative PRs (e.g., frozen
  frontend layouts, design-system tokens, or sibling-owned modules)

**Intentional feature/test retirement (`retired_globs`):** When deleting an
obsolete feature and its tests, `forbid_assertion_reduction = true` blocks
test-assertion removal by design. Place `retired_globs` only in tracked,
human-locked `.riff/contract.toml` approved outside agent sessions
(`riff contract lock --approve-retirement`)—never in an agent-written
`.riff/task-contract.toml` overlay, which is strictly monotonic and rejects
self-waivers. Retirement exemptions apply only to actually deleted test files.

## Extracting implied and unchanged-behavior invariants

| Task kind | Explicit ask | Implied & unchanged-behavior criteria to include |
|---|---|---|
| Bugfix | "Fix null-coupon crash in checkout" | Broken input reproduces then passes; **unchanged behavior:** valid coupons, no-coupon checkouts, and totals/taxes for unaffected orders remain identical |
| Authenticated endpoint | "Let users archive their posts" | Unauthenticated callers get 401/403; user B cannot archive user A's post; archived state persists across restart |
| CLI / API flag | "Add `--format csv` to export" | Default format stays unchanged; unknown `--format xml` exits non-zero without partial writes |
| Stateful UI control | "Add a pin toggle to todo items" | Toggle updates DOM, persists across full page reload, emits zero console/page errors; frozen surrounding layout unchanged |
| Internal refactor | "Extract token cache module" | Public signatures, error types, and caller outputs stay identical; untouched test suite passes |

## Mapping criteria to executable probes

Keep inline `[[criteria]].cmd` checks fast (<5s), as delivery-gate hooks enforce
a tight shared hook budget and fail closed if exceeded; put slower test and E2E
suites in receipt-backed `.riff/verify.toml` probes.

- **HTTP & sessions:** drive loopback HTTP (`http` probe with `cookie_jar` /
  `json_pointer_equals`) rather than calling handler internals directly.
- **Durable storage:** follow mutations with `sqlite`/`file` checks and
  `restart_service` when in-memory caches could mask uncommitted writes.
- **Browser UI:** use `browser_flow` / `browser_dom` with reload persistence and
  console/network error checks.

## Resolving ambiguity without blocking unattended runs

1. Separate the user's underlying goal from any prescribed mechanism; check
   existing repo conventions first.
2. Pick the conservative reversible option, log it in `.riff/decisions.tsv`, and
   capture it as an explicit criterion.
3. Escalate before coding only for irreversible forks (persistent schema, external
   wire protocol, destructive data deletion, or contradictory locked contracts).
