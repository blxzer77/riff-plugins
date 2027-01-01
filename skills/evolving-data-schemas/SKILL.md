---
name: evolving-data-schemas
description: Evolves live schemas and persisted files safely. Use when adding, renaming, splitting, dropping, or backfilling columns, tables, keys, or formats. Not for greenfield schemas.
license: Apache-2.0
metadata:
  verified-on: "2027-01-01"
---

# Evolving data schemas

A migration that passes on an empty database breaks production: existing rows
hold `NULL`s, edge values, or duplicates; old readers still expect prior columns
or keys; and re-running a partial migration corrupts state unless it is
idempotent. Keep schema evolution additive while legacy readers exist and prove
every change against populated legacy data.

## Core invariants

- **Audit live readers, writers, and migration numbering first.** Locate all
  queries, serializers, background jobs, views, indexes, and on-disk snapshots
  touching the schema. Before creating a numbered migration file in a parallel
  or multi-worktree repo, check the target base branch and active worktrees for
  sequence-number collisions and re-check after rebase.
- **Keep live changes additive and rollback-safe.** Never rename, retype, or
  drop a live column, table, or serialized key in one destructive step while
  legacy data or concurrent readers exist; read
  `references/expand-migrate-contract.md` for engine-specific phase plans
  (SQL, embedded KV, versioned files). Confirm rollback safety explicitly:
  either previous code still runs cleanly against the expanded schema, or the
  down-migration/restore path is verified on populated data. Run
  `riff verify review` (when `.riff/` exists) so destructive SQL hazards
  (`DROP TABLE`, `TRUNCATE`, unbounded `DELETE`) are mechanically flagged.
- **Enforce idempotency and atomicity.** Guard DDL and backfills so running the
  migration twice is a clean no-op; batch large backfills by primary-key cursor
  (never load whole tables into memory) and use transactions or temp-file +
  atomic rename for on-disk files.
- **Prove every migration on populated legacy data (2× run + restart).** Build a
  throwaway pre-change snapshot containing edge values (`NULL`, empty strings,
  Unicode, duplicates, older schema versions), run the migration **twice** to
  prove idempotency, and exercise real read/write paths on both migrated and
  new records across a process restart (pair `sqlite`/`file` probes with
  `restart_service` in `.riff/verify.toml` when present). Keep throwaway
  migration verification concise and proportional to the module (2× idempotent
  run, representative edge rows, restart check—no custom mutation frameworks or
  oversized test scaffolding on small localized modules).

## Stateful Migration Dry-Run & Rollback Drill

Before cutting over any live stateful migration, run this forward-and-backward
drill against an isolated copy of prod-shaped or anonymized snapshot data (never
empty tables or live production storage):

1. **Snapshot & baseline capture:** Clone a prod-shaped/anonymized snapshot
   (including SQLite `-wal`/`-shm` sidecars or KV/file artifacts) into throwaway
   scratch space and record baseline row/key counts, checksums/aggregates, and
   edge rows (`NULL`, empty strings, Unicode, duplicates, legacy versions).
2. **Forward expand + migrate (2× idempotency):** Execute the expand and
   backfill migration on the snapshot copy, verify intact counts and populated
   fields, then re-run the exact migration a **second time** to confirm a clean
   no-op with zero duplication or corruption.
3. **Backward compatibility (old code on expanded schema):** Run the previous
   (pre-change) binary or reader against the migrated copy and exercise live
   read/write paths to prove rolling-deploy readers stay healthy while the
   expand phase is active.
4. **Forward behavior + restart persistence:** Boot the new binary against the
   migrated copy, read migrated legacy records, write brand-new records, restart
   the process, and confirm both legacy and new state survive intact.
5. **Rollback drill & zero irreversible data loss:** Execute the real rollback
   path (reverting to the previous binary on the expanded schema, or running the
   down-migration / snapshot restore procedure), re-check counts, checksums, and
   newly written data, and confirm **zero irreversible data loss** before
   authorizing cutover.
6. **Defer destructive contract:** Keep `DROP COLUMN`/`DROP TABLE` or legacy-key
   removal in a separate follow-up release after confirming zero live legacy
   readers and zero unmigrated rows.

## Gotchas

- `ALTER TABLE ... ADD COLUMN ... NOT NULL` without a constant default fails on
  non-empty tables; add nullable first, backfill, then validate constraints.
- Renaming a JSON/TOML struct field in place silently drops user state on
  upgrade; keep field aliases or an explicit `version` upcaster and reject
  unknown future versions (`version > SUPPORTED`).
- SQLite `PRAGMA foreign_keys` is per-connection and embedded KV stores do not
  clean orphans automatically; verify on a fresh connection.
- Skipping the rollback drill assumes a down-migration works without proof;
  reversing a backfill or dropping a dual-write column prematurely causes
  irreversible data loss if a release rolls back.

## References

- `references/expand-migrate-contract.md` — read for concrete SQL, embedded KV,
  and versioned file Expand→Migrate→Contract phase plans and legacy checklists.
- `assets/agents-snippet.md` — always-on schema evolution snippet for project
  agent instruction files.
