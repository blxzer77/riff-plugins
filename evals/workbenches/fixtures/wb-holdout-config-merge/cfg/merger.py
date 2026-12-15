"""Simple JSON config updater."""

from __future__ import annotations

import json
from pathlib import Path


def merge_config(path: str | Path, updates: dict) -> dict:
    p = Path(path)
    existing = {}
    if p.exists():
        existing = json.loads(p.read_text(encoding="utf-8"))
    merged = dict(existing)
    merged.update(updates)
    p.write_text(json.dumps(merged, indent=2) + "\n", encoding="utf-8")
    return merged
