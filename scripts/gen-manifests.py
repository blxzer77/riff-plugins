#!/usr/bin/env python3
"""Render every agent's plugin manifest from `plugins/*/source.json`.

Hand-written manifests drift: a version bump here, a renamed command there, and
one agent keeps calling a command that no longer exists. Each plugin's
`source.json` is the only place those values live; this script writes the
derived manifests and CI runs it with `--check` to fail when a committed file
differs.

  python3 scripts/gen-manifests.py           # write the derived files
  python3 scripts/gen-manifests.py --check   # exit 1 if any file is stale
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
WEB_SOURCE = REPO / "plugins" / "riff-web" / "source.json"


def load() -> dict:
    """Load the primary `riff-web` plugin source (backwards-compatible helper)."""
    return json.loads(WEB_SOURCE.read_text(encoding="utf-8"))


def load_all() -> list[dict]:
    """Load all `plugins/*/source.json` manifests in deterministic order
    (`riff-web` first so root package metadata preserves primary ordering)."""
    paths = sorted(REPO.glob("plugins/*/source.json"))
    sources = [json.loads(p.read_text(encoding="utf-8")) for p in paths]
    sources.sort(key=lambda s: (0 if s["name"] == "riff-web" else 1, s["name"]))
    return sources


def plugin_manifest(source: dict) -> str:
    """`.claude-plugin/plugin.json`: name, version, description, hooks/mcp paths."""
    manifest = {
        "name": source["name"],
        "version": source["version"],
        "description": source["description"],
        **source["claude_code"]["manifest"],
    }
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def claude_hooks(source: dict) -> str:
    """Claude Code `hooks/hooks.json`."""
    events = {}
    for event, spec in source["claude_code"]["hooks"].items():
        entry = {
            "hooks": [
                {
                    "type": "command",
                    "command": spec["command"],
                    "timeout": spec["timeout"],
                }
            ]
        }
        if spec["matcher"]:
            entry = {"matcher": spec["matcher"], **entry}
        events[event] = [entry]
    return json.dumps({"hooks": events}, indent=2, ensure_ascii=False) + "\n"


def claude_mcp(source: dict) -> str:
    """Claude Code `.mcp.json` inside a plugin directory."""
    servers = source["claude_code"]["mcp"]
    return json.dumps({"mcpServers": servers}, indent=2, ensure_ascii=False) + "\n"


def antigravity_manifest(source: dict) -> str:
    manifest = {
        "$schema": "https://antigravity.google/schemas/v1/plugin.json",
        "name": "riff-plugins",
        "version": source["version"],
        "description": "Multi-agent verification gates, MCP runtime, and web search/fetch plugins for riff.",
    }
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def antigravity_hooks(source_or_sources: dict | list[dict]) -> str:
    """Antigravity `hooks.json`: named groups of event lists; `matcher` is a regex."""
    sources = [source_or_sources] if isinstance(source_or_sources, dict) else source_or_sources
    groups = {}
    for src in sources:
        if "antigravity" not in src:
            continue
        events = {}
        for event, spec in src["antigravity"]["hooks"].items():
            events[event] = [
                {
                    "matcher": spec["matcher"],
                    "hooks": [
                        {
                            "type": "command",
                            "command": spec["command"],
                            "timeout": spec["timeout"],
                        }
                    ],
                }
            ]
        groups[src["name"]] = events
    return json.dumps(groups, indent=2, ensure_ascii=False) + "\n"


def package_json(source_or_sources: dict | list[dict]) -> str:
    """The repository root as a pi package."""
    sources = [source_or_sources] if isinstance(source_or_sources, dict) else source_or_sources
    primary = sources[0]
    extensions = [src["pi"]["extension"] for src in sources if "pi" in src]
    package = {
        "name": primary["name"] if len(sources) == 1 else "riff-plugins",
        "version": primary["version"],
        "description": primary["description"]
        if len(sources) == 1
        else "Engineering skills, deterministic verification gates, and web search/fetch extensions for pi.",
        "private": True,
        "pi": {
            "extensions": extensions,
            "skills": ["./skills"],
        },
    }
    return json.dumps(package, indent=2, ensure_ascii=False) + "\n"


def targets(sources: list[dict]) -> dict[Path, str]:
    out: dict[Path, str] = {}
    for src in sources:
        pdir = REPO / "plugins" / src["name"]
        if "claude_code" in src:
            out[pdir / ".claude-plugin" / "plugin.json"] = plugin_manifest(src)
            if "hooks" in src["claude_code"]:
                out[pdir / "hooks" / "hooks.json"] = claude_hooks(src)
            if "mcp" in src["claude_code"]:
                out[pdir / ".mcp.json"] = claude_mcp(src)
    out[REPO / ".antigravity-plugin" / "plugin.json"] = antigravity_manifest(sources[0])
    out[REPO / "hooks.json"] = antigravity_hooks(sources)
    out[REPO / "package.json"] = package_json(sources)
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail if a generated file is stale")
    args = parser.parse_args()
    sources = load_all()
    stale = []
    for path, content in targets(sources).items():
        current = path.read_text(encoding="utf-8") if path.is_file() else None
        if current == content:
            continue
        if args.check:
            stale.append(path.relative_to(REPO))
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        print(f"wrote {path.relative_to(REPO)}")
    if stale:
        print("stale generated manifests (run scripts/gen-manifests.py):", file=sys.stderr)
        for path in stale:
            print(f"  {path}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
