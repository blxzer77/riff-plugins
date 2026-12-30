---
description: Verify current workspace changes against real entry points and .riff/verify.toml
arguments:
  - name: focus
    help: Optional probe id, route, or edge case to emphasize
    required: false
skills: [verifying-changes]
mcp: [riff]
---
Verify the current changes in this workspace end to end following `verifying-changes`.
Focus (if specified): {{focus}}

1. Check `verify_status` (or `.riff/verify.toml` if present) and identify every real entry point affected by the diff.
2. Rebuild or restart any compiled/bundled artifact if required. When a web UI is affected, inspect the live rendered page snapshot in an interactive real browser first to dynamically test the actual rendered buttons, forms, hover/dropdown menus, dialogs, and reload persistence, then run `verify_run` (`riff verify`, which runs auto-headed Chrome by default) on isolated throwaway state after the final edit.
3. Inspect any failure logs, `browser-report.md`, or failure screenshots directly; clean up temporary processes/files; and report `Verified`, `Not verified`, and `Inconclusive` claims with exact commands and observed outputs.
