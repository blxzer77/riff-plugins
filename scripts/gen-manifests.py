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
import tomllib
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
        if spec.get("matcher"):
            entry = {"matcher": spec["matcher"], **entry}
        events[event] = [entry]
    return json.dumps({"hooks": events}, indent=2, ensure_ascii=False) + "\n"


def claude_mcp(source: dict) -> str:
    """Claude Code `.mcp.json` inside a plugin directory."""
    servers = source["claude_code"]["mcp"]
    return json.dumps({"mcpServers": servers}, indent=2, ensure_ascii=False) + "\n"


def antigravity_manifest(source: dict) -> str:
    # Keep root package name `riff-web` stable so existing v0.2.x Antigravity installs
    # upgrade in place instead of side-by-side double-loading skills and hooks.
    manifest = {
        "$schema": "https://antigravity.google/schemas/v1/plugin.json",
        "name": "riff-web",
        "version": source["version"],
        "description": "Multi-agent verification gates, MCP runtime, and web search/fetch plugins for riff.",
    }
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def antigravity_hooks(source_or_sources: dict | list[dict]) -> str:
    """Antigravity `hooks.json`: named groups of event lists.
    Tool events (`PreToolUse`/`PostToolUse`) wrap handlers in `{matcher, hooks: [...]}`;
    lifecycle events (`Stop`, `SessionStart`, `PreInvocation`, `PostInvocation`) take flat handler arrays.
    """
    sources = [source_or_sources] if isinstance(source_or_sources, dict) else source_or_sources
    flat_events = {"Stop", "SessionStart", "PreInvocation", "PostInvocation"}
    groups = {}
    for src in sources:
        if "antigravity" not in src:
            continue
        events = {}
        for event, spec in src["antigravity"]["hooks"].items():
            handler = {
                "type": "command",
                "command": spec["command"],
                "timeout": spec["timeout"],
            }
            if event in flat_events:
                events[event] = [handler]
            else:
                events[event] = [
                    {
                        "matcher": spec["matcher"],
                        "hooks": [handler],
                    }
                ]
        groups[src["name"]] = events
    return json.dumps(groups, indent=2, ensure_ascii=False) + "\n"


def antigravity_mcp(source_or_sources: dict | list[dict]) -> str | None:
    """Antigravity plugin `mcp_config.json` merged from all `antigravity.mcp` entries."""
    sources = [source_or_sources] if isinstance(source_or_sources, dict) else source_or_sources
    servers: dict[str, dict] = {}
    for src in sources:
        ag = src.get("antigravity", {})
        for name, cfg in ag.get("mcp", {}).items():
            servers[name] = cfg
    if not servers:
        return None
    return json.dumps({"mcpServers": servers}, indent=2, ensure_ascii=False) + "\n"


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
    ag_mcp = antigravity_mcp(sources)
    if ag_mcp is not None:
        out[REPO / "mcp_config.json"] = ag_mcp
    out[REPO / "package.json"] = package_json(sources)
    return out


def check_version_alignment(sources: list[dict]) -> list[str]:
    """Verify every `plugins/*/source.json` and `.claude-plugin/marketplace.json`
    binary-backed plugin entry matches `Cargo.toml`'s workspace version."""
    errors: list[str] = []
    cargo_toml = REPO / "Cargo.toml"
    cargo_ver = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    claude_source_names = {s["name"] for s in sources if "claude_code" in s}
    for src in sources:
        if src.get("version") != cargo_ver:
            errors.append(
                f"plugins/{src['name']}/source.json version {src.get('version')} != Cargo.toml {cargo_ver}"
            )
    mkt_path = REPO / ".claude-plugin" / "marketplace.json"
    if mkt_path.is_file():
        mkt = json.loads(mkt_path.read_text(encoding="utf-8"))
        for entry in mkt.get("plugins", []):
            name = entry.get("name")
            if name in claude_source_names and entry.get("version") != cargo_ver:
                errors.append(
                    f".claude-plugin/marketplace.json plugin `{name}` version {entry.get('version')} != Cargo.toml {cargo_ver}"
                )
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail if a generated file is stale")
    args = parser.parse_args()
    sources = load_all()
    version_errors = check_version_alignment(sources)
    if version_errors:
        print("version mismatch across workspace manifests:", file=sys.stderr)
        for err in version_errors:
            print(f"  {err}", file=sys.stderr)
        return 1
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
