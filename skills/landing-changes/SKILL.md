---
name: landing-changes
description: Triages incoming PR feedback, heals CI, rebases, and lands clean branches. Use when addressing review comments, fixing PR CI, rebasing, retiring features, or merging. Not for reviewing-code.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Landing changes

Shipping clean code means surviving review feedback, remote CI, rebases, and
branch cleanup without sycophantic churn, weakened checks, or repo clutter. Keep
trajectory freedom high while holding hard finish-line safety and hygiene walls.

## 1. Incoming review-comment triage (anti-sycophancy)

- **Verify every comment in source before editing.** Treat human and bot review
  comments as hypotheses to check against actual code, callers, and tests—never
  as blind orders.
- **Disprove false positives with evidence.** When a comment rests on a misread,
  already-present guard, or inapplicable assumption, reply concisely with cited
  `file:line` or command output instead of adding defensive clutter or redundant
  abstractions.
- **Never weaken checks to appease feedback.** Do not delete assertions, add
  test skips, or loosen linters/CI just to clear a comment.
- **Respect locked contracts and convergence caps.** Refuse changes that violate
  locked `.riff/task-contract.toml` boundaries or collaborative UI/path freeze
  zones. If a comment contradicts a locked contract, demands an irreversible
  architecture fork, or review/fix rounds fail to converge after **3 rounds**,
  stop patching and escalate with a concise decision packet.

## 2. Commit-SHA-bound bounded CI self-healing

- **Bind every CI check to the current PR head SHA.** Confirm the failing run
  matches `git rev-parse HEAD`; never act on stale runs or treat a pre-push green
  run as current.
- **Classify before fixing.** Separate (a) real regressions introduced by the PR,
  (b) transient infra/test flakes, and (c) runner or environment drift. Fix real
  regressions at the root cause; re-run verified flakes without speculative edits.
- **Never tamper with CI definitions without explicit authorization.** Do not
  edit `.github/workflows/**` (or other pipeline definitions), lower coverage
  bars, or silence checks to turn CI green unless explicitly authorized.
- **Fail closed within a bounded retry cap.** Cap automated CI fix attempts
  (typically 2–3 targeted pushes) and avoid infinite sleep/poll loops. If CI
  stays red or hits missing permissions/infra faults, stop and emit a 5-line
  Escalation Packet (`Decision`, `Options/Trade-offs`, `Recommended Default`,
  `Reversible? (Y/N)`, `Resume Command`).

## 3. Safe rebase and merge readiness

- **Rebase non-destructively and honor branch guards.** Rebase cleanly onto the
  target base branch; check `git branch --show-current` before every push, never
  push directly to `main`/`master`, never force-push shared/protected branches,
  and never pass `--no-verify`.
- **Re-verify the full suite *after* the final rebase.** Pre-rebase receipts are
  stale once conflicts resolve or base advances. After the final edit/rebase, run
  `riff verify run --tier full` (or `--full`) first and `riff contract check`
  second—or the project's full test and entry-point checks when `riff` is absent.
- **Ship concrete proof-of-work and honor freeze zones.** Attach concise
  verification evidence (checks run, receipt/artifact summary, and explicit
  `Not verified` items such as remote runners or production environments) and
  confirm frozen UI/UX or sibling-owned paths on collaborative PRs remain
  untouched.

## 4. Clean landing and retirement hygiene

- **Zero stray agent meta-files in product repos.** Before final push or merge,
  verify `git status` and the PR diff contain no untracked or accidental
  `.agents/`, `AGENTS.md`, client instruction files, `.riff/evidence/`,
  `.riff/task-contract.toml`, or `.riff/decisions.tsv` unless intentionally
  tracked by the repository. Run `riff contract task-clear` once ephemeral task
  work lands.
- **Clean up merged branches and worktrees.** Delete merged local and remote
  feature branches and temporary git worktrees; if an abandoned branch must stay
  recoverable, archive it with an immutable tag before deleting the branch ref.
- **Complete feature retirements end to end.** When retiring a feature, module,
  or skill, remove all dangling references across code, tests (using only
  human-locked `retired_globs` waivers where enforced), active docs, catalogs,
  and manifests in one coherent sweep.
- **Coordinate upstream-to-downstream version sync.** When a change spans linked
  packages or repos, land upstream first and update downstream version pins or
  lockfiles cleanly against the landed release/SHA.

## Gotchas

- Blindly obeying low-signal bot comments turns clean 30-line code into bloated
  wrappers; verify first, push back factually when wrong.
- A green local test run before `git rebase origin/main` does not prove the
  rebased commit is green; always re-verify after the last history change.
- Deleting a feature without cleaning docs, manifests, and tests leaves broken
  links and stale catalog entries behind.

## References

- `references/sources.md` — the sources and production patterns this skill
  distills.
- `assets/agents-snippet.md` — always-on landing hygiene snippet for project
  agent instruction files.
