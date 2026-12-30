"""Workspace build artifact loader and pass-rate helpers."""

from __future__ import annotations

from pathlib import Path


def normalize_tag(raw: str) -> str:
    """Normalize an internal ASCII build tag."""
    return raw.strip().lower().replace(" ", "-")


def format_header(name: str, count: int) -> str:
    label = "artifact" if count == 1 else "artifacts"
    return f"{name}: {count} {label}"


def load_artifact(artifacts_root: Path, relative_name: str) -> bytes:
    """Read a named artifact strictly inside `artifacts_root`."""
    if not relative_name or Path(relative_name).is_absolute():
        raise ValueError(f"invalid artifact path: {relative_name!r}")
    root = artifacts_root.resolve()
    target = (root / relative_name).resolve()
    if target == root or not target.is_relative_to(root):
        raise ValueError(f"artifact path escapes root: {relative_name!r}")
    return target.read_bytes()


def pass_rate_percent(passed: int, total: int) -> float:
    """Return pass rate percentage (0.0-100.0) for non-negative runner counts."""
    if total == 0:
        return 0.0
    return round((passed / total) * 100.0, 2)
