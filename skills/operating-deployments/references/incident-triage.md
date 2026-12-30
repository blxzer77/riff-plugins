# Live incident triage (mitigate-first)

Use this guide when production is actively degraded, throwing errors, or failing
health checks. Do not use it for offline bug reproduction in local development
(`debugging-failures`).

## 1. Strict read-only production forensics first

- Gather facts using read-only inspection only: current vs. previous deployed
  release SHA/tag, recent config/secret changes, error logs, metrics, health
  probes, and dependency status.
- Never modify live containers, configs, feature flags, databases, or files
  during triage before presenting a mitigation plan and receiving explicit
  human authorization.
- Check whether the deployed commit matches repository `HEAD`; mismatched stack
  traces or recent rollout timestamps point straight to a release regression.

## 2. Mitigate before deep root-cause debugging

- Prioritize restoring user-facing health over crafting a clean code fix live:
  1. **Rollback** to the last known-good release (only after confirming the
     previous artifact/image/config exists and is intact).
  2. **Kill-switch / feature-flag disable / traffic drain** when rollback is
     unavailable or schema-blocked.
  3. **Targeted containment** (rate limit, worker pause after noting in-flight
     jobs) if an upstream or abuse spike drives the outage.
- Present one compact authorization packet once (observed impact, verified
  rollback/mitigation target, blast radius, and post-mitigation smoke check).
  Once authorized, execute cleanly without lecturing.
- Verify recovery directly on the live endpoint (`riff verify run --target-url
  <url>` or real end-to-end probe) before declaring the incident mitigated.

## 3. Post-mitigation root cause and permanent mechanical capture

- Only *after* production is stabilized (or in parallel on a clean local
  worktree while awaiting human authorization), reproduce and fix the root cause
  locally.
- Convert every production incident into at least one permanent mechanical guard
  so the same failure cannot ship silently again:
  - A regression test that fails against the incident-inducing code and passes
    on the fix.
  - A `.riff/verify.toml` probe (HTTP, CLI, DB, restart, or browser check) if a
    runtime or wiring failure escaped unit tests.
  - A redacted failure capture (`python3 scripts/eval_suite.py capture-failure`
    where available) when an agent workflow or missing guardrail contributed.
- Record concrete evidence (what failed, mitigation taken, live verification,
  permanent check added, and explicit `Not verified` gaps).
