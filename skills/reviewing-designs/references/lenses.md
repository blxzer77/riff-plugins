# Review lenses

Use only the lenses the design touches. Each question should end in a project fact
you can cite, not an opinion.

## Contents

- Runtime and operations
- Boundaries and data ownership
- Contracts and migration
- Failure
- Fit

## Runtime and operations

- How many processes, workers, replicas, and hosts run this code? Where is that
  configured? Does any proposed in-process state (cache, rate limiter, dedup set,
  lock, background thread) lose consistency or duplicate work across workers or
  replicas?
- What schedules background work today (cron, a worker, a timer)? Does the design
  use it or assume something else?
- Where does state live, and is it backed up? Does the design add state outside it?
- What happens on restart or rolling deploy while the new code is mid-operation
  (including old instances still serving while a schema change runs)?

## Boundaries and data ownership

- Which module owns each table, file, or service the design touches? Is that
  written down in a decision record or module docs?
- Does the design read or write another module's data directly?
- Does a boundary in the design match a real reason to change separately, or only
  a diagram?

## Contracts and migration

- Which fields, endpoints, events, or file formats are seen outside the code that
  produces them (API routes, mobile/partner clients, templates, exports)? Check
  whole-object serializers (`asdict`, `to_dict`, ORM/JSON struct tags) as well as
  direct field references.
- Does the design change response shapes, requiredness, nullability, enum values,
  error codes, or sort/cursor semantics for existing callers? Is there a period
  when old and new both work (expand, migrate, contract), and who moves callers?
- Does the rollout rename or drop a column, table, or field in the same deploy as
  running old instances, leaving rolling upgrades or rollback broken?
- For retryable commands, async jobs, or webhooks/streams: are idempotency-key
  mismatches and expiry defined, is delivery treated as at-least-once with replay
  protection and a reconciliation path, and can a partial rollout be undone
  without losing data?

## Failure

- Trace one failure: a dependency times out, the process dies mid-step, a job runs
  twice. What state is left, and is it what the design says?
- Are retries bounded and safe to repeat?

## Fit

- What is the simplest design that meets the stated goals in this project? If the
  proposal is more complex, what does the extra complexity buy?
- Does every new component remove a demonstrated problem?
- What would the person on call need when this breaks that the design does not give
  them?
