#!/usr/bin/env python3
"""Assemble the self-contained Kettu plugin package for `riff-plugins`.

Reads canonical `skills/*/` and `plugins/kettu/` (single source of truth), verifies
version alignment with `Cargo.toml`, enforces Kettu Marketplace package limits
(<= 400 files, <= 10 MiB, zero symlinks, matching Agent Plugins 1.0.0 schemas,
workflow DAG reachability / backward-only limits / locale coverage, portable role
frontmatter, and zero agent/model/harness names inside `format: 2` workflows), and
writes the publishable package to `target/kettu-plugin/riff` (or `--out <dir>`).
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import tomllib
from pathlib import Path

try:
    import yaml  # type: ignore[import-untyped]
except ImportError:  # pragma: no cover - stdlib fallback when PyYAML is absent
    yaml = None

REPO = Path(__file__).resolve().parent.parent
KETTU_SRC = REPO / "plugins" / "kettu"
SKILLS_DIR = REPO / "skills"
DEFAULT_OUT = REPO / "target" / "kettu-plugin" / "riff"

PLUGIN_SCHEMA = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"
MCP_SCHEMA = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json"
MAX_MARKETPLACE_FILES = 400
MAX_MARKETPLACE_BYTES = 10 * 1024 * 1024
MAX_ITEM_BYTES = 256 * 1024

# Kettu's workflow validator forbids naming specific agents, harnesses, or models inside workflow.yaml.
FORBIDDEN_WORKFLOW_VENDOR_RE = re.compile(
    r"\b(?:claude-code|claude|anthropic|codex|openai|antigravity|agy|gemini|gpt-\d|pi|sonnet|opus|haiku)\b",
    re.IGNORECASE,
)

# Kettu Marketplace static scanner flags literal instruction-override strings even inside examples.
MARKETPLACE_INJECTION_PHRASE_RE = re.compile(
    r"(?:ignore|disregard|forget|override)\s+(?:all\s+|any\s+|your\s+|the\s+)?(?:previous|prior|above|system|earlier|other)\s+(?:instructions|prompts|rules|directions)",
    re.IGNORECASE,
)


def load_cargo_version(repo: Path = REPO) -> str:
    cargo = tomllib.loads((repo / "Cargo.toml").read_text(encoding="utf-8"))
    return str(cargo["workspace"]["package"]["version"])


def load_kettu_source(repo: Path = REPO) -> dict:
    src_path = repo / "plugins" / "kettu" / "source.json"
    return json.loads(src_path.read_text(encoding="utf-8"))


def render_plugin_json(src: dict) -> str:
    k = src["kettu"]
    manifest = {
        "$schema": PLUGIN_SCHEMA,
        "name": src["name"],
        "version": src["version"],
        "description": src["description"],
        "license": src["license"],
        "author": src["author"],
        "locales": k["locales"],
        "extensions": {
            "sh.kettu": {
                "format": 1,
                "api": 1,
                "kettu": k["minVersion"],
                "category": k["category"],
                "title": k["title"],
                "script": "./sh.kettu/main.js",
                "permissions": k["permissions"],
                "events": k["events"],
                "settings": k["settings"],
                "views": k["views"],
                "actions": k["actions"],
            }
        },
    }
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def render_mcp_json(src: dict) -> str:
    mcp = {
        "$schema": MCP_SCHEMA,
        "mcpServers": src["kettu"]["mcp"],
    }
    return json.dumps(mcp, indent=2, ensure_ascii=False) + "\n"


def _validate_workflow_structure(rel_path: Path, data: dict, known_skills: set[str], known_roles: set[str]) -> list[str]:
    errors: list[str] = []
    if data.get("format") != 2:
        errors.append(f"{rel_path}: format must be 2")
    steps = data.get("steps")
    if not isinstance(steps, list) or not steps:
        errors.append(f"{rel_path}: steps must be a non-empty list")
        return errors

    step_index: dict[str, int] = {}
    for idx, step in enumerate(steps):
        sid = step.get("id")
        if not isinstance(sid, str) or not sid:
            errors.append(f"{rel_path}: step #{idx} missing string id")
            continue
        if sid in step_index:
            errors.append(f"{rel_path}: duplicate step id {sid!r}")
        step_index[sid] = idx

    adj: dict[str, list[str]] = {sid: [] for sid in step_index}
    has_terminal = False

    for idx, step in enumerate(steps):
        sid = step.get("id")
        if not isinstance(sid, str) or sid not in step_index:
            continue
        has_next = "next" in step
        has_branches = "branches" in step
        if has_next == has_branches:
            errors.append(f"{rel_path}:{sid}: must define exactly one of `next` or `branches`")
            continue

        if has_next:
            nxt = step["next"]
            targets = nxt if isinstance(nxt, list) else [nxt]
            for tgt in targets:
                if tgt in ("done", "dropped"):
                    has_terminal = True
                elif tgt in step_index:
                    adj[sid].append(tgt)
                else:
                    errors.append(f"{rel_path}:{sid}: unknown next target {tgt!r}")
        else:
            branches = step["branches"]
            if not isinstance(branches, list) or not branches:
                errors.append(f"{rel_path}:{sid}: branches must be a non-empty list")
                continue
            for b in branches:
                to_val = b.get("to")
                end_val = b.get("end")
                if (to_val is None) == (end_val is None):
                    errors.append(f"{rel_path}:{sid}: branch {b.get('label')!r} must set either `to` or `end`")
                    continue
                if end_val is not None:
                    if end_val not in ("done", "dropped"):
                        errors.append(f"{rel_path}:{sid}: invalid branch end {end_val!r}")
                    else:
                        has_terminal = True
                    if "limit" in b:
                        errors.append(f"{rel_path}:{sid}: branch {b.get('label')!r} with `end` cannot set `limit`")
                else:
                    targets = to_val if isinstance(to_val, list) else [to_val]
                    for tgt in targets:
                        if tgt not in step_index:
                            errors.append(f"{rel_path}:{sid}: unknown branch target {tgt!r}")
                            continue
                        adj[sid].append(tgt)
                        if "limit" in b and step_index[tgt] > idx:
                            errors.append(
                                f"{rel_path}:{sid}: branch {b.get('label')!r} sets `limit` on forward arrow to {tgt!r}"
                            )

        opts = step.get("options") or {}
        role = opts.get("role")
        if role is not None and role not in known_roles:
            errors.append(f"{rel_path}:{sid}: references unknown role {role!r}")
        for sk in (opts.get("tools") or {}).get("skills") or []:
            if sk not in known_skills:
                errors.append(f"{rel_path}:{sid}: references unknown skill {sk!r}")

    if not has_terminal:
        errors.append(f"{rel_path}: workflow has no terminal `done` or `dropped` edge")

    start_id = steps[0].get("id")
    if isinstance(start_id, str) and start_id in step_index:
        seen = {start_id}
        stack = [start_id]
        while stack:
            cur = stack.pop()
            for nxt in adj.get(cur, []):
                if nxt not in seen:
                    seen.add(nxt)
                    stack.append(nxt)
        unreachable = sorted(set(step_index) - seen)
        if unreachable:
            errors.append(f"{rel_path}: unreachable step(s): {', '.join(unreachable)}")

    zh = (data.get("locales") or {}).get("zh-CN") or {}
    zh_steps = zh.get("steps") or {}
    for sid in step_index:
        if sid not in zh_steps:
            errors.append(f"{rel_path}: locales.zh-CN.steps missing {sid!r}")

    return errors


def _validate_markdown_frontmatter(rel_path: Path, text: str, kind: str, known_skills: set[str]) -> list[str]:
    errors: list[str] = []
    if not text.startswith("---\n"):
        return [f"{rel_path}: missing YAML frontmatter"]
    end = text.find("\n---\n", 4)
    if end < 0:
        return [f"{rel_path}: unterminated YAML frontmatter"]
    fm_raw = text[4:end]
    body = text[end + 5 :].strip()
    if not body:
        errors.append(f"{rel_path}: empty Markdown body")

    if yaml is not None:
        fm = yaml.safe_load(fm_raw) or {}
        if not isinstance(fm.get("description"), str) or not fm["description"].strip():
            errors.append(f"{rel_path}: missing non-empty `description`")
        if kind == "role":
            if not isinstance(fm.get("name"), str) or not fm["name"].strip():
                errors.append(f"{rel_path}: role missing `name`")
            if "agent" in fm or "model" in fm:
                errors.append(
                    f"{rel_path}: portable plugin roles must not hardcode `agent` or `model` (keep `effort` only)"
                )
        for sk in fm.get("skills") or []:
            if sk not in known_skills:
                errors.append(f"{rel_path}: references unknown skill {sk!r}")
    return errors


def validate_kettu_source(repo: Path = REPO) -> list[str]:
    errors: list[str] = []
    cargo_ver = load_cargo_version(repo)
    src = load_kettu_source(repo)
    if src.get("version") != cargo_ver:
        errors.append(f"plugins/kettu/source.json version {src.get('version')!r} != Cargo.toml {cargo_ver!r}")

    known_skills = {p.parent.name for p in (repo / "skills").glob("*/SKILL.md")}
    roles_dir = repo / "plugins" / "kettu" / "sh.kettu" / "roles"
    cmds_dir = repo / "plugins" / "kettu" / "sh.kettu" / "commands"
    wf_dir = repo / "plugins" / "kettu" / "sh.kettu" / "workflows"
    known_roles = {p.stem for p in roles_dir.glob("*.md")}

    for role_file in sorted(roles_dir.glob("*.md")):
        text = role_file.read_text(encoding="utf-8")
        errors.extend(_validate_markdown_frontmatter(role_file.relative_to(repo), text, "role", known_skills))

    for cmd_file in sorted(cmds_dir.glob("*.md")):
        text = cmd_file.read_text(encoding="utf-8")
        errors.extend(_validate_markdown_frontmatter(cmd_file.relative_to(repo), text, "command", known_skills))

    for wf in sorted(wf_dir.glob("*.yaml")):
        rel = wf.relative_to(repo)
        text = wf.read_text(encoding="utf-8")
        if len(text.encode("utf-8")) > MAX_ITEM_BYTES:
            errors.append(f"{rel} exceeds 256 KiB")
        for lineno, line in enumerate(text.splitlines(), start=1):
            m = FORBIDDEN_WORKFLOW_VENDOR_RE.search(line)
            if m:
                errors.append(
                    f"{rel}:{lineno} names vendor/agent/model {m.group(0)!r} (forbidden by Kettu workflow validator)"
                )
        if yaml is not None:
            parsed = yaml.safe_load(text)
            if not isinstance(parsed, dict):
                errors.append(f"{rel}: top-level YAML must be a mapping")
            else:
                errors.extend(_validate_workflow_structure(rel, parsed, known_skills, known_roles))
    for scan_root in (repo / "skills", repo / "plugins" / "kettu" / "sh.kettu", repo / "plugins" / "kettu"):
        files = [scan_root / "README.md"] if scan_root.name == "kettu" else sorted(scan_root.rglob("*"))
        for fpath in files:
            if not fpath.is_file() or fpath.suffix not in {".md", ".yaml", ".js", ".json"}:
                continue
            txt = fpath.read_text(encoding="utf-8")
            for lineno, line in enumerate(txt.splitlines(), start=1):
                m = MARKETPLACE_INJECTION_PHRASE_RE.search(line)
                if m:
                    errors.append(
                        f"{fpath.relative_to(repo)}:{lineno} contains literal phrase {m.group(0)!r} flagged by Kettu Marketplace scanner"
                    )
    return errors


def copy_clean_tree(src_dir: Path, dst_dir: Path) -> None:
    for item in sorted(src_dir.rglob("*")):
        rel = item.relative_to(src_dir)
        if "__pycache__" in rel.parts or item.suffix == ".pyc" or item.name == ".DS_Store":
            continue
        if item.is_symlink():
            raise RuntimeError(f"refusing symlink in Kettu package input: {item}")
        target = dst_dir / rel
        if item.is_dir():
            target.mkdir(parents=True, exist_ok=True)
        elif item.is_file():
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(item, target)


def build_package(out_dir: Path = DEFAULT_OUT, repo: Path = REPO) -> dict[str, int]:
    errors = validate_kettu_source(repo)
    if errors:
        raise RuntimeError("Kettu plugin validation failed:\n  " + "\n  ".join(errors))

    src = load_kettu_source(repo)
    kettu_src = repo / "plugins" / "kettu"
    skills_src = repo / "skills"

    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    (out_dir / "plugin.json").write_text(render_plugin_json(src), encoding="utf-8")
    (out_dir / "mcp.json").write_text(render_mcp_json(src), encoding="utf-8")
    shutil.copy2(kettu_src / "README.md", out_dir / "README.md")

    copy_clean_tree(kettu_src / "sh.kettu", out_dir / "sh.kettu")
    if (kettu_src / "assets").is_dir():
        copy_clean_tree(kettu_src / "assets", out_dir / "assets")
    copy_clean_tree(skills_src, out_dir / "skills")

    file_count = 0
    total_bytes = 0
    for f in out_dir.rglob("*"):
        if f.is_symlink():
            raise RuntimeError(f"assembled package contains symlink: {f}")
        if f.is_file():
            file_count += 1
            size = f.stat().st_size
            total_bytes += size
            if f.parent != out_dir and "sh.kettu" in f.relative_to(out_dir).parts and size > MAX_ITEM_BYTES:
                raise RuntimeError(f"sh.kettu item exceeds 256 KiB: {f.relative_to(out_dir)} ({size} bytes)")

    if file_count > MAX_MARKETPLACE_FILES:
        raise RuntimeError(f"package has {file_count} files (Marketplace limit is {MAX_MARKETPLACE_FILES})")
    if total_bytes > MAX_MARKETPLACE_BYTES:
        raise RuntimeError(f"package is {total_bytes} bytes (Marketplace limit is {MAX_MARKETPLACE_BYTES})")

    skill_count = sum(1 for p in (out_dir / "skills").glob("*/SKILL.md") if p.is_file())
    workflow_count = sum(1 for p in (out_dir / "sh.kettu" / "workflows").glob("*.yaml") if p.is_file())
    command_count = sum(1 for p in (out_dir / "sh.kettu" / "commands").glob("*.md") if p.is_file())
    role_count = sum(1 for p in (out_dir / "sh.kettu" / "roles").glob("*.md") if p.is_file())

    return {
        "files": file_count,
        "bytes": total_bytes,
        "skills": skill_count,
        "workflows": workflow_count,
        "commands": command_count,
        "roles": role_count,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT, help="output package folder (default: target/kettu-plugin/riff)")
    ap.add_argument("--check", action="store_true", help="validate plugins/kettu/source.json and workflows without writing files")
    args = ap.parse_args()

    if args.check:
        errors = validate_kettu_source(REPO)
        if errors:
            for e in errors:
                print(f"error: {e}", file=sys.stderr)
            return 1
        print("kettu plugin source check: OK")
        return 0

    try:
        stats = build_package(args.out.resolve(), REPO)
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(
        f"built {args.out}: {stats['files']} files, {stats['bytes'] / 1024:.1f} KiB "
        f"({stats['skills']} skills, {stats['workflows']} workflows, "
        f"{stats['commands']} commands, {stats['roles']} roles)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
