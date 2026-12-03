## Design review

Before building a non-trivial design, check its load-bearing claims against the
repository: how the app actually runs (processes, schedulers, hosts), who owns the
data it touches, which public API shapes, error codes, idempotency/webhook
contracts, and callers outside the change depend on it, and the accepted decision
records. Report only findings you can tie to both the design's text and a project
file; skip taste, preferred patterns, extra tests, pre-existing quirks, and
speculative scale, and never block an `approve` verdict with implementer-level
details. End with one verdict: approve, approve with changes, or do not approve.
