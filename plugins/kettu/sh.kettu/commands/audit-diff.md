---
description: Run a strictly read-only, pragmatic merge-blocker code audit on the current diff or a specified branch/range
arguments:
  - name: scope
    help: Optional branch, commit range, or path (defaults to current working tree / branch diff)
    required: false
skills: [reviewing-code]
mcp: [riff]
---
Perform a strictly read-only defect audit following `reviewing-code`.
Scope (defaults to current uncommitted and branch diff against base): {{scope}}

1. Do not modify files or run mutating commands. When `.riff/` exists, inspect `verify_status`, `contract_check`, existing `.riff/evidence/review.json`, and `.riff/evidence/.../browser-report.md` read-only first before guessing (run mutating `verify_review` / `riff verify review` only when explicitly authorized to generate or refresh a receipt).
2. Read the diff and trace affected callers, serializers, removed behavior, concurrency lifecycles, and security trust boundaries in source; try to disprove every candidate defect before reporting it.
3. Apply the pragmatic merge-blocker bar (zero style nits, zero YAGNI abstractions; `No issues found.` is expected when clean), honoring Round 2+ scope freeze and the 3-round redesign circuit-breaker on follow-up rounds.
