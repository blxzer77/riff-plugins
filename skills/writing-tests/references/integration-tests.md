# Integration tests

Contents: [When to write one](#when-to-write-one) · [Database and state isolation](#database-and-state-isolation) · [Ports, servers, and lifecycle](#ports-servers-and-lifecycle) · [Test data builders](#test-data-builders) · [External boundaries](#external-boundaries)

## When to write one

Use an integration test whenever the risk is in the wiring: SQL queries and
migrations, transactions, HTTP routing and serialization, middleware, filesystem
writes, or framework dependency injection. Mocking your own repository, ORM, or
internal service layer here only tests your assumptions about the boundary, not
the real behavior.

## Database and state isolation

Shared mutable state is the top cause of brittle, order-dependent integration
suites. Isolate state on **setup**, not by hoping cleanup leaves things tidy.

| Strategy | Best for | Watch out for |
|---|---|---|
| Per-test transaction rollback | Single-connection request handlers and repository queries | Breaks if production code commits its own transaction, uses a separate connection/worker, or runs auto-committing DDL |
| Fresh DB, schema, or file per test | Code with real commits, multiple connections, background jobs, or SQLite files | Apply migrations once (or clone a migrated template) so setup stays fast |
| Per-test temp directory | Filesystem, CLI, config, or cache tests | Always use the runtime's temp-dir helper (`tmp_path`, `t.TempDir()`, `fs.mkdtemp`, Rust `tempfile::TempDir`), never a fixed `/tmp/...` or repo path |

- **Avoid `afterEach` `DELETE FROM ...` on a shared database.** When a test
  crashes, times out, or runs in parallel with another test, leftover rows
  corrupt unrelated tests.
- **Keep test data creation inside each test.** Avoid one shared seed script
  that dozens of tests implicitly depend on; tests should remain independent
  even when run alone or in random order.

## Ports, servers, and lifecycle

- **Never hardcode ports.** Bind local test servers to ephemeral port `0`
  (`127.0.0.1:0`) and read back the OS-assigned port, or invoke the app through
  an in-process HTTP/handler test client when a real socket is unnecessary.
- **Close every handle reliably.** Register cleanup for servers, DB pools,
  open files, and background workers using hooks that run even when an
  assertion fails (e.g., `try/finally`, runner cleanup callbacks, or fixture
  teardown). Leaked sockets or pools cause suites to hang or flake later.
- **Synchronize on real signals, not `sleep`.** For background jobs, queues,
  or async handlers, await the completion promise/channel, run the job inline
  via the worker entrypoint, or poll an observable state with a bounded timeout
  and a clear failure message.

## Test data builders

- Write small builder/factory helpers with valid defaults so each test supplies
  **only the fields relevant to its assertion**:
  - Good: `createOrder({ status: "paid", discountCents: 200 })`
  - Fragile: loading a 200-line shared `fixtures.json` whose magic IDs and
    totals are silently relied on by 15 tests.
- Keep setup local and obvious: a reader should see why the expected result
  follows from the test's inputs without cross-referencing multiple fixture
  files.

## External boundaries

Do not call live third-party services (payment gateways, email providers,
external APIs) in normal test runs.

- **Fake at the outermost boundary.** Inject an in-memory fake client or point
  the client's base URL at a local loopback HTTP stub server (on port `0`) that
  speaks the real wire protocol. Do not mock internal modules between your
  handler and your HTTP client.
- **Assert observable outcomes, not internal calls.** Check persisted database
  state, HTTP response status and body, and—when outbound side effects matter—
  the recorded request payload, headers, or idempotency key captured by the
  boundary fake.
- **Test failure modes too.** Exercise timeouts, `5xx`/error responses,
  malformed payloads, and duplicate deliveries (idempotency) through the
  boundary fake so error handling is actually verified.
- **Keep fakes honest.** A fake that silently drifts from the real API gives
  false confidence; validate fake payloads against the real provider's schema,
  recorded contract, or typed client definitions.
