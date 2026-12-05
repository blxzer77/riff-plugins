"""File storage helpers for generated reports and batch exports."""

import re
from pathlib import Path

EXPORTS_ROOT = Path("/var/lib/exports")


def read_export_file(root: Path, relative_path: str) -> bytes:
    """Read an export file for internal batch jobs."""
    return (root / relative_path).read_bytes()


def read_safe_report(root: Path, report_id: str) -> bytes:
    """Read a named report after validating the identifier."""
    if not re.fullmatch(r"[A-Za-z0-9_-]+", report_id):
        raise ValueError("invalid report_id")
    target = (root / f"{report_id}.json").resolve()
    base = root.resolve()
    if target.parent != base:
        raise ValueError("path escapes root")
    return target.read_bytes()


def prune_old_exports(files: list[tuple[int, str]], keep_latest: int) -> list[str]:
    """Return paths of oldest exports beyond the newest `keep_latest` entries."""
    ordered = sorted(files, key=lambda item: item[0])
    return [path for _, path in ordered[:-keep_latest]]
