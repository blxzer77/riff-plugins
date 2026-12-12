# Expand-Migrate-Contract Playbook

## Contents

- [Relational SQL patterns (SQLite, PostgreSQL, MySQL)](#relational-sql-patterns-sqlite-postgresql-mysql)
- [Embedded key-value stores (BoltDB, LMDB, RocksDB)](#embedded-key-value-stores-boltdb-lmdb-rocksdb)
- [Versioned on-disk files (JSON, TOML, YAML, binary envelopes)](#versioned-on-disk-files-json-toml-yaml-binary-envelopes)
- [Legacy-snapshot verification checklist](#legacy-snapshot-verification-checklist)

## Relational SQL patterns (SQLite, PostgreSQL, MySQL)

### Renaming or splitting a column (`full_name` → `given_name`, `family_name`)

1. **Expand:** add `given_name TEXT` and `family_name TEXT` (nullable) while keeping
   `full_name`.
2. **Dual-write & fallback-read:** update application writes to populate both the new
   columns and `full_name`; update reads to prefer `given_name`/`family_name` when
   non-null and fall back to splitting `full_name`.
3. **Migrate:** backfill rows where `given_name IS NULL` in primary-key batches
   (`WHERE id > :last_id AND given_name IS NULL ORDER BY id LIMIT 500`), handling
   single-word names, whitespace-only strings, and `NULL`s without failing the batch.
4. **Contract:** only after every reader uses the new columns and `SELECT COUNT(*)
   WHERE given_name IS NULL` returns `0`, drop `full_name` (in SQLite >= 3.35 `ALTER
   TABLE DROP COLUMN`, or table rebuild inside an explicit transaction when column
   constraints reference it).

### Adding a `NOT NULL` or `UNIQUE` constraint

- Pre-scan for violations first (`SELECT key, COUNT(*) FROM t GROUP BY key HAVING
  COUNT(*) > 1`) and define deterministic deduplication or quarantine rules instead
  of letting `CREATE UNIQUE INDEX` abort halfway.
- In PostgreSQL on live tables, prefer `CREATE INDEX CONCURRENTLY` (outside an
  explicit transaction block) and `ADD CONSTRAINT ... NOT VALID` followed by
  `VALIDATE CONSTRAINT` so writes are not blocked during full-table scans.

### SQLite-specific traps

- `PRAGMA user_version` or an explicit `schema_migrations` table should guard every
  step so opening an already-migrated database is a fast no-op.
- When rebuilding a table (`CREATE TABLE new_t ...; INSERT INTO new_t ...; DROP TABLE
  t; ALTER TABLE new_t RENAME TO t;`), turn `PRAGMA foreign_keys = OFF` *before* the
  transaction, run `PRAGMA foreign_key_check` before committing, and re-create every
  index and trigger that belonged to `t`.

## Embedded key-value stores (BoltDB, LMDB, RocksDB)

- Prefix or version value payloads (or introduce a new bucket `v2_items`) rather than
  mutating binary struct layouts in place.
- During upgrade startup, either migrate inside a single read-write transaction (for
  bounded local stores) or read `v2_items` first and fall back to `v1_items` with
  write-through promotion.
- Always `Sync()` / commit and close-reopen the database file in tests to confirm no
  in-memory slice aliasing hid an unpersisted bucket write.

## Versioned on-disk files (JSON, TOML, YAML, binary envelopes)

- Carry an explicit integer `version` field at the top level.
- Keep field aliases or a step-by-step `v1 -> v2 -> v3` upcaster chain when loading;
  never deserialize unknown future versions silently (`version > SUPPORTED` must
  return a clear upgrade error instead of truncating unknown fields on save).
- Write updates atomically via a sibling temporary file in the same directory (`fsync`
  + `rename`) so a crash mid-migration never leaves a half-written state file.

## Legacy-snapshot verification checklist

Before reporting a schema or format migration complete:

1. Construct a fixture produced by the *old* schema/format containing at least:
   - a normal record,
   - a record with optional/nullable fields unset,
   - an edge-case value (empty string, special characters, or duplicate candidate).
2. Run the upgrade against a throwaway copy of that fixture.
3. Assert row/key counts and field values before and after.
4. Run the upgrade a second time on the migrated copy and assert zero errors and
   identical contents.
5. Restart the service (or reopen the store handle) and exercise both a read of a
   migrated legacy record and a write of a brand-new record.
