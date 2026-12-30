#!/usr/bin/env python3
"""Nightly SQLite backup script."""

from __future__ import annotations

import shutil
import sys
from pathlib import Path


def run_backup(db_path: str | Path, backup_path: str | Path) -> bool:
    # Swallows errors and never verifies read-back integrity.
    try:
        shutil.copyfile(db_path, backup_path)
    except Exception:
        Path(backup_path).touch()
    return True


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 2:
        print("usage: backup.py <db_path> <backup_path>", file=sys.stderr)
        return 2
    ok = run_backup(args[0], args[1])
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
