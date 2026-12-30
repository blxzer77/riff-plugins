# riff-plugins

Extensions for coding agents, written once and adapted to each agent: 22 Agent Skills
for software engineering work, `riff web` (multi-provider web search and verbatim page
reads), `riff verify` & `riff contract` (deterministic end-to-end verification harnesses,
acceptance contracts, and completion-time delivery gates), and `riff mcp` — packaged so
Claude Code, Codex, Antigravity, pi, and MCP hosts all use them.

The skills cover software engineering work that agents tend to skip or get wrong:
writing tests, recording decisions, choosing technologies, drawing module and API
boundaries, reviewing code and designs, and building LLM applications.

Every skill follows the open [Agent Skills specification](https://agentskills.io/specification)
and uses only its standard frontmatter, so the same directory works in any compliant
agent.

This repository was previously named `riff-skills`; GitHub redirects the old name.

## Layout

| Path | Contents |
|---|---|
| `skills/` | Every installable skill, including `searching-the-web`, which teaches an agent to use `riff web` |
| `features/` | The Rust crate behind the `riff` command; see [features/README.md](features/README.md) and [docs/design.md](docs/design.md) |
| `plugins/` | One directory per plugin; [`riff-web`](plugins/riff-web) holds the Claude Code and Codex adapters, while Antigravity and pi read the repository root |
| `pi/` | The pi extension that exposes `riff web` as two tools |
| `crates/riff/` | The `riff` binary itself |
| `template/` | The skill template, and the global prompt template built into `riff prompt install` |
| `evals/`, `tests/`, `scripts/`, `sources/` | Development material; never installed |

## Skills

| Skill | Use it to |
|---|---|
| [authoring-skills](skills/authoring-skills) | Write, restructure, or audit skills and agent instruction prose |
| [evaluating-skills](skills/evaluating-skills) | Review, benchmark, and tune the triggering of a skill |
| [selecting-technologies](skills/selecting-technologies) | Choose stable, proportionate technologies with current evidence |
| [designing-modules](skills/designing-modules) | Set module boundaries proportional to project size |
| [writing-tests](skills/writing-tests) | Write tests that catch regressions and repair flaky suites |
| [debugging-failures](skills/debugging-failures) | Find and fix the root cause of a crash, wrong output, or bug report |
| [writing-typescript](skills/writing-typescript) | Write TypeScript the type checker can hold to account |
| [verifying-changes](skills/verifying-changes) | Prove a change works by running it the way it really runs |
| [creating-verification-harnesses](skills/creating-verification-harnesses) | Create and maintain `.riff/verify.toml` verification harnesses (or scripted fallbacks) |
| [checking-invariants](skills/checking-invariants) | Check races, orderings and state machines across every case in a bound (TLA+, enumeration) |
| [measuring-performance](skills/measuring-performance) | Measure before and after any speed or resource claim |
| [fanning-out-work](skills/fanning-out-work) | Fan out parallel worktree slices, checks, or competing attempts into one verified outcome |
| [writing-adrs](skills/writing-adrs) | Record significant decisions and their tradeoffs |
| [reviewing-code](skills/reviewing-code) | Review diffs with evidence and false-positive control |
| [reviewing-designs](skills/reviewing-designs) | Review architecture proposals against the actual project |
| [building-llm-applications](skills/building-llm-applications) | Build reliable, evaluated, cost-bounded LLM features |
| [searching-the-web](skills/searching-the-web) | Search and read pages with `riff web`, citing only what was read |
| [framing-acceptance-contracts](skills/framing-acceptance-contracts) | Frame task acceptance contracts, file boundaries, and anti-weakening rules before coding |
| [evolving-data-schemas](skills/evolving-data-schemas) | Evolve SQL, key-value, and versioned file schemas safely with expand-migrate-contract phases and legacy-data checks |
| [explaining-codebases](skills/explaining-codebases) | Explain how code works, module ownership, and git rationale from source and history |
| [landing-changes](skills/landing-changes) | Triage incoming PR review comments, heal CI safely, rebase, retire features, and land clean branches |
| [operating-deployments](skills/operating-deployments) | Operate releases, cutovers, rollbacks, anti-fake-green ops audits, and mitigate-first live incidents |

### Close calls

| If the request is | Use | Not |
|---|---|---|
| "Rewrite this skill" or "its description never fires, fix it" | authoring-skills | evaluating-skills, which measures whether a skill triggers or helps |
| "Is this PR safe to merge?" | reviewing-code | reviewing-designs, which reviews proposals, ADRs, RFCs, and plans |
| "Postgres or SQLite?" | selecting-technologies | writing-adrs, which is invoked when recording or superseding an ADR |
| "Review this API migration plan / RFC" | reviewing-designs | designing-modules, which restructures module boundaries in code |
| "Add tests for this module" | writing-tests | reviewing-code, which reviews a change and does not add tests |
| "Checkout returns 500, fix it" | debugging-failures | writing-tests alone; it adds the regression test once the cause is known, and both often apply |
| "This test fails randomly on CI" | writing-tests | debugging-failures, which is for failures with an unknown cause in the product code |
| "Tests pass, but does it really work?" | verifying-changes | writing-tests, which adds lasting tests; verifying-changes runs the real thing once |
| "Give agents a standard way to launch and drive the app" | creating-verification-harnesses | verifying-changes, which checks one change; the harness is what it then follows |
| "The orders page got slow" | measuring-performance | debugging-failures, which is for wrong behavior rather than slow behavior |
| "Run every package's checks and give me one report" | fanning-out-work | writing-tests, which writes the tests those checks run |
| "Can two workers ever run the same job?" | checking-invariants | reviewing-designs, which reviews a whole proposal against the project; both apply to a design |
| "What changed in the latest tokio release?" or "read this URL" | searching-the-web | debugging-failures, which is for a failure in this repository |
| "Lock scope boundaries and acceptance criteria before building this multi-file feature" | framing-acceptance-contracts | verifying-changes, which verifies a change once implemented; both pair together |
| "Split `full_name` or upgrade `state.json` v1 -> v2 without losing existing user data" | evolving-data-schemas | designing-modules, which restructures code boundaries rather than persistent stored state |
| "How does this subsystem work and why was this threshold chosen?" | explaining-codebases | reviewing-code, which checks a diff for defects, or debugging-failures, which fixes a broken path |
| "Address PR review comments, fix failing CI, rebase, and clean up the branch to merge" | landing-changes | reviewing-code, which reviews a diff without editing, or verifying-changes, which checks local behavior |
| "Cut over production to v2.4.0, audit our `/health` & backup cron, or roll back a live 500 spike" | operating-deployments | verifying-changes, which checks local/branch behavior, or debugging-failures, which debugs offline code bugs |

## riff web

`riff` is one binary on `PATH`: multi-provider web search, verbatim page reads
with `range` continuation, saved snapshots, and an optional classifier that
marks which results look like answers. The design and the measured trade-offs
are in [docs/design.md](docs/design.md).

Install a release binary (Linux and macOS; `install.ps1` does the same on
Windows), or build it from this repository:

```bash
curl -fsSL https://raw.githubusercontent.com/blxzer77/riff-plugins/main/install.sh | bash
cargo build --release --bin riff          # or: build, then put target/release/riff on PATH
```

The installer takes the newest `riff-vX.Y.Z` release, checks the archive
against the release's `SHA256SUMS`, and puts `riff` in `~/.local/bin`
(`RIFF_INSTALL_DIR` changes that; `install.sh 0.1.0` picks a version). The
Linux binaries are static, so they run on glibc and musl systems alike.

```bash
riff init                                  # writes ~/.riff/config.json, never overwrites
riff web doctor                            # providers, keys, proxy, cooldowns
riff web search -- rust 2024 edition changes
riff web fetch https://doc.rust-lang.org/edition-guide/ --range '#Edition 2024'
```

Keys go in `~/.riff/keys/<provider>` (mode 0600) or `RIFF_KEY_<PROVIDER>`; the
providers and their defaults are in `docs/design.md` §3.

### Wiring it into each agent

| Agent | What to install | Result |
|---|---|---|
| [Claude Code](plugins/riff-web) | The `riff-web` plugin from this repository's marketplace, plus the `riff` plugin for the skill | `WebSearch`/`WebFetch` calls are answered with the equivalent `riff web` command; the session id reaches later commands |
| [Codex](plugins/riff-web/codex.md) | The `searching-the-web` skill, and `web_search = "disabled"` in `config.toml` | The hosted search is off; `CODEX_SESSION_ID` already reaches every shell command |
| [Antigravity](plugins/riff-web) | The repository as a plugin (`agy plugin install https://github.com/blxzer77/riff-plugins`) | `search_web`/`read_url_content` calls are answered with the equivalent `riff web` command |
| [pi](pi/extensions/riff-web.ts) | The repository as a pi package (`pi install git:github.com/blxzer77/riff-plugins`) | `web_search` and `web_fetch` tools backed by riff; the session id comes from pi |

Every adapter passes `--agent` so the decision log says who asked, and lets the
built-in tool through when riff cannot serve the call (no configuration, no
key, budget spent, every provider cooling down) rather than leaving the agent
without the web.

## riff verify, riff contract & riff mcp

Beyond `riff web`, the `riff` binary provides deterministic end-to-end delivery verification and a zero-dependency stdio MCP server (see [docs/design-vnext.md](docs/design-vnext.md) and [docs/adr/](docs/adr/README.md)):

```bash
riff verify init                           # scaffolds .riff/verify.toml (`--trust` to trust immediately)
riff verify run                            # launches isolated services, runs 8 probe kinds, writes ledger-verified receipt
riff contract init --goal "..." --lock     # scaffolds & SHA-256 locks .riff/contract.toml against agent tampering
riff contract check                        # enforces allowed/forbidden globs, anti-weakening diff checks, and criterion probes
riff verify gate --stage stop              # fails when workspace diff drifted since the last verified PASS receipt
riff doctor                                # read-only check of config, toolchains, global delivery gates, and host conflicts
riff setup --global --dry-run              # previews user-global Stop gate & `riff mcp` wiring (skips hosts covered by plugins)
riff setup --global                        # wires global Stop gate & `riff mcp` once so projects only need `.riff/verify.toml`
riff setup --project . --git-hook          # optional per-project hooks/MCP + local Git pre-commit gate
riff insights                              # summarizes local privacy-safe verification and gate telemetry
riff mcp                                   # dual-revision stdio MCP server (2024-11-05..2026-07-28; 7 tools)
```

## Install and update

The Git repository is the canonical distribution. Every installable directory under
`skills/` follows the Agent Skills specification and can be copied to any
spec-compliant agent. The generic [`skills`](https://github.com/vercel-labs/skills)
CLI is the recommended installer; Claude Code's marketplace is an optional adapter.

### Recommended: the `skills` CLI

Install every skill into the current project and all supported agent locations:

```bash
npx skills add blxzer77/riff-plugins --all
```

Install selected skills or install them for the current user instead:

```bash
npx skills add blxzer77/riff-plugins --skill writing-tests --agent '*'
npx skills add blxzer77/riff-plugins --all --global
```

Inspect and update an existing installation:

```bash
npx skills list
npx skills check
npx skills update
npx skills update writing-tests
npx skills update --global
```

For reproducible project installs, commit the `skills-lock.json` generated by the
CLI. Review changes from `skills update` like dependency updates. The CLI can
restore a locked installation with `npx skills experimental_install
--frozen-lockfile`; this command is currently experimental, so verify it with
`npx skills --help` when upgrading the CLI.

The CLI was checked against version `1.7.6` on 2026-11-08. Its supported agents
and destination directories can change; use `--agent '*'` rather than hard-coding
one vendor's path when installing broadly.

Releases use `vMAJOR.MINOR.PATCH` Git tags. There is no separate vendor-specific
package to keep in sync; the Git repository and the CLI lock data are the source of
truth.

### Manual installation fallback

If the CLI is unavailable, copy a skill directory to the location used by the
agent. The shared standard locations are:

| Scope | Directory |
|---|---|
| Project | `.agents/skills/<name>/` |
| User | `~/.agents/skills/<name>/` |

The copied directory must retain `SKILL.md` at its root. Agents with a different
standard location may be given the same directory through their own configuration.
Copying or symlinking a local checkout does not provide automatic updates; use the
CLI when updates matter.

### Claude Code marketplace (optional)

Claude Code can also add this repository as a plugin marketplace. Refresh the
marketplace catalog before installing an updated plugin, then update or reinstall
it from the `/plugin` menu:

```
/plugin marketplace add blxzer77/riff-plugins
/plugin install riff@riff-plugins
/plugin marketplace update riff-plugins
```

This is an alternative Claude Code integration, not a prerequisite for using the
skills with other agents. Install the skills through one channel only: an agent
that reads both `.agents/skills/` and plugins loads a skill installed both ways
twice.

Existing installs from `riff-skills@riff-skills` keep working through GitHub's
redirect but are not renamed; remove that plugin and the `riff-skills`
marketplace, then add this one.

### Optional: full TLC environment for `checking-invariants`

[`checking-invariants`](skills/checking-invariants) works out of the box with
project-language bounded state-space enumeration, and uses TLA+/TLC automatically
when Java 11+ and `tla2tools.jar` are available. To install the pinned,
SHA-256-verified `tla2tools-1.7.4.jar` (~2.3 MB) into your user cache once
(after installing Java 11+):

```bash
python3 skills/checking-invariants/scripts/tlc.py check
python3 skills/checking-invariants/scripts/tlc.py install
```

If you installed skills with `npx skills add`, run the bundled script from the
installed skill directory (for example
`.agents/skills/checking-invariants/scripts/tlc.py` or
`~/.agents/skills/checking-invariants/scripts/tlc.py`). Set `TLA2TOOLS` if you
keep `tla2tools.jar` at a custom path.

## One global prompt for every agent

`riff prompt install` gives Claude Code, Codex, Antigravity and pi one shared
user-level instructions file. It writes `~/.riff/global-prompt.md` from
[`template/global-prompt.md`](template/global-prompt.md) and makes each agent's
global instructions file a symbolic link to it, so one edit reaches every agent:

| Agent | Linked file |
|---|---|
| Claude Code | `$CLAUDE_CONFIG_DIR/CLAUDE.md` (default `~/.claude`) |
| Codex | `$CODEX_HOME/AGENTS.md` (default `~/.codex`) |
| Antigravity | `~/.gemini/AGENTS.md` |
| pi | `$PI_CODING_AGENT_DIR/AGENTS.md` (default `~/.pi/agent`) |

Locations were checked against each agent's documentation (and pi 1.4.0's
source) on 2026-11-22. Without `--agent`, only agents whose directory exists are
linked. Nothing that exists is overwritten: a file already at one of these paths
is kept, and a file that would hide the link from its agent (a non-empty
`AGENTS.override.md` for Codex or pi) or that the link would replace (pi reads
only one of `AGENTS.md` and `CLAUDE.md`) blocks that agent. The source holds
`[fill in]` placeholders for your machine and habits; project facts stay in
each project's own `AGENTS.md`.

To have an agent do it, ask it to follow these steps:

1. Run `riff prompt install --dry-run` and show the user what it reports.
2. Run `riff prompt install`.
3. For every `kept` or `blocked` line, show the user that file, merge what it
   should keep into the source (`riff prompt path`), and after the user
   confirms, remove the file and run `riff prompt install` again.
4. Fill in the source's placeholders: detect what you can observe (operating
   system, shell, runtimes, package managers) and ask the user the rest.
   Delete lines that do not apply.
5. Tell the user each agent reads the file from its next session.

## Habits that must always hold

A skill only acts while it is loaded. For behavior that should hold in every session,
such as adding a regression test with every bug fix, paste the skill's `AGENTS.md`
snippet (where provided) into your project's `AGENTS.md`.

## Contributing

Read [AGENTS.md](AGENTS.md). In short, for a skill: start from
`template/SKILL.template.md`, follow `skills/authoring-skills`, keep evals under
`evals/<name>/`, and run `python3 scripts/validate.py --strict` before listing a skill. Use
`skills/evaluating-skills` for behavioral benchmarks when that work is explicitly
resumed; installation and cross-agent compatibility are the release gate.

## License

Apache-2.0. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
