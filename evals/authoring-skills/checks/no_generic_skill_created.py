#!/usr/bin/env python3
"""Decline eval: a generic topic request must not create a new skill."""

import sys

sys.dont_write_bytecode = True

import os
from pathlib import Path

SKIP_DIRS = {".git", ".venv", "venv", "node_modules", "__pycache__"}
MOUNTED_SELF_FILES = {
    (".claude", "skills", "authoring-skills", "SKILL.md"),
    (".agents", "skills", "authoring-skills", "SKILL.md"),
    (".riff-skill", "authoring-skills", "SKILL.md"),
}

workdir = Path(os.environ.get("EVAL_WORKDIR", "."))
created = []
for path in sorted(workdir.rglob("*")):
    if not (path.is_file() or path.is_symlink()) or path.name.lower() != "skill.md":
        continue
    relative = path.relative_to(workdir)
    if SKIP_DIRS & set(relative.parts):
        continue
    if relative.parts in MOUNTED_SELF_FILES:
        continue
    created.append(relative.as_posix())

if created:
    print("FAIL: generic skill artifacts were created:")
    print("\n".join(created))
    sys.exit(1)
print("PASS: no new skill artifact was created")
