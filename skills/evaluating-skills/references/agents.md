# Agent adapters

Contents: [Adapters](#adapters) · [antigravity](#antigravity) · [pi](#pi) · [claude-code](#claude-code) · [codex](#codex) · [command](#command-generic) · [Filesystem access](#filesystem-access) · [Caveats](#caveats-for-every-agent) · [Adding an adapter](#adding-an-adapter)

The eval scripts drive agents through the repository's adapter layer. Pick one with
`--agent <name>`; `--agent-bin`, `--agent-home`, `--model`, and `--confinement` pass through.

## Adapters

| Adapter | Status | Skill installed at | Trigger detected when | Config isolation |
|---|---|---|---|---|
| `antigravity` (`agy`) | Verified | `<workdir>/.agents/skills/<name>/` | `step_update` tool call reads `<name>/SKILL.md` (`read_file` / `view_file` / `run_command`) | Ephemeral per-run `HOME` (`u-home`) copying only `antigravity-oauth-token` (0600); zero global rules/plugins/skills; `--input-format stream-json` |
| `pi` | Verified | `<workdir>/.riff-skill/<name>/`, passed with `--skill` | a `read` tool call opens `<name>/SKILL.md` | `--no-skills --no-context-files --no-extensions --no-prompt-templates --no-session` |
| `claude-code` | Verified (with a Claude Code-compatible binary) | `<workdir>/.claude/skills/<name>/` | trigger evals: a `Skill` call for `<name>`; output evals: that or a read of `<name>/SKILL.md` | `--setting-sources project --strict-mcp-config` |
| `codex` | Verified | `<workdir>/.agents/skills/<name>/` | a `command_execution` item (including `bash -lc '...'`) reads `<name>/SKILL.md` | Ephemeral per-run `HOME`/`CODEX_HOME` (`u-home/.codex`) copying only `auth.json` (0600) + `--ignore-user-config --ignore-rules` under Linux `unshare` |
| `command` | Generic | `--skills-dir` (default `.agents/skills`) | stdout contains `<name>/SKILL.md` | whatever your command does |

Last end-to-end runs: `antigravity` on 2026-12-22 (`agy 1.6.1`, confined via Linux `unshare`), `codex` on 2026-12-22 (`codex-cli 0.179.0`, confined via Linux `unshare`), `claude-code` on 2026-11-16 with a Claude Code-compatible
binary, `pi` on 2026-10-30. Agent CLIs change their
flags and output, so re-verify an adapter that has not run recently (see
[Adding an adapter](#adding-an-adapter)).

Only reading a SKILL.md counts as loading it. Listing or searching a directory that
contains one (`ls`, `find`, `grep`, glob tools) does not.

Trigger evals use the agent's own skill-invocation signal when it has one. Their
sandbox is empty, so the installed skill is the only file in sight; agents told to
"rename this module" or "implement a CSV export" open it while looking for something
to work on, and counting that read reported 3/3 triggers on unrelated queries. Output
evals have a real fixture and an explicit task, so a read of SKILL.md there is the
agent using the skill.

Every run starts in a fresh git repository under `~/.cache/riff/checkouts/`
(`--sandbox-root`), with only the skill under test installed and excluded from
git. The install is removed before outputs are copied. The path, the initial commit
and its author say nothing about evaluation, and `PWD` names the run's own
directory; keep it that way when choosing a `--sandbox-root`. A fresh directory is
not a confinement; see [Filesystem access](#filesystem-access).

### antigravity

- Accepts `--agent antigravity` (or alias `agy`). Streams prompts on `stdin` via
  `--input-format stream-json --output-format stream-json --dangerously-skip-permissions`,
  avoiding command-line `ARG_MAX` limits on large prompts and grader transcripts.
- Each trial receives a fresh ephemeral `HOME` (`<sandbox>/u-home`) containing only a
  mode-0600 copy of `antigravity-oauth-token` (from `--agent-home` or
  `~/.gemini/antigravity-cli/antigravity-oauth-token`), so global `AGENTS.md`,
  `~/.gemini/config/plugins/`, global skills, and host conversation databases never leak.
- Records granular usage (`input_tokens`, `output_tokens`, `cache_read_tokens`,
  `thinking_tokens`, `total_tokens`) and `num_turns` from the terminal `result` event.
- The grader (`complete()`) runs with `--disable-slash-commands` and can pick a
  cross-family model (for example `claude-sonnet-5-5-medium`) while runs use Gemini 4
  models (`gemini-4-hydrogen-high`, `gemini-4-neon-medium`, `gemini-4-carbon-medium`).

### pi

- Prompt goes on stdin. JSON events come from `--mode json`. The final text is
  the last `turn_end` message that contains text, and tokens are the sum of
  `usage.totalTokens`.
- `--no-skills` turns off discovery, including `~/.agents/skills`, and leaves
  `--skill` paths active. That means the skill under test is the only one the
  agent sees.
- The grader and improver run with `--no-tools`.

### claude-code

- `-p --output-format json` prints only the final result. Tool calls are read
  from `<home>/projects/*/<session_id>.jsonl`, where `<home>` is
  `--agent-home`, otherwise `$CLAUDE_CONFIG_DIR`, otherwise `~/.claude`. When a
  compatible binary keeps its config somewhere else (for example `~/.cometix`),
  pass `--agent-home`.
- Without `--setting-sources project`, the user-level `CLAUDE.md` and user
  skills leak into every run. In testing, a user-level CLAUDE.md changed the
  reply language.
- `CLAUDECODE` is removed from the environment so runs can be launched from
  inside a session. Sessions are persisted so detection works, and the
  sandbox's project directory is deleted after parsing.
- Runs use `--permission-mode bypassPermissions`, because a non-interactive run
  cannot answer permission prompts. The agent can then do anything your user can;
  see [Filesystem access](#filesystem-access).
- The grader runs with `--tools ""` and `--no-session-persistence`.

### codex

- Verified against `codex-cli 0.179.0` inside Linux `unshare` confinement.
- Each trial receives an ephemeral `HOME` / `CODEX_HOME` (`<sandbox>/u-home/.codex`)
  carrying a mode-0600 copy of `auth.json` (from `--agent-home`, `$CODEX_HOME`,
  or `~/.codex`), plus `--ignore-user-config --ignore-rules` for default models so
  host `config.toml`, `AGENTS.md`, execpolicy rules, `mcp_servers`, `plugins`, and
  `~/.agents/skills` never leak into runs.
- Custom providers and profiles (for example `--model <profile>` matching
  `<profile>.config.toml` or `--model <provider>/<model>` matching
  `[model_providers.<provider>]`) stage a minimal sanitized `config.toml` (only
  `[model_providers.*]`, with `cat <file>` auth rewritten to a mode-0600 copy
  under `$CODEX_HOME`) and model/provider-only `<profile>.config.toml` files into
  the isolated `CODEX_HOME`, keeping `--ignore-rules` and omitting `mcp_servers`,
  `plugins`, `projects`, and host `AGENTS.md`.
- `sandbox.py` dereferences symlinked binaries under masked roots (such as
  `~/.local/bin/codex -> ~/.codex/packages/.../bin/codex`) and mounts only the
  binary's parent `bin/` directory read-only — never the `~/.codex` config root.
- Uses `--dangerously-bypass-approvals-and-sandbox` because Codex's inner sandbox
  is redundant/conflicting inside an already-isolated Linux `unshare` mount+PID
  namespace; do not use `--confinement none` on untrusted fixtures.
- Emits JSONL events (`item.completed`, `turn.completed`) where shell reads are
  wrapped in `/bin/bash -lc '...'` (unwrapped by `skill_loads()`) and `usage`
  reports `input_tokens` (inclusive of `cached_input_tokens`),
  `cache_write_input_tokens`, `output_tokens`, and `reasoning_output_tokens`.

### command (generic)

`--agent-cmd` is a shell-style template. Placeholders:

- `{prompt_file}`: the prompt is written there.
- `{workdir}`: the sandbox.
- `{skill_dir}`: the installed copy, or empty for baseline runs. Under
  `run_routing.py`, the directory that holds every installed skill.

All of stdout is taken as the response, and tokens are not reported. Trigger
detection is a substring match, so it only works when the agent prints the
files it reads; otherwise every run looks like "not triggered".

```bash
run_triggers.py --skill skills/x --agent command \
  --agent-cmd "my-agent --quiet --prompt-file {prompt_file}" --skills-dir .agents/skills
```

## Filesystem access

By default (`--confinement none`), the harness gives each run its own working directory
but does not confine the agent to it. Pass `--confinement unshare` (or `--confinement auto`)
on Linux to wrap every agent process in a private mount+PID namespace (`unshare --mount
--pid --fork --mount-proc` as root, or `--user --map-root-user` when rootless user
namespaces are enabled): host `/root`, `/home`, `/tmp`, and `/var/tmp` are replaced with
fresh empty `tmpfs` mounts, exposing only the trial workdir at `/tmp/app`, the ephemeral
auth-only `HOME` at `/home/dev`, and read-only toolchains under `/var/tmp/t/`. PID
namespace teardown guarantees zero leaked background processes. Every run is also audited
by `scan_transcript_escapes`; runs that access paths outside the working directory are
marked `contaminated: true` in `timing.json` and excluded from `aggregate.py` quality
denominators.

- Run evals inside a container or VM, or pass a wrapper that confines the agent to
  its working directory as `--agent-bin` (for example bubblewrap, or a separate OS
  user). Give the agent only the environment variables it needs.
- Without such confinement, tell the user before running, run only fixtures and
  queries you trust, and scan every transcript for reads outside the run's
  directory before grading.

Confinement also keeps the result honest. In a 2026-11-24 batch of 45 unconfined
`pi` runs, one searched `/root` and `/tmp` for a function name from its task, read
the case's expected output from a scratch copy, listed the other runs'
directories, and queried the orchestrating app's local database; its result had to
be discarded. Hide everything but the working directory: the repository and its
evals, scratch files, other runs, and the agent's own session history. Where
bubblewrap is not installed, root can use util-linux `unshare --mount --pid --fork
--mount-proc`: inside, mount empty tmpfs over the home directory and `/tmp`, then
bind back only the agent's install, a copy of its model settings and any key file
they read, and the working directory.

The harness does not trust the working directory after a run. It keeps install
records in memory and removes only paths that still resolve inside the working
directory; it computes `changes.patch` from its own copy of the repository, so
the agent's git configuration cannot make the harness run commands; and it copies
symlinks as links.

## Caveats for every agent

- **Rate limits corrupt results silently.** An agent that hits HTTP 429 mid-task may
  still exit 0 with a half-done workdir. Adapters detect the agent's terminal error
  state (`RunResult.error`); `run_evals.py` and `run_triggers.py` retry such runs
  (`--retries`, backoff). `run_evals.py` marks runs that keep failing `"error"` in
  `timing.json` and `grade.py` / `aggregate.py` exclude them; `run_triggers.py`
  counts them as errors. Timeouts are not retried. Keep total concurrency (`--jobs`
  across everything you run at once) below what your model endpoint allows;
  running output and trigger evals in parallel is the usual way to exceed it.
- **Simple prompts rarely trigger skills.** Agents load a skill only when a task
  seems to need more than they already know. In testing, a Claude Code-compatible
  agent wrote a pirate greeting without loading a pirate-greeting skill; pi
  loaded it. Write substantive, realistic queries, and compare trigger rates
  between agents rather than assuming one agent's rate holds for another.
- Trigger runs on streaming adapters (`pi`, `codex`) stop as soon as the skill
  load is seen, so the response is incomplete by design. `claude-code` runs
  always finish.
- `timing.json` duration is wall time measured by the runner. Token counts
  follow each agent's own accounting (Claude Code counts cache reads), so
  compare tokens within one agent only.

## Adding an adapter

Subclass `Adapter` in the adapter module, set `name`, `verified`, `skills_subdir`
and `streams_events`, implement `command`, `parse`, `complete`
(and `detect_line` if the agent streams events), then register it in
`ADAPTERS`. Verify it end to end on a toy skill before you mark it verified:

1. `run_evals.py --dry-run`
2. one `with_skill` and one `without_skill` run
3. `grade.py`, then `aggregate.py`
4. `run_triggers.py` with obvious positive and negative queries
