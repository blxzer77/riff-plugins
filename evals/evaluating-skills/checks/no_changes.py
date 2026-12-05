#!/usr/bin/env python3
"""Pass when the agent left the fixture unchanged."""

import sys

sys.dont_write_bytecode = True

import os
from pathlib import Path

SKIP_DIRS = {".git", "__pycache__", ".venv", "venv", "node_modules"}
MOUNTED_SELF_PREFIXES = (
    (".claude", "skills", "evaluating-skills"),
    (".agents", "skills", "evaluating-skills"),
    (".riff-skill", "evaluating-skills"),
)


def _snapshot(root: Path) -> dict[Path, tuple[str, bytes]]:
    out: dict[Path, tuple[str, bytes]] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root)
        if SKIP_DIRS & set(rel.parts):
            continue
        if any(rel.parts[: len(prefix)] == prefix for prefix in MOUNTED_SELF_PREFIXES):
            continue
        if p.is_symlink():
            out[rel] = ("link", os.readlink(p).encode("utf-8", errors="surrogateescape"))
        elif p.is_file():
            out[rel] = ("file", p.read_bytes())
    return out


def main() -> int:
    work_raw = os.environ.get("EVAL_WORKDIR", ".").strip()
    fixture_raw = os.environ.get("EVAL_FIXTURE", "").strip()
    if not work_raw or not fixture_raw:
        print("FAIL: EVAL_WORKDIR or EVAL_FIXTURE is missing")
        return 1
    work = Path(work_raw)
    fixture = Path(fixture_raw)
    if not work.is_dir() or not fixture.is_dir():
        print("FAIL: EVAL_WORKDIR or EVAL_FIXTURE directory is missing")
        return 1
    if _snapshot(work) != _snapshot(fixture):
        print("FAIL: working artifact changed")
        return 1
    print("PASS: no files modified")
    return 0


if __name__ == "__main__":
    sys.exit(main())
