# Verifying a candidate

Contents: [The standard](#the-standard) · [Proof ladder and cleared paths](#proof-ladder-and-cleared-paths) · [Empirical reproducer bar](#empirical-reproducer-bar) · [Removed-behavior audit](#removed-behavior-audit) · [Consumers a search does not show](#consumers-a-search-does-not-show) · [Pre-existing or introduced](#pre-existing-or-introduced) · [Confidence and severity](#confidence-and-severity) · [Independence](#independence)

Verified on 2026-12-30. Adapted from published verifier designs.

Each candidate gets one job: try to disprove it. It is reported only if that fails.

## The standard

Keep a candidate only when you can cite, at `file:line`:

1. **Cause** — the changed line that introduces or reaches the defect.
2. **Trigger** — a supported, reachable input, caller, or state that reaches it.
   For security findings, name who authors that input and the line that shows the
   code trusts them.
3. **Consequence** — what breaks for a named caller or sink, or what the attacker
   gains beyond what their position already allows.
4. **No defense** — the guard, type, framework default, or caller check you looked
   for and did not find.

"Looks risky", "violates best practice", or "could break in some configuration" is
not enough. Neither is a candidate you could not fully trace; say what stopped you
and drop it.

Do not invent a defense to kill a finding either. Refute only with a mitigation you
located and read. "The framework probably escapes this" is a reason to go read the
framework call, not a refutation.

Distinguish an invented defense from an untraceable caller boundary: do not excuse
a defect you observed on a visible sink by guessing that a framework or client
mitigates it, but do not treat the absence of callers, route handlers, or external
services in the repository as proof of "no defense" for missing upstream
authorization or unverified ID predictability. When the exploit depends on unseen
callers or out-of-repo contracts, you could not trace the full path—drop the
finding and state the gap under `Checked` limits.

## Proof ladder and cleared paths

For risky changes, identify the one or two load-bearing facts the change's safety
depends on first rather than writing a long list of speculative "maybes". Push each
safety fact as far down this ladder as is cheap, and state plainly where you stopped:

1. **Stated only** — worthless on its own.
2. **Code cited** — exact `file:line` or pinned dependency source (not assumed library behavior).
3. **Path traced** — step-by-step walk proving the bad case reaches or cannot reach the sink.
4. **Executed in isolation** — a small script or test running the real code and pinned dependency that fails loudly if the assumption is wrong.
5. **Reproduced live** — observed on the running system.

List paths you actively checked and proved safe separately under `Checked` (cleared),
distinct from confirmed findings and unverified limits.

## Empirical reproducer bar

A candidate you can show by running something is stronger than one you traced.
Passing existing tests do not refute a candidate when those tests never call the
changed path or mock each side independently with hardcoded old fixtures.

For subtle concurrency races, lock/ordering bugs, parser/encoding edge cases, or
non-obvious security exploit chains, static tracing alone produces high false
positives: run a minimal, bounded scratch reproducer (one-off test, small script,
or race detector) against a scratch copy of the changed code before blocking
merge. Work outside the reviewed tree and leave the tree and git state unchanged.
Time-box scratch checks tightly and never run unbounded or blocking commands
against live services in a read-only review. If the reproducer does not show the
failure—or only triggers on synthetic inputs no real caller can produce—drop the
candidate; do not keep it on the strength of argument alone.

Bind every reproduction check to the exact reviewed input state—base revision
plus staged, unstaged, untracked, and relevant generated inputs or runtime
configuration. Matching `HEAD` or a clean `git status` alone does not prove input
equivalence; if the original reviewed state cannot be reconstructed, note the
verification as inconclusive under `Checked` rather than dropping a previously
reproduced finding or claiming it fixed.

## Removed-behavior audit

When a diff deletes, narrows, or replaces guards, fallbacks, branches, retries,
feature flags, or error handling:

1. Check whether the removal is explicitly required by the stated PR intent,
   contract, or migration scope.
2. Trace callers, config/flags, and commit history (`git log -S` or blame) to see
   what invariant, legacy caller, or failure mode the removed lines protected.
3. Report an unintended removal only when you can name the specific caller,
   state, or failure path that now breaks; do not flag deliberate deletions
   scoped by the change.

## Consumers a search does not show

A symbol search finds callers, not everything that depends on the changed value.
Before clearing a change to a name, a shape, or a default, look where the search
stops: serialized payloads or queue events another module reads, keys built from
strings, database or API field names, configuration and templates, feature flags,
and code in another language that reads the same bytes. A search that finds
nothing is still a result; say what you searched for.

## Pre-existing or introduced

Compare the candidate's source, sink, guards, and routes with the pre-change code.
If all of them read the same before the change, the defect is pre-existing: report
it in the separate section, not as a finding of this review. A new caller, route, or
input that the change adds to an old unguarded sink is the change taking part, so
report it as a finding — anchor on the changed caller (`file:line`) and cite the
sink in `Evidence:`.

## Confidence and severity

Rate confidence 0–100 that all four parts hold. Report at 80 or above; below that,
drop it. Severity follows the consequence the code supports, not the one the claim
asserts: `important` for a defect that should block merge, `nit` (omitted by
default; always non-blocking) for a real, high-value minor one. Lower a severity
when verification shows a hurdle; never raise it to make a finding more persuasive.

## Independence

The candidate's author is the worst verifier: they already believe it. When the
environment supports independent workers, give each candidate to a fresh one with
the claim, the diff, and repository access, but not the reasoning that produced the
claim. When it does not, re-read the cited lines from scratch before keeping it.

When several passes or reviewers produce candidates, verify each and keep every
one that survives, merging those with one root cause. Do not vote: reviewers find
different defects, so a finding only one of them raised is no weaker for it. When
multi-channel or cross-family review is attempted and a channel fails, skips, or
falls back to the same model family, record the actual independent coverage under
`Checked` rather than claiming cross-family coverage; still keep verified findings
from the channels that ran.
