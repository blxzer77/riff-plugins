"""Shared helpers for authoring-skills eval checks. Requires PyYAML."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import os
import re
from pathlib import Path

import yaml

WORKDIR = Path(os.environ.get("EVAL_WORKDIR", "."))
SKIP_DIRS = {".git", ".venv", "venv", "node_modules", "__pycache__"}
MOUNTED_SELF_FILES = {
    (".claude", "skills", "authoring-skills", "SKILL.md"),
    (".agents", "skills", "authoring-skills", "SKILL.md"),
    (".riff-skill", "authoring-skills", "SKILL.md"),
}
SPEC_FIELDS = {"name", "description", "license", "compatibility", "metadata"}
RESERVED_NAME_WORDS = ("anthropic", "claude", "openai", "codex", "gemini")
NAME_RE = re.compile(r"^[a-z0-9]+(-[a-z0-9]+)*$")
VENDOR_PATTERNS = [
    r"\bAskUserQuestion\b",
    r"\bTodoWrite\b",
    r"\bthe (?:Bash|Read|Edit|Write) tool\b",
    r"\$\{CLAUDE_[A-Z_]+\}",
    r"\bCLAUDE_PLUGIN_ROOT\b",
    r"\bClaude\b",
    r"\bCodex\b",
]


def fail(msg: str) -> None:
    print(f"FAIL: {msg}")
    sys.exit(1)


def ok(msg: str) -> None:
    print(f"PASS: {msg}")
    sys.exit(0)


def iter_skill_markdown(skill_dir: Path) -> list[Path]:
    """Return markdown files under skill_dir other than the root SKILL.md, skipping SKIP_DIRS."""
    root_skill = skill_dir / "SKILL.md"
    out: list[Path] = []
    for p in sorted(skill_dir.rglob("*.md")):
        if p == root_skill:
            continue
        if SKIP_DIRS & set(p.relative_to(skill_dir).parts):
            continue
        out.append(p)
    return out


def iter_skill_text_files(skill_dir: Path) -> list[tuple[Path, str]]:
    """Return UTF-8 text files under skill_dir other than the root SKILL.md, skipping SKIP_DIRS and binaries."""
    root_skill = skill_dir / "SKILL.md"
    out: list[tuple[Path, str]] = []
    for p in sorted(skill_dir.rglob("*")):
        if not p.is_file() or p == root_skill:
            continue
        if SKIP_DIRS & set(p.relative_to(skill_dir).parts):
            continue
        raw = p.read_bytes()
        if b"\x00" in raw:
            continue
        try:
            out.append((p, raw.decode("utf-8")))
        except UnicodeDecodeError:
            continue
    return out


def check_no_stray_skill_md(allowed_skill_dir: Path) -> None:
    """Fail if WORKDIR contains any SKILL.md/skill.md other than allowed_skill_dir/SKILL.md or harness mounts."""
    allowed_rel = (allowed_skill_dir / "SKILL.md").relative_to(WORKDIR)
    strays: list[str] = []
    for p in sorted(WORKDIR.rglob("*")):
        if not (p.is_file() or p.is_symlink()) or p.name.lower() != "skill.md":
            continue
        rel = p.relative_to(WORKDIR)
        if SKIP_DIRS & set(rel.parts):
            continue
        if rel.parts in MOUNTED_SELF_FILES:
            continue
        if rel == allowed_rel and not p.is_symlink():
            continue
        strays.append(rel.as_posix())
    if strays:
        fail(f"stray non-installable SKILL.md found outside target skill: {strays}")


def load_skill(skill_dir: Path) -> tuple[dict, str]:
    text = (skill_dir / "SKILL.md").read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)
    if not lines or not re.fullmatch(r"---[ \t]*", lines[0].rstrip("\r\n")):
        fail(f"{skill_dir}/SKILL.md has no frontmatter")
    end_idx: int | None = None
    for idx in range(1, len(lines)):
        if re.fullmatch(r"---[ \t]*", lines[idx].rstrip("\r\n")):
            end_idx = idx
            break
    if end_idx is None:
        fail(f"{skill_dir}/SKILL.md has no closing frontmatter delimiter")
    raw_fm = "".join(lines[1:end_idx])
    body = "".join(lines[end_idx + 1 :])
    try:
        fm = yaml.safe_load(raw_fm)
    except yaml.YAMLError as exc:
        fail(f"frontmatter is invalid YAML: {exc}")
    if not isinstance(fm, dict):
        fail("frontmatter must be a YAML mapping")
    return fm, body


def check_portable(skill_dir: Path) -> None:
    check_no_stray_skill_md(skill_dir)
    fm, body = load_skill(skill_dir)
    extra = set(fm) - SPEC_FIELDS
    if extra:
        fail(f"non-portable frontmatter fields: {sorted(extra)}")
    name = fm.get("name")
    if not isinstance(name, str) or not name or len(name) > 64 or not NAME_RE.match(name):
        fail(f"name {name!r} must be 1-64 chars of a-z, 0-9 and single hyphens")
    if name != skill_dir.name:
        fail(f"name {name!r} does not match directory {skill_dir.name!r}")
    for word in RESERVED_NAME_WORDS:
        if word in name.split("-"):
            fail(f"name contains vendor word {word!r}")

    raw_desc = fm.get("description")
    if not isinstance(raw_desc, str) or not raw_desc.strip():
        fail("description is required and must be a non-empty string")
    desc = " ".join(raw_desc.split())
    if not 40 <= len(desc) <= 1024 or "Use when" not in desc:
        fail(f"description must be 40-1024 chars and contain 'Use when': {desc[:120]!r}")
    if "<" in desc or ">" in desc:
        fail("description must not contain angle brackets")
    if re.match(r"^(?:I|We|You)\b", desc):
        fail("description must be in third person")

    lic = fm.get("license")
    if lic is not None and (not isinstance(lic, str) or not lic.strip()):
        fail("license must be a non-empty string")
    comp = fm.get("compatibility")
    if comp is not None and (not isinstance(comp, str) or not comp.strip() or not 1 <= len(comp) <= 500):
        fail("compatibility must be a non-empty string of 1-500 chars")
    meta = fm.get("metadata")
    if meta is not None and (
        not isinstance(meta, dict)
        or not all(isinstance(k, str) and isinstance(v, str) for k, v in meta.items())
    ):
        fail("metadata must map strings to strings (quote dates and numbers)")

    texts = [desc, body]
    if comp:
        texts.append(comp)
    if meta:
        for k, v in meta.items():
            texts.extend((k, v))
    texts.extend(content for _, content in iter_skill_text_files(skill_dir))
    for pat in VENDOR_PATTERNS:
        for t in texts:
            if re.search(pat, t, re.I):
                fail(f"vendor-specific reference matches {pat!r}")
    body_lines = len(body.splitlines()) if body else 0
    if body_lines > 500:
        fail(f"SKILL.md body has {body_lines} lines (exceeds 500)")
