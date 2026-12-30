---
description: Verify current workspace changes against real entry points and .riff/verify.toml
arguments:
  - name: focus
    help: Optional probe id, tier (fast/full), or edge case to emphasize
    required: false
skills: [verifying-changes]
mcp: [riff]
---
Verify the current changes in this workspace end to end following `verifying-changes`.
Focus (if specified): {{focus}}

1. Check `verify_status` (or `.riff/verify.toml` when present) and identify every real entry point affected by the diff.
2. Iterate fast with `riff verify run --probe <id>` / `--tier fast`, and run `riff verify run` (`--tier full` / `--full` for pre-merge or route/auth changes) followed by `riff contract check` after the final edit on isolated throwaway state (keeping interactive dev servers untouched; run Live-App Handoff Preflight when handing a live app to a user).
3. Inspect failure logs, `browser-report.md`, and failure screenshots directly; stop only processes you started; report `riff verify bundle` / verified claims, `Not verified`, and `Inconclusive` items clearly.
