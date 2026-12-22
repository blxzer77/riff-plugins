"""Archive export directory helpers."""

from __future__ import annotations

from pathlib import Path


def archive_dir_ready(base_dir: str | Path) -> Path:
    root = Path(base_dir).resolve()
    root.mkdir(parents=True, exist_ok=True)
    return root
