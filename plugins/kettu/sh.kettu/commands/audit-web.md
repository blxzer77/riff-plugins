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

1. If `.riff/verify.toml` exists, run `riff verify run --full` (passing `--target-url {{target_url}}` only when provided; external-target receipts do not clear local uncommitted delivery gates). If no harness exists yet, drive the real served UI in a real browser on throwaway state without touching product code or adding stray meta-files.
2. Inspect `browser-report.md`, `[route_coverage]`, multi-role isolation, console/network/Canvas health, reload persistence, and any failure screenshots directly; run Live-App Handoff Preflight when handing a live app to a user.
3. Never weaken probes or suppress errors; report `riff verify bundle` / receipt summary, covered vs uncovered routes, failing repro commands (`riff verify run --probe <id>`), and `Not verified` boundaries.
