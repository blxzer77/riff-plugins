---
description: Reproduce a bug, crash, or flaky failure and prove its root-cause file:line before touching code
arguments:
  - name: symptom
    help: Error message, failing route/command, or unexpected behavior to diagnose
skills: [debugging-failures, verifying-changes]
mcp: [riff]
---
Diagnose the following failure using strict root-cause discipline (`debugging-failures`):

{{symptom}}

1. Check existing `.riff/evidence/` probe logs and screenshots when relevant, then reproduce the failure reliably on isolated throwaway state (real browser for UI symptoms, real CLI/API/test for backend) before proposing or writing any fix.
2. Trace real data and control flow in source until the exact origin `file:line` is proven; note any related bug-cluster defects across the same user flow.
3. Report the reproduction command, observed failure output, proven root cause (separating confirmed facts from inferences), and minimal root-cause fix plan — or emit a 5-line Escalation Packet if fixing requires a Tier-2 decision.
