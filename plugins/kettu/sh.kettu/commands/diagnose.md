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

1. Reproduce the failure reliably first against isolated throwaway state (real headless browser for UI symptoms, real CLI/API/test runner for backend symptoms) before proposing or writing any fix.
2. Formulate falsifiable hypotheses, trace the real data/control flow in source, and test premises until the exact origin `file:line` is proven.
3. Report the reproduction command, observed failure output, proven root cause (separating confirmed facts from any remaining inferences), and the minimal root-cause fix plan—or stop and ask if fixing requires a design decision.
