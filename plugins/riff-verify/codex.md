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
