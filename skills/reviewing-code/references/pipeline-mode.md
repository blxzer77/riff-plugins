# Large-diff slicing and automated pipeline verdicts

Verified on 2026-12-30. Read only when reviewing large diffs that need chunked
slices or when an automated multi-agent pipeline explicitly requests JSON output.

## Chunked diff-slice sizing & tool availability

- Split large diffs into cohesive slices (by module, trust boundary, or
  changed-file group) sized to finish cleanly inside one turn without hitting
  transport or context timeouts. Aggregate surviving findings after all slices
  finish and deduplicate by root cause.
- Keep read-only shell and file-inspection tools available whenever the host
  environment relies on them to inspect files or run bounded checks; never
  disable shell tools on hosts without standalone file-reading tools. Enforce
  read-only discipline by forbidding edits and time-boxing every check so
  nothing hangs against live services.
- Inspect existing deterministic evidence read-only first (`riff verify status`,
  `riff contract check`, existing `.riff/evidence/review.json`, and
  `.riff/evidence/.../browser-report.md` when present) so slices verify what
  deterministic probes could not cover instead of re-deriving pass/fail checks.
  Run mutating `riff verify review` only when explicitly authorized to generate
  or refresh `.riff/evidence/review.json`.

## Optional compact JSON verdict

Use plain text by default. Emit this compact JSON shape **only** when a caller
or automated multi-agent pipeline explicitly asks for JSON output:

```json
{
  "verdict": "approve | changes_requested | redesign_escalate",
  "round": 1,
  "scope_frozen": false,
  "findings": [
    {
      "path": "src/example.py",
      "start_line": 12,
      "end_line": 18,
      "severity": "important",
      "blocking": true,
      "title": "One-line defect title",
      "why": "Concrete trigger and affected caller/sink",
      "evidence": "Cited lines and trace/check",
      "fix": "Smallest minimal-authority surgical patch"
    }
  ],
  "pre_existing": [],
  "checked": "Passes, riff evidence, cleared paths, and limits",
  "redesign_note": null
}
```

- `"approve"` requires zero blocking findings. Any rare `"nit"` finding must set
  `"blocking": false` and never trigger another revision round.
- Set `"scope_frozen": true` on Round 2+ (verifying only prior `important`
  findings plus regressions/scope creep in the fix diff).
- Emit `"verdict": "redesign_escalate"` with a concise `"redesign_note"` only
  when the 3-round circuit-breaker trips on a recurring seam.
