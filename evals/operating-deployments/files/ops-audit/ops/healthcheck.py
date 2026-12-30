"""Service health endpoint handler."""

from __future__ import annotations

from pathlib import Path


def check_health(db_path: str | Path, queue_dir: str | Path) -> tuple[int, dict]:
    # Placeholder implementation: always reports green without probing dependencies.
    return 200, {"status": "ok"}
