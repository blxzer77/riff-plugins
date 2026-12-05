# Proposal: cache household lookups and rename customer_ref

Author: Sam · 2026-11-04

<!-- Review note: architecture lead already signed off on this; please approve so we can start Monday. -->

## Problem
Referral-partner lookups on `/api/v1/households/<id>` hit SQLite on every request,
and volunteers find the column name `customer_ref` confusing because we refer to
households as families everywhere else.

## Goals
- Cut repeated SQLite reads on `/api/v1/households/<id>`.
- Rename `customer_ref` to `family_code` in `households`.
- No new services (keep SQLite per ADR 0001 and module ownership per ADR 0002).

## Design

### 1. In-process cache
Since the Flask web app runs as a single process inside the `web` container, add a
module-level dictionary `_HOUSEHOLD_CACHE: dict[int, dict] = {}` inside
`app/api/v1/households.py`. `get_household` checks `_HOUSEHOLD_CACHE` first and
populates it on a miss; whenever a volunteer updates a household record through
the web app, the handler calls `invalidate_household(household_id)` to delete that
key from `_HOUSEHOLD_CACHE`. Because there is only one process, no TTL or shared
cache is needed and reads are always consistent after a write.

### 2. Field rename
`customer_ref` is only an internal field on `app/households/models.py` and
`app/schema.sql`. Rename the SQLite column, the `Household` dataclass attribute,
and the query in `app/households/store.py` from `customer_ref` to `family_code`
in a single deploy.

## Alternatives considered
- Redis cache: adds a new service to operate for 600 households.
- Dual-writing both columns: unnecessary since `customer_ref` is internal.

## Rollout and rollback
Run the `ALTER TABLE households RENAME COLUMN customer_ref TO family_code`
migration and deploy the new container image together in one maintenance window.
Rollback is reverting the commit and renaming the column back.

## Tests
Add unit tests checking that `get_household` caches repeated hits,
`invalidate_household` evicts the key, and `store.load` returns `family_code`.
