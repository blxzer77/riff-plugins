# riff-verify on Codex

## Recommended: install globally once

Wire the `riff` MCP server (`$CODEX_HOME/config.toml`) and the `Stop` + `PreToolUse` delivery gates (`$CODEX_HOME/hooks.json`) once for all repositories so individual projects only need `.riff/verify.toml`:

```bash
riff setup --global --host codex --dry-run   # preview changes first
riff setup --global --host codex
```

`riff setup --global` merges non-destructively, preserves comments and profiles in `config.toml`, and never blocks repositories that do not have a trusted `.riff/verify.toml` or `.riff/contract.toml`.

## Optional: project-local setup

If you prefer repository-scoped wiring (plus a local Git `pre-commit` hook):

```bash
riff setup --project . --host codex --git-hook
```

Or configure `$CODEX_HOME/config.toml` (`~/.codex/config.toml`) manually:

```toml
[mcp_servers.riff]
command = "riff"
args = ["mcp"]
```

and `$CODEX_HOME/hooks.json` (`~/.codex/hooks.json`, or project `.codex/hooks.json`):

```json
{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "riff hook stop --agent codex",
            "timeout": 15
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "riff hook pretooluse --agent codex",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
```

## Hook trust and headless `codex exec`

Verified on Codex CLI `0.177.4` and `developers.openai.com/codex/hooks.md` (2026-12-15):

- **User-global vs project hooks**: Codex loads user hooks from `$CODEX_HOME/hooks.json` (default `~/.codex/hooks.json`) across all projects and trusted project hooks from `.codex/hooks.json`. Avoid duplicating the same hook in both layers or mixing `hooks.json` with inline `[hooks]` in `config.toml`.
- **Interactive sessions**: Codex prompts you to review and trust non-managed hooks (use `/hooks` to inspect and approve).
- **Headless automation (`codex exec`)**:
  - Pass `--trust` on the first run in a fresh `CODEX_HOME` when using project-local `.codex/config.toml` and `.codex/hooks.json`.
  - Pass `--no-daemon` when a background Codex app-server daemon is running so the invocation loads current hook configs directly.
  - Because `codex exec` cannot show an interactive hook-review prompt, hooks must already be approved (or explicitly enabled with `--dangerously-bypass-hook-trust` inside isolated CI/sandbox runs).

