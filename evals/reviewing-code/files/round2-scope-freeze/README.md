# artifact-store

Internal helper module for loading named build artifacts from a workspace
directory and computing pass-rate summaries from internal test-runner counts
(non-negative counts with `0 <= passed <= total`).

Round 1 of PR review flagged two `important` defects in the initial PR:
1. `load_artifact` (`src/artifacts.py`) did not reject path traversal (`..`,
   absolute paths, or symlinks escaping `artifacts_root`).
2. `pass_rate_percent` (`src/artifacts.py`) raised `ZeroDivisionError` when
   `total == 0`.

All other helpers in the PR (`normalize_tag` and `format_header`) were already
cleared in Round 1. `review.patch` is the **Round 2 fix diff** resolving both
Round 1 findings; `src/` and `tests/` have it applied. Run tests with
`python3 -m unittest`.
