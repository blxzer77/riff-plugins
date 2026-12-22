# Sources

This skill adapts contract-first acceptance framing and unattended run trails from
the sources below. Verified on 2026-12-21.

| Source | What this skill takes from it |
|---|---|
| `riff-plugins` `docs/design-vnext.md` (`.riff/contract.toml` and `riff contract check`) | Machine-enforced `allowed_globs`, `forbidden_globs`, anti-weakening diff checks, and criterion probe bindings |
| pstack `skills/figure-it-out/SKILL.md`, `skills/show-me-your-work/SKILL.md`, `playbooks/pause-safely.md`, and `playbooks/session-pickup.md` (`cursor/plugins` `aa9d1df`, MIT; read 2026-12-21) | Riskiest-unknown-first phase sequencing, append-only TSV decision trail with formula-safe sanitization and multi-run `start` markers, end-of-run transcript audit and independent `Attention` review, safe `wip:` pause checkpoints, and authoritative cold-start pickup without redoing completed work |

URLs:

- https://github.com/cursor/plugins/tree/main/pstack
