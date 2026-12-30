# Sources

This skill distills production deployment safety, rollback pre-verification,
anti-fake-green operational auditing, and mitigate-first incident response from
primary SRE literature and real-world agent deployment telemetry. Verified on
2026-12-30.

| Source | What this skill takes from it |
|---|---|
| Google *Site Reliability Engineering* — Ch. 14 ("Managing Incidents") & Ch. 8 ("Release Engineering") | Mitigate/restore service before deep post-hoc root-cause work; pre-verified rollback artifacts; durable post-mortem action items that prevent recurrence mechanically |
| Microsoft `agenticai-design-patterns` (`bounded-autonomy`; checked 2026-12-30) | Explicit human authorization gate for irreversible production/external mutations while keeping read-only forensics and verified execution crisp |
| Production agent operations audits (`riff-plugins` Phase 1 telemetry audit, 2026-12-30) | Live-topology reconciliation against stale repo docs, staging/prod bucket isolation checks, pre-stop active-job inventory, direct cutover with verified rollback over unrequested canary theater, and anti-fake-green healthcheck/backup read-back proofs |
| `riff-plugins` ADR-0008 & ADR-0009 (`riff verify run --target-url`, `capture-failure`) | Running deterministic verification against live deployed URLs and capturing incidents into permanent regression checks |

URLs:

- https://sre.google/sre-book/managing-incidents/
- https://sre.google/sre-book/release-engineering/
- https://github.com/microsoft/agenticai-design-patterns
