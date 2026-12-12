# Acceptance Contract Patterns

## Contents

- [Choosing allowed and forbidden path globs](#choosing-allowed-and-forbidden-path-globs)
- [Extracting implied invariants by task kind](#extracting-implied-invariants-by-task-kind)
- [Mapping criteria to executable probes](#mapping-criteria-to-executable-probes)
- [Resolving ambiguity without blocking unattended runs](#resolving-ambiguity-without-blocking-unattended-runs)

## Choosing allowed and forbidden path globs

Start from the narrowest directory slice that contains the feature's entry point,
domain logic, and tests:

- **Feature in one module:** `allowed_globs = ["src/orders/**", "tests/orders/**", ".riff/**"]`
- **Cross-cutting CLI flag:** `allowed_globs = ["src/cli/**", "src/export/**", "tests/**", ".riff/**"]`
- **Behavior-preserving refactor:** `allowed_globs = ["src/parser/**", ".riff/**"]` and set
  `allow_test_modifications = false` when existing black-box tests already cover the
  public contract, proving the refactor passes the untouched test suite.

Always place high-blast-radius paths outside the task into `forbidden_globs`:

- CI and release pipelines (`.github/**`, `Makefile`, deployment manifests)
- Lockfiles and dependency manifests (`Cargo.lock`, `package-lock.json`, `go.mod`) unless
  adding a dependency was explicitly authorized
- Authentication, billing, or migration directories unrelated to the request

## Extracting implied invariants by task kind

Every user request implies negative and durability invariants beyond the happy path:

| Task kind | Explicit ask | Implied criteria to include |
|---|---|---|
| Authenticated endpoint | "Let users archive their posts" | Unauthenticated requests return 401/403; user B cannot archive user A's post; archived state persists in the database after restart |
| CLI / API flag or filter | "Add `--format csv` to export" | Default format without `--format` stays unchanged; unknown `--format xml` exits non-zero with an error message and writes no partial output file |
| Stateful UI control | "Add a pin toggle to todo items" | Clicking toggle updates DOM state, persists across a full page reload, and emits zero console or uncaught page errors |
| Performance or internal refactor | "Extract token cache into its own module" | Existing public signatures, error types, and caller behavior remain identical; existing tests pass without modification |

## Mapping criteria to executable probes

A criterion is only enforceable when paired with a deterministic check:

- **HTTP & session workflows:** drive real loopback HTTP requests (`http` probe with
  `cookie_jar` and `json_pointer_equals`) rather than calling handler functions directly
  with mocked request objects, so routing, middleware, CSRF/auth, and serialization
  are exercised together.
- **Durable storage:** follow mutating API/CLI probes with a direct `sqlite` query or
  `file` inspection probe, and use `restart_service` before a read-back probe whenever
  in-memory caching could mask an uncomitted transaction.
- **Browser UI:** pair `browser_dom` interaction (`eval_js`) with `reload_after_eval = true`
  and `forbid_console_errors = true` so client-side state restoration is proved.

## Resolving ambiguity without blocking unattended runs

When a prompt leaves a minor detail unspecified (for example exact HTTP status `400` vs
`422` on malformed input, or sort order on ties):

1. Check existing endpoints or commands in the same repository and match their convention.
2. Record the chosen convention as an explicit criterion and list it under `Assumptions`
   in the final report.
3. Ask the user before coding only when the choice is costly to reverse (schema layout,
   public wire protocol with external consumers, or destructive data deletion).
