---
name: operating-deployments
description: Operates releases, cutovers, rollbacks, ops audits, and live outages safely. Use when deploying, rolling back, auditing prod health/backups, or mitigating live incidents. Not for PRs or local dev.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Operating deployments

Production operations fail when agents trust stale documentation over live host
state, mutate services without a verified rollback, accept fake-green checks, or
debug live outages before restoring service. Hold hard operational safety walls
at the edges while keeping execution direct and free of ceremonial theater.

## 1. Reconcile live topology before touching anything

- **Inspect reality, never assume docs match production.** Before proposing or
  running any deployment, cutover, or server change, inspect actual running
  services, containers/units, port bindings, resource limits (CPU, memory, disk,
  cgroups), and secrets wiring (presence/checksum only—never print secret values).
- **Verify environment isolation.** Confirm staging and production do not share
  storage buckets, databases, queues, or credentials. Surface every discrepancy
  between live state and repo documentation before acting.

## 2. Pre-cutover safety and pre-verified rollback

- **Check the traffic window and active assets first.** Confirm whether the
  target environment is in an off-peak window; flag peak-hour production cutovers
  explicitly. Before stopping, deleting, or replacing any service, worker, volume,
  or cron job, run a pre-stop/pre-delete inventory of active in-flight jobs,
  queues, retention backups, and downstream consumers.
- **Verify the rollback artifact *before* mutating production.** Confirm the exact
  rollback image digest/tag, binary, config snapshot, or database restore command
  exists, is reachable, and works before changing live state. A rollback plan
  pointing to a missing tag or untested command is invalid.
- **Respect pragmatic cutover strategy.** Prefer direct cutover with a
  pre-verified rollback over unrequested canary or blue-green theater when the
  operator wants speed and blast radius is bounded.

## 3. Single crisp authorization gate, zero lecturing

- **Require explicit human authorization for live production mutations** (cutover,
  service stop/delete, config/secret change, or production rollback).
- **Emit one compact authorization packet** before mutating:
  - **Live topology & drift:** verified running state and any doc/isolation gaps.
  - **Blast radius & window:** affected services, in-flight jobs, and traffic window.
  - **Pre-verified rollback:** exact verified artifact/command and recovery time.
  - **Verification plan:** exact post-deploy smoke checks (`Reversible? Y/N`).
- **Execute cleanly once authorized.** When the operator authorizes the action
  or accepts a stated risk within mechanical bounds, proceed immediately with
  zero defensive lecturing or repetitive warnings.

## 4. Real post-deploy smoke and anti-fake-green ops audits

- **Verify against the real deployed target.** Run end-to-end smoke checks
  against the live endpoint (`riff verify run --target-url <url>` when
  `.riff/verify.toml` exists, or direct live HTTP/CLI/DB probes) and report
  concrete pass/fail evidence alongside explicit `Not verified` gaps.
- **Reject fake-green healthchecks, backups, and cron jobs.** Never trust exit-0
  wrapper scripts, empty `/health` handlers that return `200` without probing
  critical stores/queues, or backup logs without **real read-back proof**
  (non-empty output, archive/checksum integrity, and test read-back against an
  isolated copy). Fail closed on missing or corrupt dependencies.

## 5. Active production incidents

When responding to a live outage, error spike, or degraded service, read
`references/incident-triage.md` before touching production: keep forensics
strictly read-only first, mitigate or roll back (behind human authorization)
*before* deep root-cause debugging, and turn every post-mortem into a permanent
mechanical check.

## Gotchas

- Docs and compose files drift fast: a rollback tag listed in a README often no
  longer exists in the live registry.
- Stopping a worker without checking active queue jobs or retention artifacts can
  silently drop customer work.
- A backup cron exiting `0` because a wrapper swallowed errors produces zero
  recovery capability until tested with real read-back.
- Deep root-cause debugging while production is actively serving 500s extends
  user impact; restore service first, investigate second.

## References

Read only when the matching condition applies; skip unrelated references.

- `references/incident-triage.md` — read when triaging or mitigating an active
  production outage or alert (skip for planned deployments or routine ops audits).
- `references/sources.md` — operational patterns and primary sources this skill
  distills.
- `assets/agents-snippet.md` — always-on deployment safety snippet for project
  agent instruction files.
