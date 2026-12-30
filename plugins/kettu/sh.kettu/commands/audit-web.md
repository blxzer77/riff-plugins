---
description: Run a full multi-role real-browser and route-coverage audit locally or against a target URL
arguments:
  - name: target_url
    help: Optional running preview/staging URL (omit to boot isolated local services)
    required: false
skills: [verifying-changes, creating-verification-harnesses]
mcp: [riff]
---
Run a full-site browser and runtime audit for this project.
Target URL override (empty means auto-launch local isolated build): {{target_url}}

1. If `.riff/verify.toml` exists, run `riff verify run --full` (which prefers real headed Chrome automatically; add `--target-url {{target_url}}` only when a target URL was provided above; remember external-target receipts do not clear local uncommitted delivery gates). Also open key or newly changed pages in an interactive real browser snapshot to dynamically explore live rendered controls, hover/popover menus, dialogs, and validation edges that static selectors might miss. If no harness exists yet, inspect the repository and drive the real served UI in an interactive headed/desktop-parity Chrome across its routes and roles on throwaway data without creating `.agents/skills/`, `AGENTS.md`, or `CLAUDE.md` files in the repository.
2. Check `[route_coverage]` completeness, multi-role authorization boundaries, console/page/network errors, Canvas/WebGL non-blank rendering, and reload persistence.
3. Read `.riff/evidence/runs/<run_id>/browser-report.md` and inspect every failure screenshot directly; never weaken probes or ignore errors; report covered vs uncovered routes, failing routes/flows with repro commands, and `Not verified` items.
