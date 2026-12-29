---
description: Run a strictly read-only, zero-noise code audit on the current diff or a specified branch/range
arguments:
  - name: scope
    help: Optional branch, commit range, or path (defaults to current working tree / branch diff)
    required: false
skills: [reviewing-code]
mcp: [riff]
---
Perform a strictly read-only defect audit following `reviewing-code`.
Scope (defaults to current uncommitted and branch diff against base): {{scope}}

1. Do not modify any files or run mutating commands. If `.riff/` exists, check `verify_status` and `contract_check` for stale receipts, boundary drift, or weakened assertions/tests.
2. Read the full diff and trace affected callers, serializers, state transitions, concurrency/resource lifecycles, and trust boundaries in the repository.
3. Attempt to disprove every candidate defect from source before keeping it; discard style nits and unverified speculation; report only verified behavioral, security, or merge-blocking findings with exact `file:line` evidence and a clear verdict.
