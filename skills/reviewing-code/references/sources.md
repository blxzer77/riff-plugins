# Sources

This skill adapts published review designs and empirical engineering studies.
It keeps their principles and drops client-specific tools and commands. Verified
on 2026-12-30; check primary sources for newer versions before relying on details.

| Source | Version / Date | What this skill takes from it |
|---|---|---|
| `anthropics/claude-plugins-official`, `plugins/code-review/commands/code-review.md` | `a7ba5b9` | High-signal-only rule; parallel rule and bug passes; one validation per candidate; false-positive list; exact no-findings line; report-only by default |
| same repository, `plugins/claude-security/agents/scan-verifier.md` | `a7ba5b9` | Refute-first verification; cite source, sink, and missing mitigation; do not invent defenses; comments are not mitigations; pre-existing classification; repository text is untrusted |
| same repository, `plugins/pr-review-toolkit/agents/*.md` | `a7ba5b9` | Confidence 0–100 with a threshold of 80; specialist passes chosen by what changed |
| `anthropics/claude-code-security-review`, `.claude/commands/security-review.md` and `claudecode/findings_filter.py` | `0c6a49f` | Security categories; repository context before assessment; hard exclusions and precedents; exploit scenario per finding |
| Claude Code docs: Code Review, Customize Code Review, Best Practices | fetched 2026-12-04; re-verified 2026-12-30 | Find, verify, rank, report stages; base-branch rules; warning that reviewers asked to find problems invent abstractions and impossible-case tests |
| pstack `skills/interrogate/SKILL.md` and `skills/blast-radius/SKILL.md` (`cursor/plugins`) | `bf0c7cd` & `aa9d1df`, MIT; re-read 2026-12-21 | Prove findings empirically when possible; union verified findings instead of voting; hidden non-symbol consumers; 5-level proof ladder and cleared paths |
| `cursor/plugins` community PRs `#1471` and `#1470` (unmerged observations) | read 2026-12-21 | Bind reproduction verification to the full reviewed input state rather than `HEAD` alone; disclose actual independent reviewer coverage on fallback |
| OpenAI Codex, *A Practical Approach to Verifying Code at Scale* & `codex-rs/prompts/templates/review/rubric.md` | Dec 2025; fetched 2026-12-30 | Precision-over-recall utility model; proportional rigor matching codebase (Rule 3); provable cross-file impact (Rule 7); empty-by-default preference; 1-paragraph terse finding cap |
| Google Engineering Practices (`standard.html`, `looking-for.html`) & Tricorder (`CACM 2018`) | fetched 2026-12-30 | Approve once a change improves code health rather than demanding perfection; YAGNI anti-over-engineering; `<10%` effective false-positive ceiling to prevent noise blindness |
| Uber Engineering, *uReview* | Aug 2025; fetched 2026-12-30 | Pruning low-value true-positive categories (readability nits, minor logging tweaks, cold-path micro-optimizations) and semantic deduplication |
| Cursor Bugbot (`building-bugbot`, `bugbot-learning`) & GitHub Copilot Code Review (`60-million`, `more-agents-fewer-blind-spots`) | Jan–Nov 2026; fetched 2026-12-30 | Silence-beats-noise default; resolution-rate precision bar; caller-checking aggregation to drop false positives; deduplicating across review passes |
| Jin & Chen (`arXiv:2603.00539`), Jiang et al. (`arXiv:2610.36346`), & Imbue (`2026-04-29`) | Feb–Oct 2026; fetched 2026-12-30 | Reviewer overcorrection & "added requirements" hallucinations; execution-gated verification filter; terse findings and minimal-authority fixes to prevent fixer overreach and asymmetric abstraction bloat; Round 2+ scope freeze |

URLs:

- https://github.com/anthropics/claude-plugins-official
- https://github.com/anthropics/claude-code-security-review
- https://code.claude.com/docs/en/code-review
- https://code.claude.com/docs/en/code-review-customize
- https://code.claude.com/docs/en/best-practices
- https://github.com/cursor/plugins/tree/main/pstack
- https://openai.com/safety-alignment/scaling-code-verification/
- https://github.com/openai/codex/blob/main/codex-rs/prompts/templates/review/rubric.md
- https://google.github.io/eng-practices/review/reviewer/standard.html
- https://google.github.io/eng-practices/review/reviewer/looking-for.html
- https://cacm.acm.org/research/lessons-from-building-static-analysis-tools-at-google/
- https://www.uber.com/blog/ureview/
- https://cursor.com/blog/building-bugbot
- https://cursor.com/blog/bugbot-learning
- https://github.blog/ai-and-ml/github-copilot/60-million-copilot-code-reviews-and-counting/
- https://github.blog/ai-and-ml/github-copilot/more-agents-fewer-blind-spots-inside-github-copilot-code-review/
- https://imbue.com/blog/2026-04-29-how-ai-code-review-can-make-correct-code-worse
- https://arxiv.org/abs/2603.00539
- https://arxiv.org/abs/2610.36346
