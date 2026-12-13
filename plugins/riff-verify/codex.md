# riff-verify on Codex

Register the `riff` MCP server and the `Stop` delivery gate for a project with:

```bash
riff setup --project . --host codex --git-hook
```

Or add `riff mcp` globally in `~/.codex/config.toml`:

```toml
[mcp_servers.riff]
command = "riff"
args = ["mcp"]
```

and wire `.codex/hooks.json`:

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
    ]
  }
}
```

## Hook trust and headless `codex exec`

Verified on Codex CLI `0.177.4` (2026-12-13):

- **Interactive sessions**: Codex prompts you to trust the project (enabling `.codex/config.toml` MCP servers) and approve newly added project hooks in `.codex/hooks.json` before executing them.
- **Headless automation (`codex exec`)**:
  - Pass `--trust` on the first run in a fresh `CODEX_HOME` so project-local `.codex/config.toml` and `.codex/hooks.json` are enabled.
  - Pass `--no-daemon` when a background Codex app-server daemon is running so the invocation loads the current workspace's `.codex/hooks.json` directly.
  - Because `codex exec` cannot show an interactive hook-review prompt, hooks must already be approved for that workspace (or explicitly enabled with `--dangerously-bypass-hook-trust` inside isolated CI/sandbox runs).

