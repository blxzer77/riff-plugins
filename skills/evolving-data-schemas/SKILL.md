---
name: evolving-data-schemas
description: "Evolves database schemas, serialized files, and persistent state safely with expand-migrate-contract steps and legacy-data checks. Use when adding, renaming, splitting, or dropping columns, tables, keys, or on-disk formats, or backfilling existing rows. Not for greenfield schemas with no data."
license: Apache-2.0
metadata:
  verified-on: "2026-12-13"
---

# Evolving data schemas

A migration that passes against an empty test database regularly breaks production:
existing rows carry `NULL`s, unexpected formats, or duplicate keys; old readers and
cached workers still expect the previous column or JSON key; and re-running a failed
migration halfway through corrupts state if it is not idempotent. Evolve persistent
schemas in safe phases and verify every phase against populated legacy data.

## Workflow

- [ ] **Inventory every reader, writer, and existing shape.** Before touching DDL or
      serializers, locate all queries, ORM models, raw SQL strings, background jobs,
      views, indexes, and on-disk snapshots that read or write the affected table,
      bucket, or file format. Check whether old and new code versions can run at the
      same time during deployment or whether local users upgrade across multiple
      versions in one jump.
- [ ] **Choose a safe phase plan (Expand → Migrate → Contract).** Never rename,
      retype, or drop a live column or serialized key in one destructive step when
      legacy data or concurrent readers exist. Read
      `references/expand-migrate-contract.md` for phase plans across SQL tables,
      embedded key-value stores, and versioned JSON/TOML state files:
  - **Expand:** add the new nullable column, table, or optional field with a safe
    default; keep existing columns and keys intact.
  - **Dual-write / fallback-read:** write both new and legacy fields (or write the
    new shape while reading new-first, legacy-fallback) so pre-migration and
    post-migration records both work.
  - **Migrate (backfill):** transform existing records in bounded, idempotent
    batches without holding long table locks or truncating unparseable rows.
  - **Contract:** enforce `NOT NULL` / foreign keys or drop the old column only after
    confirming zero unmigrated rows and zero remaining readers—or defer contraction
    to a separate follow-up release when rolling deploys are used.
- [ ] **Make the migration idempotent and atomic.** Guard DDL and backfills so
      running the migration twice on the same database is a clean no-op, and wrap
      per-step or per-batch updates in transactions (noting engines where DDL
      auto-commits, such as MySQL) so a mid-run failure leaves recoverable state.
- [ ] **Verify on populated legacy data, not an empty store.** Build a throwaway
      snapshot containing representative pre-change data:
  1. Legacy rows with edge values (`NULL`, empty strings, Unicode, boundary numbers,
     orphaned references, and older schema versions).
  2. Run the migration once and inspect the resulting rows and schema directly.
  3. Run the migration a second time to prove idempotency.
  4. Exercise the application's real read and write entry points against both
     migrated legacy records and newly created records, including across a process
     restart. If `.riff/verify.toml` is used, pair `sqlite` or `file` probes with
     `restart_service` so durability is proved automatically.

## Report

```text
Schema / format change: <tables, buckets, or file versions affected>
Phase applied: <expand + backfill / dual-read / contract, and why>
Compatibility: <how legacy rows or older file versions are handled; rollback safety>
Verified on legacy snapshot: <seed edge cases -> migration run 1 -> idempotent run 2 -> read/write check>
Deferred / operational notes: <follow-up contract migration, index build strategy, or lock bounds>
```

## Gotchas

- `ALTER TABLE ... ADD COLUMN ... NOT NULL` without a constant default fails
  immediately on non-empty tables in SQLite and PostgreSQL, and table-rewriting
  defaults lock large tables in older engines. Add nullable first, backfill, then
  validate constraints.
- Assuming `serde` / JSON structs can rename a field in place silently drops user
  state on upgrade. Keep `alias` (or an explicit version migration) on persisted
  config, session, and receipt files, and test loading a verbatim v(N-1) fixture.
- SQLite `ALTER TABLE` and key-value stores (BoltDB/LMDB/RocksDB) do not enforce
  foreign keys or bucket cleanup by default (`PRAGMA foreign_keys` is per-connection
  in SQLite). Verify cascade and orphan behavior on a fresh connection.
- A backfill that loads an entire table into application memory works on 10 test
  rows and OOMs in production. Stream or batch by primary-key cursor.

## References

- `references/expand-migrate-contract.md` — read when planning column renames, type
  splits, constraint additions, embedded key-value bucket upgrades, or versioned
  state-file migrations.
