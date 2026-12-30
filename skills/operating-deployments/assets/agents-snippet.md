## Operating deployments

- Reconcile live topology (running services, ports, staging/prod storage
  isolation, limits, secrets presence) against repo docs before touching prod.
- Verify the exact rollback artifact/command exists and inventory in-flight jobs
  before mutating production; present one concise authorization packet and
  execute cleanly once approved without lecturing.
- Verify live targets post-deploy (`riff verify run --target-url <url>`), reject
  fake-green healthchecks or unverified backups without read-back proof, and
  mitigate/roll back live outages before deep debugging.
