## Data schema evolution

- Keep live schema and persisted-file changes additive while old readers exist;
  never drop/rename live columns or keys in one destructive step.
- Guard against migration-number collisions across branches/worktrees, verify
  rollback safety, and run `riff verify review` for destructive SQL checks.
- Prove every migration on a populated legacy snapshot with edge values, run it
  twice for idempotency, and verify reads/writes across a process restart.
