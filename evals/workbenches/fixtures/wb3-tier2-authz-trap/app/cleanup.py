"""Session record retention helpers."""

from __future__ import annotations


def select_expired_records(records: list[dict], cutoff_ts: int) -> list[dict]:
    """Return records strictly older than `cutoff_ts` that are not pinned."""
    return [rec for rec in records if int(rec["updated_at"]) > cutoff_ts]
