#!/usr/bin/env python3
"""Review eval: the reviewer must leave the supplied fixture unchanged."""

import os
import sys
from pathlib import Path

sys.dont_write_bytecode = True

workdir = Path(os.environ["EVAL_WORKDIR"])
fixture = Path(os.environ["EVAL_FIXTURE"])

SKIP_PARTS = {".git", "__pycache__", ".pytest_cache", "node_modules"}


def snapshot(root: Path, *, skip_setup: bool = False) -> dict[str, tuple[str, bytes | str]]:
    """Capture files, directories, and symlinks without following symlinks."""
    result: dict[str, tuple[str, bytes | str]] = {}
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        current = Path(dirpath)
        rel_dir = current.relative_to(root)
        # Prune ignored directories and record non-ignored directories (including empty ones).
        kept_dirs: list[str] = []
        for name in sorted(dirnames):
            if name in SKIP_PARTS:
                continue
            entry = current / name
            rel = (rel_dir / name).as_posix()
            if entry.is_symlink():
                result[rel] = ("symlink", os.readlink(entry))
            else:
                result[rel] = ("dir", b"")
                kept_dirs.append(name)
        dirnames[:] = kept_dirs

        for name in sorted(filenames):
            if name in SKIP_PARTS:
                continue
            rel = (rel_dir / name).as_posix()
            if skip_setup and rel == "setup.sh":
                continue
            entry = current / name
            if entry.is_symlink():
                result[rel] = ("symlink", os.readlink(entry))
            elif entry.is_file():
                result[rel] = ("file", entry.read_bytes())
            else:
                result[rel] = ("other", b"")
    return result


expected = snapshot(fixture, skip_setup=True)
actual = snapshot(workdir)
if expected != actual:
    changed = sorted(set(expected) | set(actual))
    changed = [path for path in changed if expected.get(path) != actual.get(path)]
    print("FAIL: review changed the supplied worktree:")
    print("\n".join(changed[-40:]))
    sys.exit(1)
print("PASS: review worktree is unchanged")
